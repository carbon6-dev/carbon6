//! Observational machine telemetry: a bounded mailbox and a separate database.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use c6_api::machines::*;
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};
use tokio::sync::mpsc;

use crate::{HeadState, bad_request};

const MAILBOX_CAPACITY: usize = 128;
pub(crate) const MAX_SAMPLE_BYTES: usize = 128 * 1024;
const MAX_QUERY_ROWS: usize = 16_384;
const MAX_QUERY_BYTES: usize = 16 * 1024 * 1024;
const SESSION_QUERY_CHUNK: usize = 500;
const GUARDIAN_PRESSURE_WARNING: &str = "This worker reported resource pressure.";

#[derive(PartialEq)]
struct GuardianReport {
    critical: bool,
    message: String,
    folders: Vec<MachineBuildFolder>,
    episode: MachineGuardian,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MachineConfig {
    pub sample_secs: u64,
    pub raw_retention_secs: u64,
    pub five_minute_retention_secs: u64,
    pub hourly_retention_secs: u64,
    pub disk_warn_percent: f64,
    pub disk_warn_bytes: u64,
    pub disk_hold_percent: f64,
    pub memory_warn_percent: f64,
    pub memory_warn_samples: usize,
    pub maintenance_rows: usize,
}

impl Default for MachineConfig {
    fn default() -> Self {
        Self {
            sample_secs: 15,
            raw_retention_secs: 24 * 3600,
            five_minute_retention_secs: 7 * 24 * 3600,
            hourly_retention_secs: 90 * 24 * 3600,
            disk_warn_percent: DiskWarningThresholds::DEFAULT_PERCENT,
            disk_warn_bytes: DiskWarningThresholds::DEFAULT_BYTES,
            disk_hold_percent: 5.0,
            memory_warn_percent: 5.0,
            memory_warn_samples: 3,
            maintenance_rows: 256,
        }
    }
}

impl MachineConfig {
    pub(crate) fn disk_warning_thresholds(&self) -> DiskWarningThresholds {
        DiskWarningThresholds { percent: self.disk_warn_percent, bytes: self.disk_warn_bytes }
    }
}

#[derive(Default)]
struct Latest {
    sample: Option<MachineSample>,
    warnings: Vec<String>,
    low_memory: usize,
    oom: Option<u64>,
    active: HashSet<String>,
}

#[derive(Serialize, Deserialize)]
struct SavedLatest {
    #[serde(flatten)]
    sample: MachineSample,
    #[serde(default)]
    warnings: Vec<String>,
    #[serde(default)]
    low_memory: usize,
    #[serde(default)]
    oom: Option<u64>,
}

pub struct Machines {
    pool: SqlitePool,
    tx: mpsc::Sender<(String, MachineSample)>,
    rx: Mutex<Option<mpsc::Receiver<(String, MachineSample)>>>,
    latest: Mutex<HashMap<String, Latest>>,
    guardian: Mutex<HashMap<c6_core::WorkerId, BTreeMap<String, GuardianReport>>>,
    maintenance_cursor: AtomicUsize,
    pub(crate) config: MachineConfig,
    started: Instant,
    pub(crate) disk_scan: Arc<tokio::sync::Semaphore>,
}

impl Machines {
    pub async fn open(path: &std::path::Path, config: MachineConfig) -> anyhow::Result<Self> {
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
        anyhow::ensure!(
            config.raw_retention_secs > 0
                && config.raw_retention_secs <= config.five_minute_retention_secs
                && config.five_minute_retention_secs <= config.hourly_retention_secs,
            "machine retention must be positive and ordered raw <= five minute <= hourly"
        );
        anyhow::ensure!(
            (0.0..=100.0).contains(&config.disk_warn_percent)
                && (0.0..=100.0).contains(&config.disk_hold_percent)
                && (0.0..=100.0).contains(&config.memory_warn_percent),
            "machine warning percentages must be between 0 and 100"
        );
        anyhow::ensure!((1..=4096).contains(&config.maintenance_rows), "machine maintenance_rows must be between 1 and 4096");
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new().max_connections(1).connect_with(options).await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS machine_samples (machine TEXT NOT NULL, tier INTEGER NOT NULL, bucket INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY(machine,tier,bucket))")
            .execute(&pool).await?;
        sqlx::query("CREATE INDEX IF NOT EXISTS machine_samples_tier_age ON machine_samples(tier,bucket)").execute(&pool).await?;
        sqlx::query("CREATE INDEX IF NOT EXISTS machine_samples_machine_age ON machine_samples(machine,bucket)").execute(&pool).await?;
        // Last observations survive a head restart, including offline workers.
        sqlx::query("CREATE TABLE IF NOT EXISTS machine_latest (machine TEXT PRIMARY KEY, data TEXT NOT NULL)").execute(&pool).await?;
        let mut latest = HashMap::new();
        for row in sqlx::query("SELECT machine,data FROM machine_latest").fetch_all(&pool).await? {
            if let Ok(saved) = serde_json::from_str::<SavedLatest>(&row.get::<String, _>("data")) {
                latest.insert(
                    row.get("machine"),
                    Latest {
                        oom: saved.oom.or(saved.sample.oom_kills),
                        sample: Some(saved.sample),
                        active: saved.warnings.iter().cloned().collect(),
                        warnings: saved.warnings,
                        low_memory: saved.low_memory,
                    },
                );
            }
        }
        let (tx, rx) = mpsc::channel(MAILBOX_CAPACITY);
        Ok(Self {
            pool,
            tx,
            rx: Mutex::new(Some(rx)),
            latest: Mutex::new(latest),
            guardian: Mutex::new(HashMap::new()),
            maintenance_cursor: AtomicUsize::new(0),
            config,
            started: Instant::now(),
            disk_scan: Arc::new(tokio::sync::Semaphore::new(1)),
        })
    }

    /// Returns whether the machine's observed guardian state changed.
    pub(crate) fn report_guardian_pressure(
        &self,
        worker: c6_core::WorkerId,
        critical: bool,
        message: String,
        mut folders: Vec<MachineBuildFolder>,
        episode: Option<MachineGuardian>,
    ) -> bool {
        folders.sort_by_key(|folder| std::cmp::Reverse(folder.bytes));
        folders.truncate(10);
        let mut guardian = self.guardian.lock().unwrap();
        let reports = guardian.entry(worker).or_default();
        let episode = episode.unwrap_or_else(|| MachineGuardian {
            since_ms: reports.get("").map_or_else(c6_core::now_ms, |prior| prior.episode.since_ms),
            ..Default::default()
        });
        // The empty key is reserved for pre-episode workers. Never let an old
        // unscoped warning survive the first report from an upgraded worker.
        if !episode.id.is_empty() {
            reports.retain(|id, report| id == &episode.id || (!id.is_empty() && report.episode.mount != episode.mount));
        }
        let id = episode.id.clone();
        let report = GuardianReport { critical, message, folders, episode };
        if reports.get(&id) == Some(&report) {
            return false;
        }
        reports.insert(id, report);
        true
    }

    pub(crate) fn clear_guardian_pressure(&self, worker: c6_core::WorkerId, episode_id: Option<&str>, mount: Option<&str>) -> bool {
        let mut guardian = self.guardian.lock().unwrap();
        if episode_id.is_none() && mount.is_none() {
            return guardian.remove(&worker).is_some();
        }
        let Some(reports) = guardian.get_mut(&worker) else { return false };
        let before = reports.len();
        reports.retain(|id, report| !episode_id.is_none_or(|want| id == want) || !mount.is_none_or(|want| report.episode.mount == want));
        let removed = reports.len() != before;
        if reports.is_empty() {
            guardian.remove(&worker);
        }
        removed
    }

    pub(crate) fn guardian_warning(&self, worker: c6_core::WorkerId) -> Option<String> {
        self.guardian.lock().unwrap().contains_key(&worker).then(|| GUARDIAN_PRESSURE_WARNING.to_owned())
    }

    fn guardian_machine_info(&self, worker: c6_core::WorkerId, console: bool) -> (Vec<String>, Vec<MachineGuardian>) {
        let reports = self.guardian.lock().unwrap();
        let Some(reports) = reports.get(&worker) else { return Default::default() };
        let mut warnings = vec![GUARDIAN_PRESSURE_WARNING.to_owned()];
        let mut episodes = Vec::new();
        if !console {
            return (warnings, episodes);
        }
        for report in reports.values() {
            episodes.push(report.episode.clone());
            warnings.push(report.message.clone());
            warnings.extend(report.folders.iter().map(|folder| {
                format!(
                    "Top disk consumer: {} ({}{} bytes{})",
                    folder.path,
                    if folder.partial { "at least " } else { "" },
                    folder.bytes,
                    if folder.partial { ", scan incomplete" } else { "" }
                )
            }));
        }
        episodes.sort_by(|a, b| (a.since_ms, &a.id).cmp(&(b.since_ms, &b.id)));
        (warnings, episodes)
    }

    /// Never await telemetry on the worker-link ingest/acknowledgement path.
    pub fn record(&self, machine: String, sample: MachineSample) {
        self.record_at(machine, sample, c6_core::now_ms());
    }

    fn record_at(&self, machine: String, mut sample: MachineSample, received_ms: i64) {
        // Telemetry is not replayed history. Reject ancient/far-future payloads,
        // and use head receipt time so a worker clock correction cannot freeze
        // latest/history. The small mailbox and payload caps also bound memory.
        if sample.at_ms.abs_diff(received_ms) > 5 * 60 * 1000
            || sample.sessions.len() > 512
            || sample.disks.len() > 128
            || sample.pressure.len() > 32
            || sample.sessions.iter().any(|s| s.session_id.len() > 128)
            || sample.disks.iter().any(|d| d.mount.len() > 1024 || d.filesystem.len() > 128)
            || sample.pressure.iter().any(|(k, v)| k.len() > 128 || v.len() > 4096)
            || !sample.cpu_percent.is_finite()
            || sample.load.iter().any(|n| !n.is_finite())
            || sample.sessions.iter().any(|s| !s.cpu_percent.is_finite())
        {
            return;
        }
        sample.at_ms = received_ms;
        if !matches!(serde_json::to_vec(&sample), Ok(json) if json.len() <= MAX_SAMPLE_BYTES) {
            return;
        }
        if self.tx.try_send((machine, sample)).is_err() {
            tracing::debug!("machine telemetry queue full or closed; dropping observation");
        }
    }

    fn observe(&self, machine: &str, sample: &MachineSample) -> Vec<String> {
        let mut all = self.latest.lock().unwrap();
        let state = all.entry(machine.to_owned()).or_default();
        if state.sample.as_ref().is_some_and(|old| old.at_ms == sample.at_ms) {
            return Vec::new();
        }
        if state.sample.as_ref().is_some_and(|old| {
            sample.at_ms < old.at_ms
                || sample.at_ms.saturating_sub(old.at_ms) > self.config.sample_secs.max(1).saturating_mul(2000).min(i64::MAX as u64) as i64
        }) {
            // An offline gap is not evidence of sustained memory pressure.
            state.low_memory = 0;
        }
        let mut warnings = Vec::new();
        let thresholds = self.config.disk_warning_thresholds();
        for disk in sample.disks.iter().filter(|disk| disk.total > 0) {
            let warning = format!("Low disk space on {}", disk.mount);
            if thresholds.warning(disk.total, disk.available)
                || (state.active.contains(&warning) && !thresholds.recovered(disk.total, disk.available))
            {
                warnings.push(warning);
            }
        }
        for warning in &state.active {
            if let Some(mount) = warning.strip_prefix("Low disk space on ")
                && !sample.disks.iter().any(|disk| disk.mount == mount && disk.total > 0)
            {
                // An absent/unknown mount is not positive recovery evidence.
                warnings.push(warning.clone());
            }
        }
        if sample.memory_total > 0
            && (sample.memory_available as f64 / sample.memory_total as f64) * 100.0 < self.config.memory_warn_percent
        {
            state.low_memory = state.low_memory.saturating_add(1);
        } else {
            state.low_memory = 0;
        }
        if state.low_memory >= self.config.memory_warn_samples.max(1) {
            warnings.push("Sustained low available memory".into());
        }
        let new_oom = matches!((state.oom, sample.oom_kills), (Some(old), Some(new)) if new > old);
        if new_oom {
            warnings.push("New OOM kill".into());
        }
        state.oom = sample.oom_kills.or(state.oom);
        let active: HashSet<_> = warnings.iter().cloned().collect();
        let newly_active =
            warnings.iter().filter(|w| !state.active.contains(*w) || (new_oom && w.as_str() == "New OOM kill")).cloned().collect();
        state.active = active;
        state.warnings = warnings;
        state.sample = Some(sample.clone());
        newly_active
    }

    #[cfg(test)]
    async fn samples(&self, machine: &str, q: MachineSamplesQuery, now: i64) -> anyhow::Result<Vec<MachineSample>> {
        self.sample_history(machine, q, now, None).await
    }

    pub(crate) async fn sample_history(
        &self,
        machine: &str,
        q: MachineSamplesQuery,
        now: i64,
        projection: Option<(&SqlitePool, Option<&str>)>,
    ) -> anyhow::Result<Vec<MachineSample>> {
        let to = q.to_ms.unwrap_or(now);
        let default_range = self.config.hourly_retention_secs.min(24 * 3600) as i64 * 1000;
        let from = q.from_ms.unwrap_or(to.saturating_sub(default_range));
        let max_range = self.config.hourly_retention_secs.min(366 * 24 * 3600).saturating_mul(1000) as i64;
        if from > to || to.saturating_sub(from) > max_range || q.limit == Some(0) {
            return Err(bad_request("invalid machine sample range or limit"));
        }
        let limit = q.limit.unwrap_or(480).min(2000);
        let mut rows = sqlx::query("SELECT data FROM machine_samples WHERE machine=? AND bucket>=? AND bucket<=? ORDER BY bucket LIMIT ?")
            .bind(machine)
            .bind(from.saturating_sub(3600 * 1000))
            .bind(to)
            .bind((MAX_QUERY_ROWS + 1) as i64)
            .fetch(&self.pool);
        let mut points = Vec::new();
        let mut bytes = 0;
        let mut count = 0;
        while let Some(row) = rows.try_next().await? {
            count += 1;
            let data: String = row.get("data");
            bytes += data.len();
            if count > MAX_QUERY_ROWS || bytes > MAX_QUERY_BYTES {
                return Err(bad_request("machine history exceeds the input budget; request a narrower time range"));
            }
            let p: MachineSample = serde_json::from_str(&data)?;
            if p.at_ms >= from && p.at_ms <= to {
                points.push(p);
            }
        }
        drop(rows);
        if let Some((pool, realm)) = projection {
            // Combine per-point usage before the response takes peaks.
            // Stored retention buckets already carry per-actor peaks and
            // cannot recover whether those actors peaked simultaneously.
            project_session_usage(pool, realm, points.iter_mut()).await?;
        }
        points.sort_by_key(|p| p.at_ms);
        // Bound the response without silently discarding the newest history.
        if points.len() <= limit {
            return Ok(points);
        }
        let width = to.saturating_sub(from).saturating_add(1).div_euclid(limit as i64).saturating_add(1);
        let mut buckets = BTreeMap::new();
        for point in points {
            let key = point.at_ms.saturating_sub(from).div_euclid(width);
            buckets.entry(key).and_modify(|old| merge_peak(old, &point)).or_insert(point);
        }
        Ok(buckets.into_values().collect())
    }

    async fn write_batch(&self, batch: &[(String, MachineSample)]) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        for (machine, sample) in batch {
            let bucket = sample.at_ms.div_euclid(15_000).saturating_mul(15_000);
            let old: Option<String> = sqlx::query_scalar("SELECT data FROM machine_samples WHERE machine=? AND tier=0 AND bucket=?")
                .bind(machine)
                .bind(bucket)
                .fetch_optional(&mut *tx)
                .await?;
            let mut point = sample.clone();
            if let Some(old) = old {
                let mut old = serde_json::from_str(&old)?;
                merge_peak(&mut old, sample);
                point = old;
            }
            sqlx::query("INSERT OR REPLACE INTO machine_samples VALUES (?,0,?,?)")
                .bind(machine)
                .bind(bucket)
                .bind(serde_json::to_string(&point)?)
                .execute(&mut *tx)
                .await?;
            // Observation order is checked in memory; persist the actual latest.
            let data = self
                .latest
                .lock()
                .unwrap()
                .get(machine)
                .and_then(|s| {
                    s.sample.as_ref().map(|sample| SavedLatest {
                        sample: sample.clone(),
                        warnings: s.warnings.clone(),
                        low_memory: s.low_memory,
                        oom: s.oom,
                    })
                })
                .map(|saved| serde_json::to_string(&saved))
                .transpose()?;
            if let Some(data) = data {
                sqlx::query("INSERT OR REPLACE INTO machine_latest VALUES (?,?)").bind(machine).bind(data).execute(&mut *tx).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    async fn compact(&self, now: i64) -> anyhow::Result<usize> {
        let millis = |secs: u64| secs.saturating_mul(1000).min(i64::MAX as u64) as i64;
        let raw = now.saturating_sub(millis(self.config.raw_retention_secs));
        let five = now.saturating_sub(millis(self.config.five_minute_retention_secs));
        let hourly = now.saturating_sub(millis(self.config.hourly_retention_secs));
        let mut tx = self.pool.begin().await?;
        let mut remaining = self.config.maintenance_rows;
        let start = self.maintenance_cursor.fetch_add(1, Ordering::Relaxed) % 3;
        // Reserve a share for expiration and each rollup before recycling spare
        // capacity. Rotate the extra rows so budgets of one or two cannot starve
        // any category, even with a permanently replenished raw backlog.
        for turn in 0..6 {
            if remaining == 0 {
                break;
            }
            let offset = turn % 3;
            let category = (start + offset) % 3;
            let limit = if turn < 3 {
                self.config.maintenance_rows / 3 + usize::from(offset < self.config.maintenance_rows % 3)
            } else {
                remaining
            };
            if limit == 0 {
                continue;
            }
            if category == 0 {
                let expired = sqlx::query("DELETE FROM machine_samples WHERE rowid IN (SELECT rowid FROM machine_samples WHERE tier IN (0,1,2) AND bucket < ? AND json_extract(data,'$.at_ms') < ? ORDER BY tier,bucket LIMIT ?)")
                    .bind(hourly)
                    .bind(hourly)
                    .bind(limit as i64)
                    .execute(&mut *tx)
                    .await?.rows_affected() as usize;
                remaining -= expired;
                continue;
            }
            // Existing destination points join the same deterministic bucket,
            // retaining resource peaks and low-space warnings.
            let (source, cutoff, target, width) = if category == 1 { (0_i64, raw, 1_i64, 300_000_i64) } else { (1, five, 2, 3_600_000) };
            let rows = sqlx::query("SELECT machine,bucket,data FROM machine_samples WHERE tier=? AND bucket<? AND json_extract(data,'$.at_ms')<? ORDER BY bucket LIMIT ?")
                .bind(source)
                .bind(cutoff)
                .bind(cutoff)
                .bind(limit as i64)
                .fetch_all(&mut *tx)
                .await?;
            for row in rows {
                remaining -= 1;
                let machine: String = row.get("machine");
                let bucket: i64 = row.get("bucket");
                let next_bucket = bucket.div_euclid(width).saturating_mul(width);
                let mut point: MachineSample = serde_json::from_str(&row.get::<String, _>("data"))?;
                let existing: Option<String> =
                    sqlx::query_scalar("SELECT data FROM machine_samples WHERE machine=? AND tier=? AND bucket=?")
                        .bind(&machine)
                        .bind(target)
                        .bind(next_bucket)
                        .fetch_optional(&mut *tx)
                        .await?;
                if let Some(existing) = existing {
                    merge_peak(&mut point, &serde_json::from_str(&existing)?);
                }
                sqlx::query("INSERT OR REPLACE INTO machine_samples VALUES (?,?,?,?)")
                    .bind(&machine)
                    .bind(target)
                    .bind(next_bucket)
                    .bind(serde_json::to_string(&point)?)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("DELETE FROM machine_samples WHERE machine=? AND tier=? AND bucket=?")
                    .bind(&machine)
                    .bind(source)
                    .bind(bucket)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
        Ok(self.config.maintenance_rows - remaining)
    }
}

/// A bucket is a peak envelope, not an average or a fabricated simultaneous
/// observation. Its timestamp is the latest contributing observation.
fn merge_peak(old: &mut MachineSample, new: &MachineSample) {
    let newer = new.at_ms >= old.at_ms;
    old.at_ms = old.at_ms.max(new.at_ms);
    old.cpu_percent = old.cpu_percent.max(new.cpu_percent);
    old.cpu_count = old.cpu_count.max(new.cpu_count);
    for (a, b) in old.load.iter_mut().zip(new.load) {
        *a = a.max(b);
    }
    old.memory_used = old.memory_used.max(new.memory_used);
    if old.memory_total == 0 {
        old.memory_available = new.memory_available;
    } else if new.memory_total > 0 {
        old.memory_available = old.memory_available.min(new.memory_available);
    }
    old.memory_total = old.memory_total.max(new.memory_total);
    old.swap_used = old.swap_used.max(new.swap_used);
    old.swap_total = old.swap_total.max(new.swap_total);
    old.oom_kills = old.oom_kills.max(new.oom_kills);
    if newer {
        old.pressure = new.pressure.clone();
    }
    while old.pressure.len() > 32 {
        old.pressure.pop_last();
    }
    for disk in &new.disks {
        if let Some(prior) = old.disks.iter_mut().find(|d| d.mount == disk.mount) {
            prior.available = prior.available.min(disk.available);
            prior.used = prior.used.max(disk.used);
            prior.total = prior.total.max(disk.total);
            prior.inodes_used = prior.inodes_used.max(disk.inodes_used);
        } else {
            old.disks.push(disk.clone());
        }
    }
    old.disks.sort_by(|a, b| {
        let free = |d: &MachineDisk| if d.total == 0 { 1.0 } else { d.available as f64 / d.total as f64 };
        free(a).total_cmp(&free(b)).then(a.mount.cmp(&b.mount))
    });
    old.disks.truncate(128);
    for session in &new.sessions {
        if let Some(prior) = old.sessions.iter_mut().find(|s| s.session_id == session.session_id) {
            prior.cpu_percent = prior.cpu_percent.max(session.cpu_percent);
            prior.rss = prior.rss.max(session.rss);
        } else {
            old.sessions.push(session.clone());
        }
    }
    old.sessions.sort_by(|a, b| b.cpu_percent.total_cmp(&a.cpu_percent).then(b.rss.cmp(&a.rss)));
    old.sessions.truncate(512);
}

pub fn spawn(st: &Arc<HeadState>) {
    let Some(rx) = st.machines.rx.lock().unwrap().take() else { return };
    let mut sampler = None;
    spawn_tasks(st, st.shutdown.clone(), Some(Box::new(move || sampler.get_or_insert_with(c6_core::machines::Sampler::new).sample())), rx);
}

type SampleFn = Box<dyn FnMut() -> MachineSample + Send>;

// The lease owner is generic so lifecycle tests can isolate telemetry's
// reference from unrelated head background tasks without mocking the loops.
trait HeadRef: Send + Sync {
    fn head(&self) -> &HeadState;
}

impl HeadRef for HeadState {
    fn head(&self) -> &HeadState {
        self
    }
}

fn spawn_tasks<S: HeadRef + 'static>(
    st: &Arc<S>,
    shutdown: tokio_util::sync::CancellationToken,
    sampler: Option<SampleFn>,
    mut rx: mpsc::Receiver<(String, MachineSample)>,
) -> Vec<tokio::task::JoinHandle<()>> {
    let weak = Arc::downgrade(st);
    let stop = shutdown.clone();
    let writer = tokio::spawn(async move {
        loop {
            let item = tokio::select! {
                _ = stop.cancelled() => break,
                item = rx.recv() => item,
            };
            let Some(item) = item else { break };
            let Some(lease) = weak.upgrade() else { break };
            let st = lease.head();
            let mut batch = vec![item];
            while batch.len() < 128 {
                match rx.try_recv() {
                    Ok(item) => batch.push(item),
                    Err(_) => break,
                }
            }
            for (id, sample) in &batch {
                let warnings = st.machines.observe(id, sample);
                if !warnings.is_empty() {
                    let name = if id == "head" {
                        "Head".to_owned()
                    } else if let Ok(worker) = id.parse::<c6_core::WorkerId>() {
                        st.store
                            .worker(worker)
                            .await
                            .ok()
                            .flatten()
                            .map(|worker| worker.name)
                            .filter(|name| !name.is_empty())
                            .unwrap_or_else(|| id.clone())
                    } else {
                        id.clone()
                    };
                    st.notifier.send(crate::notify::Note {
                        event: "machine",
                        title: format!("Machine {name} needs attention"),
                        message: warnings.join("; "),
                        priority: "high",
                        path: Some("/machines".into()),
                        ..Default::default()
                    });
                }
            }
            if let Err(e) = st.machines.write_batch(&batch).await {
                tracing::warn!("storing machine telemetry: {e:#}");
            }
        }
    });
    let weak = Arc::downgrade(st);
    let stop = shutdown.clone();
    let maintenance = tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_secs(60));
        loop {
            tokio::select! { _ = stop.cancelled() => break, _ = timer.tick() => {} }
            let Some(st) = weak.upgrade() else { break };
            if let Err(e) = st.head().machines.compact(c6_core::now_ms()).await {
                tracing::warn!("compacting machine telemetry: {e:#}");
            }
        }
    });
    let mut tasks = vec![writer, maintenance];
    let Some(mut sampler) = sampler else { return tasks };
    let weak = Arc::downgrade(st);
    let every = Duration::from_secs(st.head().machines.config.sample_secs.max(1));
    tasks.push(tokio::spawn(async move {
        let mut timer = tokio::time::interval(every);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! { _ = shutdown.cancelled() => break, _ = timer.tick() => {} }
            if weak.strong_count() == 0 {
                break;
            }
            // Initialization and probing run without a HeadState lease. Even
            // a blocked OS probe must not keep the head and its stores alive.
            match tokio::task::spawn_blocking(move || {
                let sample = sampler();
                (sampler, sample)
            })
            .await
            {
                Ok((next, sample)) => {
                    sampler = next;
                    if shutdown.is_cancelled() {
                        break;
                    }
                    let Some(st) = weak.upgrade() else { break };
                    st.head().machines.record("head".into(), sample);
                }
                Err(e) => {
                    tracing::warn!("sampling head machine: {e}");
                    break;
                }
            }
        }
    }));
    tasks
}

pub async fn inventory(st: &HeadState, caller: &crate::realms::Caller) -> anyhow::Result<Vec<Machine>> {
    let workers = crate::api::workers_snapshot(st).await?;
    let visible: Vec<_> =
        workers.into_iter().filter(|w| caller.realm.as_deref().is_none_or(|r| crate::realms::serves(&w.realms, r))).collect();
    let observations: HashMap<_, _> =
        st.machines.latest.lock().unwrap().iter().map(|(id, s)| (id.clone(), (s.sample.clone(), s.warnings.clone()))).collect();
    let observation = |id: &str| observations.get(id).cloned().unwrap_or_default();
    let (last_sample, warnings) = observation("head");
    let disks = last_sample.as_ref().map(|sample| sample.disks.clone()).unwrap_or_default();
    let (databases, data_disk, updates) = if caller.realm.is_none() {
        let data = st.data_dir.clone();
        let knowledge = crate::knowledge::dir(st);
        let (databases, data_disk) =
            tokio::task::spawn_blocking(move || (database_sizes(&data, &knowledge), disk_for_path(&data, &disks))).await?;
        (databases, data_disk, Some(crate::updates::status(st).await?))
    } else {
        (Vec::new(), None, None)
    };
    let update = updates.as_ref().map(serde_json::to_value).transpose()?.unwrap_or_default();
    let mut by_machine: std::collections::HashMap<_, _> =
        updates.into_iter().flat_map(|u| u.machines).filter(|u| !u.state.is_empty()).map(|u| (u.machine.clone(), u)).collect();
    let mut result = vec![Machine {
        id: "head".into(),
        name: "Head".into(),
        hostname: gethostname::gethostname().to_string_lossy().into_owned(),
        role: "head".into(),
        version: Some(st.updates.version.clone()),
        online: true,
        sample_secs: st.machines.config.sample_secs.max(1),
        last_sample,
        warnings,
        worker: None,
        guardian: Vec::new(),
        update: by_machine.remove("head"),
        head: caller.realm.is_none().then(|| HeadMachineInfo {
            uptime_secs: st.machines.started.elapsed().as_secs(),
            data_dir: st.data_dir.display().to_string(),
            data_disk,
            databases,
            connected_workers: visible.iter().filter(|w| w.status == c6_api::WorkerStatus::Online).count(),
            update,
        }),
    }];
    for worker in visible {
        let id = worker.id.to_string();
        let (last_sample, mut warnings) = observation(&id);
        let (guardian_warnings, guardian) = if worker.status != c6_api::WorkerStatus::Revoked {
            st.machines.guardian_machine_info(c6_core::WorkerId(worker.id), caller.realm.is_none())
        } else {
            Default::default()
        };
        warnings.extend(guardian_warnings);
        result.push(Machine {
            update: by_machine.remove(&id),
            guardian,
            id,
            name: worker.name.clone(),
            hostname: worker.hostname.clone(),
            role: "worker".into(),
            version: worker.version.clone(),
            online: worker.status == c6_api::WorkerStatus::Online,
            sample_secs: st.machines.config.sample_secs.max(1),
            last_sample,
            warnings,
            worker: Some(worker),
            head: None,
        });
    }
    project_session_usage(st.store.pool(), caller.realm.as_deref(), result.iter_mut().filter_map(|m| m.last_sample.as_mut())).await?;
    Ok(result)
}

fn database_sizes(data: &std::path::Path, knowledge: &std::path::Path) -> Vec<MachineDatabase> {
    let mut dirs = vec![data.to_path_buf(), knowledge.to_path_buf()];
    // The knowledge module owns the root path; each realm's actual databases
    // live one directory below its realms folder. Never open a realm merely
    // to report sizes, or follow arbitrary directory symlinks.
    if let Ok(entries) = std::fs::read_dir(knowledge.join("realms")) {
        dirs.extend(entries.filter_map(Result::ok).take(1000).filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()));
    }
    let mut result = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        for entry in entries.filter_map(Result::ok) {
            if !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let path = entry.path();
            let filename = entry.file_name().to_string_lossy().into_owned();
            if ![".db", ".sqlite", ".db-wal", ".db-shm", ".sqlite-wal", ".sqlite-shm"].iter().any(|suffix| filename.ends_with(suffix)) {
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                result.push(MachineDatabase { name: path.strip_prefix(data).unwrap_or(&path).display().to_string(), bytes: meta.len() });
            }
        }
    }
    result.sort_by(|a, b| a.name.cmp(&b.name));
    result
}

fn disk_for_path(path: &std::path::Path, disks: &[MachineDisk]) -> Option<MachineDisk> {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // APFS firmlinks need device identity: /private may belong to
        // /System/Volumes/Data even though that is not a lexical ancestor.
        if let Ok(data) = std::fs::metadata(&canonical)
            && let Some(disk) = disks
                .iter()
                .filter(|disk| std::fs::metadata(&disk.mount).is_ok_and(|mount| mount.dev() == data.dev()))
                .max_by_key(|disk| (canonical.starts_with(&disk.mount), disk.mount.len()))
        {
            return Some(disk.clone());
        }
    }
    disks.iter().filter(|disk| canonical.starts_with(&disk.mount)).max_by_key(|disk| disk.mount.len()).cloned()
}

fn investigation_roots(data: &std::path::Path, home: Option<&std::path::Path>, temp: &std::path::Path) -> (Vec<std::path::PathBuf>, bool) {
    use std::path::{Path, PathBuf};
    fn add(roots: &mut Vec<PathBuf>, path: &Path, partial: &mut bool) {
        if roots.len() >= 64 {
            *partial = true;
            return;
        }
        // Canonicalize trusted roots only (/tmp is a macOS symlink); the
        // underlying scanner still never follows traversal symlinks.
        match path.canonicalize() {
            Ok(path) if path.is_dir() => {
                if roots.iter().any(|root| path.starts_with(root)) {
                    return;
                }
                if roots.iter().any(|root| root.starts_with(&path)) {
                    *partial = true;
                    return;
                }
                roots.push(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            _ => *partial = true,
        }
    }
    fn children(roots: &mut Vec<PathBuf>, path: &Path, partial: &mut bool) {
        if path.canonicalize().is_ok_and(|path| roots.iter().any(|root| path.starts_with(root))) {
            return;
        }
        let Ok(entries) = std::fs::read_dir(path) else {
            *partial = true;
            return;
        };
        let entries: Vec<_> = entries.take(129).collect();
        *partial |= entries.len() > 128;
        let mut paths = Vec::new();
        for entry in entries.into_iter().take(128) {
            match entry.and_then(|e| Ok((e.file_type()?, e.path()))) {
                Ok((kind, path)) if kind.is_dir() => paths.push(path),
                Ok(_) => {}
                Err(_) => *partial = true,
            }
        }
        paths.sort();
        for path in paths {
            add(roots, &path, partial);
        }
    }
    let mut roots = Vec::new();
    let mut partial = false;
    add(&mut roots, data, &mut partial);
    if let Some(home) = home {
        for path in [home.join("targets"), home.join(".cargo")] {
            add(&mut roots, &path, &mut partial);
        }
    }
    // Never let a broad home/temp ancestor erase the prioritized state root.
    add(&mut roots, temp, &mut partial);
    children(&mut roots, temp, &mut partial);
    if let Some(home) = home {
        children(&mut roots, home, &mut partial);
    }
    (roots, partial)
}

pub(crate) fn investigate_disk(data: &std::path::Path, home: Option<&std::path::Path>, temp: &std::path::Path) -> MachineDiskScan {
    let started = Instant::now();
    let (roots, partial) = investigation_roots(data, home, temp);
    scan_each(
        &roots,
        partial,
        c6_core::now_ms(),
        || started.elapsed(),
        |root, limits| c6_core::machines::scan_disk(&[root.to_path_buf()], limits),
    )
}

fn scan_each(
    roots: &[std::path::PathBuf],
    partial: bool,
    at_ms: i64,
    elapsed: impl Fn() -> Duration,
    mut scan: impl FnMut(&std::path::Path, c6_core::machines::DiskScanLimits) -> MachineDiskScan,
) -> MachineDiskScan {
    let limits = c6_core::machines::DiskScanLimits::default();
    let mut result = MachineDiskScan { at_ms, partial, ..Default::default() };
    let mut remaining = limits.max_entries;
    for (i, root) in roots.iter().enumerate() {
        let time = limits.max_duration.saturating_sub(elapsed());
        if remaining == 0 || time.is_zero() {
            result.partial = true;
            break;
        }
        let count = roots.len() - i;
        let share = c6_core::machines::DiskScanLimits {
            max_entries: (remaining / count).max(1),
            max_duration: time / count as u32,
            max_folders: limits.max_folders,
        };
        let part = scan(root, share);
        remaining = remaining.saturating_sub(part.entries);
        result.entries += part.entries;
        result.partial |= part.partial;
        result.folders.extend(part.folders);
    }
    result.folders.sort_by(|a, b| b.bytes.cmp(&a.bytes).then(a.path.cmp(&b.path)));
    result.folders.truncate(limits.max_folders);
    result
}

/// Map the payload's attributed process trees to their user conversations.
/// Follow actual ancestry, but never carry usage across realm boundaries.
async fn visible_session_roots(pool: &SqlitePool, realm: Option<&str>, ids: HashSet<String>) -> anyhow::Result<HashMap<String, String>> {
    let ids: Vec<String> = ids.into_iter().collect();
    let mut roots = HashMap::new();
    for chunk in ids.chunks(SESSION_QUERY_CHUNK) {
        roots.extend(
            sqlx::query_as::<_, (String, String)>(concat!(
                "WITH RECURSIVE owners(origin, id, parent_id, realm) AS (\
                 SELECT id, id, parent_id, realm FROM sessions \
                 WHERE id IN (SELECT value FROM json_each(?1)) AND (?2 IS NULL OR realm = ?2) \
                 UNION SELECT o.origin, s.id, s.parent_id, s.realm FROM owners o \
                 JOIN sessions s ON s.id = o.parent_id AND s.realm = o.realm\
             ) SELECT origin, id FROM owners WHERE ",
                crate::store::user_session_sql!(),
            ))
            .bind(serde_json::to_string(chunk)?)
            .bind(realm)
            .fetch_all(pool)
            .await?,
        );
    }
    Ok(roots)
}

async fn project_session_usage<'a>(
    pool: &SqlitePool,
    realm: Option<&str>,
    samples: impl Iterator<Item = &'a mut MachineSample>,
) -> anyhow::Result<()> {
    let samples = samples.collect::<Vec<_>>();
    let ids = samples.iter().flat_map(|s| s.sessions.iter().map(|s| s.session_id.clone())).collect();
    let roots = visible_session_roots(pool, realm, ids).await?;
    for sample in samples {
        let mut grouped = BTreeMap::<&str, (f64, u64)>::new();
        for usage in &sample.sessions {
            let Some(root) = roots.get(&usage.session_id) else { continue };
            let (cpu, rss) = grouped.entry(root).or_default();
            *cpu = (*cpu + usage.cpu_percent).clamp(-f64::MAX, f64::MAX);
            *rss = rss.saturating_add(usage.rss);
        }
        sample.sessions =
            grouped.into_iter().map(|(id, (cpu_percent, rss))| MachineSessionUsage { session_id: id.into(), cpu_percent, rss }).collect();
    }
    Ok(())
}

pub async fn authorize(st: &HeadState, caller: &crate::realms::Caller, id: &str) -> anyhow::Result<()> {
    if id == "head" {
        return Ok(());
    }
    let workers = crate::api::workers_snapshot(st).await?;
    if workers.iter().any(|w| w.id.to_string() == id && caller.realm.as_deref().is_none_or(|r| crate::realms::serves(&w.realms, r))) {
        Ok(())
    } else {
        Err(crate::not_found("machine not found"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn idle_tasks_and_blocked_sampling_do_not_retain_head_state() {
        struct IsolatedHead(Arc<HeadState>);
        impl HeadRef for IsolatedHead {
            fn head(&self) -> &HeadState {
                &self.0
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let head = crate::start(crate::HeadConfig {
            data_dir: temp.path().to_owned(),
            bind: vec!["127.0.0.1".parse().unwrap()],
            ui_port: 0,
            worker_port: 0,
            auth: false,
            ..Default::default()
        })
        .await
        .unwrap();
        // Other head tasks have independent lifetimes. Give the exact
        // production loops an isolated owner of one real HeadState reference,
        // so only telemetry can retain the lease measured below.
        let state = Arc::new(IsolatedHead(head.state.clone()));
        head.shutdown().await.unwrap();

        // Exercise the real writer/maintenance loops with sampling disabled
        // and a separate uncancelled lifetime. The fixture's shutdown token
        // must not mask a strong lease held by an idle telemetry task.
        let stop = tokio_util::sync::CancellationToken::new();
        let (_tx, rx) = mpsc::channel(1);
        let tasks = spawn_tasks(&state, stop.clone(), None, rx);
        tokio::task::yield_now().await;
        tokio::time::timeout(
            Duration::from_secs(10),
            c6_testkit::eventually("idle telemetry tasks to release their state", || async {
                (Arc::strong_count(&state) == 1).then_some(())
            }),
        )
        .await
        .expect("idle telemetry retained its head lease");
        stop.cancel();
        for task in tasks {
            c6_testkit::within("idle telemetry task to stop", task).await.unwrap();
        }

        // A probe can block in the OS: verify that even an in-flight blocking
        // callback owns no HeadState. Both synchronization points are explicit.
        let stop = tokio_util::sync::CancellationToken::new();
        let (_tx, rx) = mpsc::channel(1);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let mut entered = Some(entered_tx);
        let tasks = spawn_tasks(
            &state,
            stop.clone(),
            Some(Box::new(move || {
                if let Some(entered) = entered.take() {
                    let _ = entered.send(());
                }
                let _ = release_rx.recv();
                MachineSample::default()
            })),
            rx,
        );
        c6_testkit::within("the controlled sampler to block", entered_rx).await.unwrap();
        tokio::time::timeout(
            Duration::from_secs(10),
            c6_testkit::eventually("the blocked sampler to release its state", || async { (Arc::strong_count(&state) == 1).then_some(()) }),
        )
        .await
        .expect("the blocked sampler retained its head lease");
        let weak = Arc::downgrade(&state);
        drop(state);
        assert!(weak.upgrade().is_none(), "telemetry must release its owned head lease");
        release_tx.send(()).unwrap();
        stop.cancel();
        for task in tasks {
            c6_testkit::within("telemetry task to stop after head drop", task).await.unwrap();
        }
    }

    const GIB: u64 = 1024 * 1024 * 1024;

    fn sample(at_ms: i64, cpu: f64, free: u64) -> MachineSample {
        MachineSample {
            at_ms,
            cpu_percent: cpu,
            cpu_count: 8,
            memory_total: 1000,
            memory_available: free,
            memory_used: 1000 - free,
            disks: vec![MachineDisk {
                mount: "/".into(),
                filesystem: "apfs".into(),
                total: 1000 * GIB,
                available: free * GIB,
                used: (1000 - free) * GIB,
                inodes_used: None,
            }],
            ..Default::default()
        }
    }

    fn disk_sample(at_ms: i64, total: u64, available: u64) -> MachineSample {
        MachineSample {
            at_ms,
            disks: vec![MachineDisk { mount: "/fixture".into(), total, available, used: total - available, ..Default::default() }],
            ..Default::default()
        }
    }

    async fn store() -> (tempfile::TempDir, Machines) {
        let temp = tempfile::tempdir().unwrap();
        let store = Machines::open(&temp.path().join("machines.sqlite"), Default::default()).await.unwrap();
        (temp, store)
    }

    #[tokio::test]
    async fn retention_uses_deterministic_peak_buckets_and_keeps_latest() {
        let (temp, store) = store().await;
        let day = 86_400_000;
        let now = 100 * day;
        let times = [
            (now - 91 * day, 5.0, 500),
            (now - 8 * day, 50.0, 500),
            (now - 8 * day + 15_000, 75.0, 10),
            (now - 2 * day, 90.0, 20),
            (now - 2 * day + 15_000, 10.0, 500),
            (now - 15_000, 3.0, 800),
        ];
        let batch: Vec<(String, MachineSample)> =
            times.into_iter().map(|(at, cpu, free)| ("worker".into(), sample(at, cpu, free))).collect();
        for (id, sample) in &batch {
            store.observe(id, sample);
        }
        store.write_batch(&batch).await.unwrap();
        store.compact(now).await.unwrap();
        let tiers: Vec<(i64, i64)> =
            sqlx::query_as("SELECT tier,count(*) FROM machine_samples GROUP BY tier ORDER BY tier").fetch_all(&store.pool).await.unwrap();
        assert_eq!(tiers, vec![(0, 1), (1, 1), (2, 1)]);
        let q = MachineSamplesQuery { from_ms: Some(now - 90 * day), to_ms: Some(now), limit: Some(100) };
        let points = store.samples("worker", q.clone(), now).await.unwrap();
        assert_eq!(points.len(), 3);
        assert_eq!((points[0].cpu_percent, points[0].memory_available), (75.0, 10));
        assert_eq!((points[1].cpu_percent, points[1].disks[0].available), (90.0, 20 * GIB));
        store.compact(now).await.unwrap();
        assert_eq!(store.samples("worker", q, now).await.unwrap(), points);
        store.pool.close().await;
        let reopened = Machines::open(&temp.path().join("machines.sqlite"), Default::default()).await.unwrap();
        assert_eq!(reopened.latest.lock().unwrap()["worker"].sample.as_ref().unwrap().at_ms, now - 15_000);
    }

    #[tokio::test]
    async fn disk_warning_uses_percent_or_bytes_and_recovers_with_hysteresis() {
        let (_temp, store) = store().await;
        let large = 2048 * GIB;
        let small = 100 * GIB;
        let warning = vec!["Low disk space on /fixture"];

        // 11% of 2 TiB is well over 30 GiB, but falls below 15%.
        assert_eq!(store.observe("percent", &disk_sample(1, large, large * 11 / 100)), warning);
        // 29 GiB of 100 GiB is well over 15%, but falls below 30 GiB.
        assert_eq!(store.observe("bytes", &disk_sample(1, small, 29 * GIB)), warning);

        assert!(store.observe("percent", &disk_sample(2, large, large * 16 / 100)).is_empty());
        assert!(store.observe("bytes", &disk_sample(2, small, 31 * GIB)).is_empty());
        assert_eq!(store.latest.lock().unwrap()["percent"].warnings, warning);
        assert_eq!(store.latest.lock().unwrap()["bytes"].warnings, warning);

        assert!(store.observe("percent", &disk_sample(3, large, large * 18 / 100)).is_empty());
        assert!(store.observe("bytes", &disk_sample(3, small, 32 * GIB)).is_empty());
        assert!(store.latest.lock().unwrap()["percent"].warnings.is_empty());
        assert!(store.latest.lock().unwrap()["bytes"].warnings.is_empty());
    }

    #[tokio::test]
    async fn missing_or_unknown_mounts_do_not_rearm_disk_warning_episodes() {
        let (_temp, store) = store().await;
        let total = 2000 * GIB;
        assert_eq!(store.observe("worker", &disk_sample(1, total, 220 * GIB)), ["Low disk space on /fixture"]);
        assert!(store.observe("worker", &MachineSample { at_ms: 2, ..Default::default() }).is_empty());
        assert_eq!(store.latest.lock().unwrap()["worker"].warnings, ["Low disk space on /fixture"]);
        assert!(store.observe("worker", &disk_sample(3, 0, 0)).is_empty());
        assert!(store.observe("worker", &disk_sample(4, total, 220 * GIB)).is_empty());
        assert!(store.observe("worker", &disk_sample(5, total, 400 * GIB)).is_empty());
        assert!(store.latest.lock().unwrap()["worker"].warnings.is_empty());
        assert_eq!(store.observe("worker", &disk_sample(6, total, 220 * GIB)), ["Low disk space on /fixture"]);
    }

    #[tokio::test]
    async fn disk_warning_thresholds_can_be_disabled_independently() {
        let large = 2048 * GIB;
        let small = 100 * GIB;
        for (percent, bytes, percent_warns, bytes_warns) in [(0.0, 30 * GIB, false, true), (15.0, 0, true, false), (0.0, 0, false, false)] {
            let temp = tempfile::tempdir().unwrap();
            let config = MachineConfig { disk_warn_percent: percent, disk_warn_bytes: bytes, ..Default::default() };
            let store = Machines::open(&temp.path().join("machines.sqlite"), config).await.unwrap();
            assert_eq!(!store.observe("percent", &disk_sample(1, large, large * 11 / 100)).is_empty(), percent_warns);
            assert_eq!(!store.observe("bytes", &disk_sample(1, small, 29 * GIB)).is_empty(), bytes_warns);
            if percent == 0.0 && bytes == 0 {
                assert!(store.observe("empty", &disk_sample(1, small, 0)).is_empty());
            }
        }
    }

    #[tokio::test]
    async fn guardian_pressure_reports_detect_episode_changes() {
        let (_temp, store) = store().await;
        let worker = c6_core::WorkerId(uuid::Uuid::nil());
        let report = |critical| store.report_guardian_pressure(worker, critical, "Synthetic disk pressure".into(), Vec::new(), None);

        assert!(report(false), "first warning is an onset");
        assert!(!report(false), "repeated warning is not an onset");
        assert!(report(true), "escalation is a change");
        assert!(!report(true), "repeated critical pressure is not an onset");
        assert!(store.clear_guardian_pressure(worker, None, None));
        assert!(report(true), "critical pressure can start a fresh episode");
        let mut metadata = MachineGuardian { id: "fixture-episode".into(), since_ms: 42, mount: "/synthetic".into(), ..Default::default() };
        let report = |episode| store.report_guardian_pressure(worker, true, "Synthetic disk pressure".into(), Vec::new(), Some(episode));
        assert!(report(metadata.clone()));
        assert!(!report(metadata.clone()));
        metadata.asked.push("fixture-owner".into());
        metadata.card_id = Some(491);
        metadata.available = Some(200);
        assert!(report(metadata.clone()), "handled-state metadata is a change even at the same severity");
        assert!(!report(metadata));
    }

    #[tokio::test]
    async fn warnings_notify_only_new_episodes_and_each_new_oom() {
        let (_temp, store) = store().await;
        let mut p = sample(1, 1.0, 40);
        p.oom_kills = Some(10);
        assert_eq!(store.observe("worker", &p), vec!["Low disk space on /"]);
        p.at_ms += 1;
        assert!(store.observe("worker", &p).is_empty());
        p.at_ms += 1;
        assert_eq!(store.observe("worker", &p), vec!["Sustained low available memory"]);
        p.at_ms += 1;
        p.oom_kills = Some(11);
        assert_eq!(store.observe("worker", &p), vec!["New OOM kill"]);
        p.at_ms += 1;
        p.oom_kills = Some(12);
        assert_eq!(store.observe("worker", &p), vec!["New OOM kill"]);
        assert!(store.observe("worker", &p).is_empty(), "duplicate timestamps never advance episodes");
        let healthy = sample(100, 1.0, 500);
        assert!(store.observe("worker", &healthy).is_empty());
        p.at_ms = 101;
        assert_eq!(store.observe("worker", &p), vec!["Low disk space on /"]);
    }

    #[tokio::test]
    async fn warning_episodes_survive_a_head_restart() {
        let (temp, store) = store().await;
        let p = sample(1, 1.0, 40);
        assert_eq!(store.observe("worker", &p), vec!["Low disk space on /"]);
        store.write_batch(&[("worker".into(), p)]).await.unwrap();
        store.pool.close().await;
        let reopened = Machines::open(&temp.path().join("machines.sqlite"), Default::default()).await.unwrap();
        assert!(reopened.observe("worker", &sample(2, 1.0, 40)).is_empty());
        assert_eq!(reopened.latest.lock().unwrap()["worker"].warnings, vec!["Low disk space on /"]);
    }

    #[tokio::test]
    async fn query_bounds_and_output_preserve_peaks() {
        let (_temp, store) = store().await;
        let batch: Vec<(String, MachineSample)> =
            (0..100).map(|n| ("head".into(), sample(n * 15_000, n as f64, 1000 - n as u64))).collect();
        store.write_batch(&batch).await.unwrap();
        let q = MachineSamplesQuery { from_ms: Some(0), to_ms: Some(1_500_000), limit: Some(10) };
        let points = store.samples("head", q, 1_500_000).await.unwrap();
        assert!(points.len() <= 10);
        assert_eq!(points.last().unwrap().cpu_percent, 99.0);
        for q in [
            MachineSamplesQuery { from_ms: Some(10), to_ms: Some(0), limit: None },
            MachineSamplesQuery { limit: Some(0), ..Default::default() },
            MachineSamplesQuery { from_ms: Some(0), to_ms: Some(100 * 86_400_000), limit: None },
        ] {
            assert!(store.samples("head", q, 0).await.is_err());
        }
    }

    #[tokio::test]
    async fn bounded_mailbox_drops_without_waiting() {
        let (_temp, store) = store().await;
        for n in 0..2000 {
            store.record_at("head".into(), sample(n, 1.0, 500), n);
        }
        assert_eq!(store.rx.lock().unwrap().as_ref().unwrap().len(), MAILBOX_CAPACITY);
    }

    #[test]
    fn database_sizes_include_actual_knowledge_realms_and_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let knowledge = dir.path().join("knowledge");
        std::fs::create_dir_all(knowledge.join("realms/private")).unwrap();
        for name in ["c6h.db", "c6h.db-wal", "machines.sqlite", "knowledge/memex.db", "knowledge/realms/private/memex.db"] {
            std::fs::write(dir.path().join(name), "abc").unwrap();
        }
        let dbs = database_sizes(dir.path(), &knowledge);
        assert_eq!(dbs.len(), 5);
        assert!(dbs.iter().any(|d| d.name == "knowledge/realms/private/memex.db" && d.bytes == 3));
    }

    #[test]
    fn data_directory_disk_prefers_the_specific_filesystem_path() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("volume/data");
        std::fs::create_dir_all(&nested).unwrap();
        let root = dir.path().canonicalize().unwrap();
        let volume = root.join("volume");
        let disks = vec![
            MachineDisk { mount: root.display().to_string(), ..Default::default() },
            MachineDisk { mount: volume.display().to_string(), ..Default::default() },
        ];
        assert_eq!(disk_for_path(&nested, &disks).unwrap().mount, volume.display().to_string());
        assert!(disk_for_path(&nested, &[]).is_none());
    }

    #[test]
    fn catalog_and_agent_guards_distinguish_explicit_disk_investigation() {
        use crate::agent_ops::{Class, class};
        use crate::catalog::{self, Scope};
        for name in ["machines.list", "machines.samples"] {
            assert_eq!(catalog::scope(name), Some(Scope::Shared));
            assert_eq!(class(catalog::find(name).unwrap()), Class::Read);
        }
        assert_eq!(catalog::scope("machines.disk_scan"), Some(Scope::Admin));
        assert_eq!(class(catalog::find("machines.disk_scan").unwrap()), Class::Never);
        assert!(c6_api::DEFAULT_NOTIFY_EVENTS.contains(&"machine"));
    }

    #[tokio::test]
    async fn configured_retention_is_applied_and_validated() {
        let temp = tempfile::tempdir().unwrap();
        let config =
            MachineConfig { raw_retention_secs: 60, five_minute_retention_secs: 600, hourly_retention_secs: 3600, ..Default::default() };
        let store = Machines::open(&temp.path().join("configured.sqlite"), config).await.unwrap();
        let now = 10_000_000;
        let batch: Vec<(String, MachineSample)> =
            [15_000, 120_000, 900_000, 4_000_000].into_iter().map(|age| ("head".into(), sample(now - age, 1.0, 500))).collect();
        store.write_batch(&batch).await.unwrap();
        store.compact(now).await.unwrap();
        let points = store.samples("head", Default::default(), now).await.unwrap();
        assert_eq!(points.len(), 3);
        let bad = MachineConfig { raw_retention_secs: 700, five_minute_retention_secs: 600, ..Default::default() };
        assert!(Machines::open(&temp.path().join("invalid.sqlite"), bad).await.is_err());
    }

    #[tokio::test]
    async fn maintenance_backlog_is_processed_in_bounded_invocations() {
        let temp = tempfile::tempdir().unwrap();
        let config = MachineConfig { maintenance_rows: 2, ..Default::default() };
        let store = Machines::open(&temp.path().join("bounded.sqlite"), config).await.unwrap();
        let day = 86_400_000;
        let now = 100 * day;
        let batch: Vec<(String, MachineSample)> = (0..6)
            .map(|n| ("head".into(), sample(now - 91 * day + n * 15_000, 1.0, 500)))
            .chain((0..6).map(|n| ("head".into(), sample(now - 2 * day + n * 15_000, 1.0, 500))))
            .collect();
        store.write_batch(&batch).await.unwrap();
        assert_eq!(store.compact(now).await.unwrap(), 2);
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM machine_samples").fetch_one(&store.pool).await.unwrap();
        assert!(count >= 10, "maintenance must not consume the whole backlog at once");
        for _ in 0..20 {
            assert!(store.compact(now).await.unwrap() <= 2);
        }
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM machine_samples").fetch_one(&store.pool).await.unwrap();
        assert_eq!(count, 1);
        assert_eq!(store.compact(now).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn maintenance_progresses_all_categories_with_a_persistent_raw_backlog() {
        let day = 86_400_000;
        let now = 100 * day;
        for budget in [1, 2, 3, 4, 7] {
            let temp = tempfile::tempdir().unwrap();
            let config = MachineConfig { maintenance_rows: budget, ..Default::default() };
            let store = Machines::open(&temp.path().join("fair.sqlite"), config).await.unwrap();
            let backlog = 6 * budget + 1;
            let mut tx = store.pool.begin().await.unwrap();
            for (machine, tier, at_ms) in [("expired", 2, now - 91 * day), ("older", 1, now - 8 * day)] {
                for n in 0..backlog {
                    let point = sample(at_ms, 1.0, 500);
                    sqlx::query("INSERT INTO machine_samples VALUES (?,?,?,?)")
                        .bind(format!("{machine}-{n}"))
                        .bind(tier)
                        .bind(point.at_ms)
                        .bind(serde_json::to_string(&point).unwrap())
                        .execute(&mut *tx)
                        .await
                        .unwrap();
                }
            }
            tx.commit().await.unwrap();
            let mut previous = (backlog as i64, backlog as i64, 0_i64);
            for turn in 0..6 {
                // Replenish faster than the entire invocation can drain raw.
                let batch = (0..=budget).map(|n| (format!("raw-{turn}-{n}"), sample(now - 2 * day, 1.0, 500))).collect::<Vec<_>>();
                store.write_batch(&batch).await.unwrap();
                let processed = store.compact(now).await.unwrap();
                assert!(processed > 0 && processed <= budget);
                let counts: (i64, i64, i64) = sqlx::query_as(
                    "SELECT
                     (SELECT count(*) FROM machine_samples WHERE machine LIKE 'expired-%'),
                     (SELECT count(*) FROM machine_samples WHERE machine LIKE 'older-%' AND tier=1),
                     (SELECT count(*) FROM machine_samples WHERE machine LIKE 'raw-%' AND tier=1)",
                )
                .fetch_one(&store.pool)
                .await
                .unwrap();
                let raw: i64 =
                    sqlx::query_scalar("SELECT count(*) FROM machine_samples WHERE tier=0").fetch_one(&store.pool).await.unwrap();
                assert!(raw > 0, "the raw backlog must remain nonempty");
                if budget >= 3 || turn % 3 == 2 {
                    assert!(counts.0 < previous.0, "expiration starved with budget {budget}");
                    assert!(counts.1 < previous.1, "older rollup starved with budget {budget}");
                    assert!(counts.2 > previous.2, "raw rollup starved with budget {budget}");
                    previous = counts;
                }
            }
        }
    }

    #[tokio::test]
    async fn realm_attribution_queries_only_payload_ids_in_bounded_chunks() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        // Empty payloads do not even query the sessions table.
        assert!(visible_session_roots(&pool, Some("own"), HashSet::new()).await.unwrap().is_empty());
        sqlx::query("CREATE TABLE sessions (id TEXT PRIMARY KEY, realm TEXT NOT NULL, parent_id TEXT)").execute(&pool).await.unwrap();
        sqlx::query(
            "WITH RECURSIVE n(x) AS (SELECT 0 UNION ALL SELECT x+1 FROM n WHERE x<3199)
             INSERT INTO sessions SELECT 'id-' || x, CASE WHEN x%2=0 THEN 'own' ELSE 'foreign' END, NULL FROM n",
        )
        .execute(&pool)
        .await
        .unwrap();
        let mut ids = (0..(SESSION_QUERY_CHUNK * 2 + 100)).map(|n| format!("id-{n}")).collect::<Vec<_>>();
        ids.extend(["id-0".into(), "missing".into(), "id-' OR 1=1 --".into()]);
        let allowed = visible_session_roots(&pool, Some("own"), ids.into_iter().collect()).await.unwrap();
        let expected = (0..(SESSION_QUERY_CHUNK * 2 + 100)).step_by(2).map(|n| format!("id-{n}")).collect::<HashSet<_>>();
        assert_eq!(allowed.into_keys().collect::<HashSet<_>>(), expected, "exclude foreign, missing and unrelated realm sessions");
    }

    #[tokio::test]
    async fn machine_session_usage_groups_children_for_root_and_realm_callers() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE sessions (id TEXT PRIMARY KEY, realm TEXT NOT NULL, parent_id TEXT)").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO sessions VALUES ('root', 'own', NULL), ('side', 'own', 'root'), ('task', 'own', 'side'), \
            ('remote-root', 'own', NULL), ('remote-task', 'own', 'remote-root'), ('foreign', 'foreign', NULL), ('broken', 'foreign', 'root')")
            .execute(&pool).await.unwrap();
        let raw = MachineSample {
            cpu_percent: 37.0,
            memory_used: 1000,
            sessions: [("root", 1), ("side", 2), ("task", 3), ("remote-task", 4), ("foreign", 5), ("broken", 6)]
                .into_iter()
                .map(|(id, n)| MachineSessionUsage { session_id: id.into(), cpu_percent: n as f64, rss: n * 100 })
                .collect(),
            ..Default::default()
        };
        for (realm, expected) in [
            (None, vec![("foreign", 5.0, 500), ("remote-root", 4.0, 400), ("root", 6.0, 600)]),
            (Some("own"), vec![("remote-root", 4.0, 400), ("root", 6.0, 600)]),
        ] {
            let mut sample = raw.clone();
            project_session_usage(&pool, realm, std::iter::once(&mut sample)).await.unwrap();
            let got: Vec<_> = sample.sessions.iter().map(|s| (s.session_id.as_str(), s.cpu_percent, s.rss)).collect();
            assert_eq!(got, expected);
            assert_eq!((sample.cpu_percent, sample.memory_used), (raw.cpu_percent, raw.memory_used));
        }
    }

    #[tokio::test]
    async fn receipt_time_handles_worker_and_head_clock_corrections_and_caps_payloads() {
        let (_temp, store) = store().await;
        for (source, receipt) in [(10_000, 20_000), (5_000, 25_000), (250_000, 30_000)] {
            store.record_at("worker".into(), sample(source, receipt as f64, 500), receipt);
        }
        let mut rx = store.rx.lock().unwrap().take().unwrap();
        for expected in [20_000, 25_000, 30_000] {
            let (id, point) = rx.try_recv().unwrap();
            assert_eq!(point.at_ms, expected);
            store.observe(&id, &point);
        }
        store.observe("worker", &sample(15_000, 99.0, 500));
        assert_eq!(
            store.latest.lock().unwrap()["worker"].sample.as_ref().unwrap().cpu_percent,
            99.0,
            "backward receipt-clock correction must not freeze latest"
        );
        store.record_at("worker".into(), sample(0, 1.0, 500), 300_001);
        let mut too_many = sample(0, 1.0, 500);
        too_many.sessions = vec![MachineSessionUsage::default(); 513];
        store.record_at("worker".into(), too_many, 0);
        let mut too_large = sample(0, 1.0, 500);
        too_large.disks = vec![MachineDisk { mount: "m".repeat(1024), filesystem: "fs".into(), ..Default::default() }; 128];
        store.record_at("worker".into(), too_large, 0);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn history_refuses_an_excessive_input_byte_budget() {
        let (_temp, store) = store().await;
        let data = "x".repeat(MAX_QUERY_BYTES + 1);
        sqlx::query("INSERT INTO machine_samples VALUES ('head',0,0,?)").bind(data).execute(&store.pool).await.unwrap();
        let error =
            store.samples("head", MachineSamplesQuery { from_ms: Some(0), to_ms: Some(1000), limit: Some(1) }, 1000).await.unwrap_err();
        assert!(error.to_string().contains("input budget"));
    }

    #[test]
    fn investigation_preserves_prioritized_roots_and_divides_budgets() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let data = home.join(".local/share/c6h");
        let scratch = temp.path().join("scratch");
        for path in [&data, &scratch, &home.join(".cargo"), &home.join("targets"), &home.join("work")] {
            std::fs::create_dir_all(path).unwrap();
        }
        let (roots, partial) = investigation_roots(&data, Some(&home), &scratch);
        assert_eq!(roots[0], data.canonicalize().unwrap());
        assert!(partial, "the broad home ancestor containing state was intentionally skipped");
        for (i, root) in roots.iter().enumerate() {
            assert!(!roots.iter().skip(i + 1).any(|other| root.starts_with(other) || other.starts_with(root)));
        }
        let mut calls = Vec::new();
        let spent = std::cell::Cell::new(Duration::ZERO);
        let result = scan_each(
            &roots,
            partial,
            123,
            || spent.get(),
            |root, limits| {
                calls.push((root.to_owned(), limits.max_entries, limits.max_duration));
                spent.set(spent.get() + limits.max_duration);
                MachineDiskScan { entries: limits.max_entries, ..Default::default() }
            },
        );
        assert_eq!(calls.len(), roots.len());
        assert_eq!(result.entries, 100_000);
        assert!(calls.iter().all(|(_, entries, time)| *entries < 100_000 && *time < Duration::from_secs(5)));
        assert_eq!(result.at_ms, 123);
    }
}
