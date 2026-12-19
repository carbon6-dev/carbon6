//! Deterministic forecasts and ownership-separated reclamation plans.
//! Planning never authorizes deletion of an agent's or an external directory.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use c6_api::machines::{DiskWarningThresholds, MachineBuildFolder, MachineDisk, MachineSample};
use serde::{Deserialize, Serialize};

const GIB: u64 = 1024 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Config {
    pub memory_reserve: u64,
    pub warning_percent: f64,
    pub warning_bytes: u64,
    pub critical_percent: f64,
    pub forecast_secs: u64,
    /// Delay before unanswered or ineffective reclamation becomes a user card.
    pub reclaim_followup_secs: u64,
    pub recovery_samples: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            memory_reserve: 2 * GIB,
            warning_percent: DiskWarningThresholds::DEFAULT_PERCENT,
            warning_bytes: DiskWarningThresholds::DEFAULT_BYTES,
            critical_percent: 5.0,
            forecast_secs: 120,
            reclaim_followup_secs: 300,
            recovery_samples: 2,
        }
    }
}

impl Config {
    fn load(state_dir: &Path) -> anyhow::Result<Self> {
        let config: Self = match std::fs::read(state_dir.join("resource-guardian.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let legacy = match std::fs::read(state_dir.join("build-slots.json")) {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
                    Err(error) => return Err(error.into()),
                };
                // Preserve guardian thresholds only. The role guard may still
                // read the old patterns, so do not rewrite the legacy file.
                let mut fields: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(&legacy)?;
                for key in ["patterns", "cores_per_slot", "memory_per_slot", "disk_per_slot", "disk_reserve"] {
                    fields.remove(key);
                }
                serde_json::from_value(serde_json::Value::Object(fields))?
            }
            Err(error) => return Err(error.into()),
        };
        anyhow::ensure!(
            (0.0..=100.0).contains(&config.warning_percent) && (0.0..=config.warning_percent).contains(&config.critical_percent),
            "invalid resource thresholds"
        );
        anyhow::ensure!(config.forecast_secs <= 3600, "forecast horizon must not exceed one hour");
        Ok(config)
    }
}

pub(crate) fn disk_for<'a>(sample: &'a MachineSample, path: &Path) -> Option<&'a MachineDisk> {
    sample.disks.iter().filter(|disk| disk.total > 0 && path.starts_with(&disk.mount)).max_by_key(|disk| disk.mount.len())
}

/// Ignore unrelated mounts: the guardian advises on worker and live session storage.
pub(crate) fn scoped_sample(sample: &MachineSample, paths: &[PathBuf]) -> MachineSample {
    let mounts: BTreeSet<_> = paths.iter().filter_map(|path| disk_for(sample, path).map(|disk| disk.mount.as_str())).collect();
    let mut scoped = sample.clone();
    scoped.disks.retain(|disk| mounts.contains(disk.mount.as_str()));
    scoped
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Guardian {
    #[serde(skip)]
    config: Config,
    #[serde(skip)]
    previous: Option<MachineSample>,
    noticed: BTreeSet<String>,
    followups: BTreeMap<String, (i64, Option<u64>)>,
    cards: BTreeSet<String>,
    critical_notified: bool,
    critical_reviewed: bool,
    episode_active: bool,
    episode_disks: BTreeSet<String>,
    notice_ids: BTreeMap<String, String>,
    since_ms: Option<i64>,
    recovery_streak: u32,
    last_recovery_sample_ms: Option<i64>,
    card_id: Option<i64>,
    recovery_pending: bool,
    mount_name: String,
}

/// The journal is local to one worker; mount names are stable episode keys.
/// Missing mounts remain here until real observations prove recovery.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Guardians {
    mounts: BTreeMap<String, Guardian>,
    advised: BTreeSet<String>,
    #[serde(skip)]
    healthy_samples: u32,
    #[serde(skip)]
    last_sample: Option<i64>,
    #[serde(skip)]
    config: Config,
}

impl Guardians {
    /// One worker-wide episode, independent of how many mounts are monitored.
    pub(crate) fn advisories(&mut self, sample: &MachineSample) -> BTreeMap<String, String> {
        let memory = sample.memory_total > 0 && sample.memory_available < self.config.memory_reserve;
        let load = crate::resource_pressure::Measurement::observed(sample).high_load();
        let fresh = self.last_sample.is_none_or(|last| sample.at_ms > last);
        if fresh {
            self.last_sample = Some(sample.at_ms);
        }
        let reserve = self.config.memory_reserve;
        if memory
            || load
            || sample.memory_total == 0
            || sample.cpu_count == 0
            || sample.memory_available < reserve.saturating_add(reserve / 10)
        {
            self.healthy_samples = 0;
        } else if fresh {
            self.healthy_samples = self.healthy_samples.saturating_add(1);
            if self.healthy_samples >= self.config.recovery_samples.max(2) {
                self.advised.clear();
            }
        }
        if !memory && !load {
            return BTreeMap::new();
        }
        let mut notices = BTreeMap::<String, String>::new();
        let mut processes: Vec<_> = sample.owned_processes.iter().collect();
        let mut included = BTreeSet::new();
        for (by_memory, pressured) in [(true, memory), (false, load)] {
            if !pressured {
                continue;
            }
            processes.sort_by(|a, b| {
                let order = if by_memory { b.rss.cmp(&a.rss) } else { b.cpu_percent.total_cmp(&a.cpu_percent) };
                order.then(a.pid.cmp(&b.pid))
            });
            for p in processes.iter().take(3) {
                let busy = if by_memory { p.rss > 0 } else { p.cpu_percent.is_finite() && p.cpu_percent > 0.0 };
                if !busy || self.advised.contains(&p.session_id) || !included.insert(p.pid) {
                    continue;
                }
                notices.entry(p.session_id.clone()).or_default().push_str(&format!(
                    "Session {}: {:?} (PID {}), RSS {} bytes, CPU {:.1}%\n",
                    p.session_id, p.name, p.pid, p.rss, p.cpu_percent
                ));
            }
        }
        self.advised.extend(notices.keys().cloned());
        notices
    }

    pub(crate) fn open(state_dir: &Path, saved: Option<&[u8]>) -> anyhow::Result<Self> {
        let mut state: Self = saved.map(serde_json::from_slice).transpose()?.unwrap_or_default();
        state.config = Guardian::open(state_dir).config;
        for guardian in state.mounts.values_mut() {
            guardian.config = state.config.clone();
            // Recovery must be consecutive in this process, not across an
            // unobserved interval. Suppression and episode identity survive.
            guardian.recovery_streak = 0;
        }
        Ok(state)
    }

    pub(crate) fn configure_disk_warning(&mut self, thresholds: DiskWarningThresholds) {
        self.config.warning_percent = thresholds.percent;
        self.config.warning_bytes = thresholds.bytes;
        for guardian in self.mounts.values_mut() {
            guardian.configure_disk_warning(thresholds);
        }
    }

    pub(crate) fn mount(&mut self, mount: &str) -> &mut Guardian {
        let guardian = self.mounts.entry(mount.into()).or_insert_with(|| Guardian { config: self.config.clone(), ..Default::default() });
        guardian.mount_name = mount.into();
        guardian
    }

    pub(crate) fn sample(&mut self, scoped: &MachineSample, observed: &MachineSample) -> Vec<(String, Forecast)> {
        let mut mounts: BTreeSet<_> = self.mounts.keys().cloned().collect();
        mounts.extend(scoped.disks.iter().filter(|disk| disk.total > 0).map(|disk| disk.mount.clone()));
        mounts
            .into_iter()
            .map(|mount| {
                let mut sample = scoped.clone();
                sample.disks.retain(|disk| disk.mount == mount);
                let forecast = self.mount(&mount).sample_with_recovery(&sample, observed);
                (mount, forecast)
            })
            .collect()
    }
}

#[derive(Default, Debug)]
pub(crate) struct Forecast {
    pub measured_warning: bool,
    pub warning: bool,
    pub critical: bool,
    pub disk_critical: bool,
    pub recovered: bool,
}

fn projected(available: u64, prior: u64, elapsed_ms: i64, horizon_secs: u64) -> u64 {
    if elapsed_ms <= 0 {
        return available;
    }
    let growth = prior.saturating_sub(available) as u128 * u128::from(horizon_secs) * 1000 / elapsed_ms as u128;
    available.saturating_sub(growth.min(u128::from(u64::MAX)) as u64)
}

impl Guardian {
    pub(crate) fn open(state_dir: &Path) -> Self {
        let config = Config::load(state_dir).unwrap_or_else(|error| {
            tracing::warn!(%error, "resource guardian settings are unreadable; using default warning thresholds");
            Config::default()
        });
        Self { config, ..Self::default() }
    }

    /// The head's machine policy is authoritative for both UI and worker advice.
    pub(crate) fn configure_disk_warning(&mut self, thresholds: DiskWarningThresholds) {
        self.config.warning_percent = thresholds.percent;
        self.config.warning_bytes = thresholds.bytes;
    }

    #[cfg(test)]
    pub(crate) fn sample(&mut self, sample: &MachineSample) -> Forecast {
        self.sample_with_recovery(sample, sample)
    }

    pub(crate) fn sample_with_recovery(&mut self, sample: &MachineSample, observed: &MachineSample) -> Forecast {
        let config = &self.config;
        let mut forecast = Forecast::default();
        let thresholds = DiskWarningThresholds { percent: config.warning_percent, bytes: config.warning_bytes };
        let mut recovered = observed.disks.iter().any(|disk| disk.total > 0);
        for disk in sample.disks.iter().filter(|d| d.total > 0) {
            let predicted = self
                .previous
                .as_ref()
                .and_then(|old| {
                    old.disks
                        .iter()
                        .find(|d| d.mount == disk.mount)
                        .map(|d| projected(disk.available, d.available, sample.at_ms.saturating_sub(old.at_ms), config.forecast_secs))
                })
                .unwrap_or(disk.available);
            let warning = thresholds.warning(disk.total, predicted);
            forecast.measured_warning |= thresholds.warning(disk.total, disk.available);
            let critical = disk.available == 0 || (disk.available as f64) < disk.total as f64 * config.critical_percent / 100.0;
            forecast.warning |= warning;
            if warning || critical {
                self.episode_disks.insert(disk.mount.clone());
            }
            recovered &= thresholds.recovered(disk.total, disk.available);
            // Distinguish measured critical pressure from a projected warning.
            forecast.disk_critical |= critical;
        }
        recovered &= self
            .episode_disks
            .iter()
            .all(|mount| observed.disks.iter().any(|disk| &disk.mount == mount && thresholds.recovered(disk.total, disk.available)));
        forecast.critical |= forecast.disk_critical;
        self.previous = Some(sample.clone());
        let fresh_sample = self.last_recovery_sample_ms.is_none_or(|last| observed.at_ms > last);
        if fresh_sample {
            self.last_recovery_sample_ms = Some(observed.at_ms);
        }
        if forecast.warning || forecast.critical {
            self.episode_active = true;
            self.recovery_pending = false;
            self.since_ms.get_or_insert(sample.at_ms);
            self.recovery_streak = 0;
        } else if self.episode_active {
            if recovered && fresh_sample {
                self.recovery_streak = self.recovery_streak.saturating_add(1);
            } else if !recovered {
                self.recovery_streak = 0;
            }
        }
        if self.episode_active && self.recovery_streak >= config.recovery_samples.max(2) {
            tracing::info!("resource guardian pressure episode recovered above warning thresholds and hysteresis");
            self.episode_active = false;
            self.noticed.clear();
            self.followups.clear();
            self.cards.clear();
            self.critical_notified = false;
            self.critical_reviewed = false;
            self.episode_disks.clear();
            self.notice_ids.clear();
            self.since_ms = None;
            self.card_id = None;
            self.recovery_streak = 0;
            self.recovery_pending = true;
        }
        // A flat slope or one sample just above the boundary is not recovery.
        forecast.warning |= self.episode_active;
        // A restarted worker cannot know whether a retained head report was
        // disk-related. Healthy memory alone must not clear that report.
        forecast.recovered = self.recovery_pending
            && !self.episode_active
            && recovered
            && !forecast.warning
            && !forecast.critical
            && observed.disks.iter().any(|disk| disk.total > 0);
        forecast
    }

    pub(crate) fn notice_id(&mut self, session: &str, now_ms: i64) -> String {
        let mount = c6_core::sha256_hex(self.mount_name.as_bytes());
        self.notice_ids.entry(session.into()).or_insert_with(|| format!("machine-reclaim:{now_ms}:{mount}:{session}")).clone()
    }

    pub(crate) fn episode(&self, mount: &str, available: Option<u64>) -> serde_json::Value {
        serde_json::json!({
            "id": format!("storage:{}:{}", self.since_ms.unwrap_or_default(), c6_core::sha256_hex(mount.as_bytes())),
            "since_ms": self.since_ms, "mount": mount, "available": available,
            "asked": self.noticed, "card_id": self.card_id,
        })
    }

    pub(crate) fn review_card(&mut self, id: Option<i64>, critical: bool) {
        self.card_id = id;
        self.critical_reviewed |= critical;
    }

    pub(crate) fn needs_critical_review(&self) -> bool {
        !self.critical_reviewed
    }

    pub(crate) fn recovery_reported(&mut self) {
        self.recovery_pending = false;
    }

    pub(crate) fn needs_notice(&self, session: &str) -> bool {
        !self.noticed.contains(session)
    }

    pub(crate) fn noticed(&mut self, session: &str) {
        self.noticed.insert(session.into());
    }

    pub(crate) fn begin_followup(&mut self, session: &str, now_ms: i64, available: Option<u64>) {
        self.noticed(session);
        self.followups.insert(session.into(), (now_ms, available));
    }

    /// Injected observation time, not sleeps or a model's reply, determines escalation.
    pub(crate) fn followup_due(&self, session: &str, now_ms: i64, available: Option<u64>) -> bool {
        self.followups.get(session).is_some_and(|&(sent, before)| {
            now_ms.saturating_sub(sent) >= self.config.reclaim_followup_secs.saturating_mul(1000).min(i64::MAX as u64) as i64
                && available.zip(before).is_some_and(|(available, before)| available <= before)
                && !self.cards.contains(session)
        })
    }

    pub(crate) fn needs_card(&self, key: &str) -> bool {
        !self.cards.contains(key)
    }
    pub(crate) fn card_sent(&mut self, key: &str) {
        self.cards.insert(key.into());
    }
    pub(crate) fn needs_critical_notice(&self) -> bool {
        !self.critical_notified
    }
    pub(crate) fn critical_notified(&mut self) {
        self.critical_notified = true;
    }
}

#[derive(Default, Debug)]
pub(crate) struct ReclaimPlan {
    pub sessions: BTreeMap<String, Vec<MachineBuildFolder>>,
    pub orphans: Vec<MachineBuildFolder>,
    pub foreign: Vec<MachineBuildFolder>,
}

pub(crate) fn plan(folders: &[MachineBuildFolder]) -> ReclaimPlan {
    let mut result = ReclaimPlan::default();
    for folder in folders {
        // Keep live output visible in Machines, but never in either action list.
        if folder.active {
            continue;
        }
        if !folder.session_ids.is_empty() && folder.archived_at_ms.is_none() {
            for session in &folder.session_ids {
                result.sessions.entry(session.clone()).or_default().push(folder.clone());
            }
        } else if folder.carbon6_owned && !folder.partial {
            result.orphans.push(folder.clone());
        } else {
            result.foreign.push(folder.clone());
        }
    }
    for folders in result.sessions.values_mut() {
        folders.sort_by_key(|f| (f.last_used_ms.unwrap_or(i64::MIN), std::cmp::Reverse(f.bytes)));
    }
    result
}

pub(crate) fn listing(folders: &[MachineBuildFolder]) -> String {
    folders
        .iter()
        .take(64)
        .map(|f| {
            // JSON quoting keeps paths from becoming instructions/Markdown syntax.
            format!(
                "- {}: {}{} bytes{}; last used {} ms; modified {} ms; owners {}; {}; partial {}",
                serde_json::to_string(&f.path).unwrap_or_default(),
                if f.partial { "at least " } else { "" },
                f.bytes,
                if f.partial { " (scan incomplete)" } else { "" },
                f.last_used_ms.map_or_else(|| "unknown".into(), |ms| ms.to_string()),
                f.modified_ms.map_or_else(|| "unknown".into(), |ms| ms.to_string()),
                serde_json::to_string(&f.session_ids).unwrap_or_default(),
                if f.active { "in use" } else { "inactive" },
                f.partial
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_load_alone_never_starts_a_reclaim_episode() {
        let mut guardian = Guardian::default();
        for at_ms in [1, 15_001, 30_001] {
            let sample = MachineSample {
                at_ms,
                load: [1000.0; 3],
                cpu_percent: 100.0,
                cpu_count: 8,
                memory_total: 100 * GIB,
                memory_available: 83 * GIB,
                disks: vec![MachineDisk { mount: "/".into(), total: 7300 * GIB, available: 1900 * GIB, ..Default::default() }],
                ..Default::default()
            };
            let forecast = guardian.sample(&sample);
            assert!(!forecast.warning && !forecast.critical && !forecast.disk_critical);
            assert!(!guardian.episode_active && guardian.notice_ids.is_empty());
        }
    }

    #[test]
    fn declining_but_available_memory_does_not_start_reclaim() {
        let mut guardian = Guardian::default();
        for (at_ms, available) in [(1, 90 * GIB), (1001, 40 * GIB), (2001, 20 * GIB)] {
            let result =
                guardian.sample(&MachineSample { at_ms, memory_total: 100 * GIB, memory_available: available, ..Default::default() });
            assert!(!result.warning && !result.critical);
            assert!(!guardian.episode_active);
        }
    }

    #[test]
    fn partial_inventory_sizes_are_explicit_lower_bounds() {
        let text = listing(&[MachineBuildFolder { path: "/synthetic/target".into(), bytes: 123, partial: true, ..Default::default() }]);
        assert!(text.contains("at least 123 bytes (scan incomplete)"));
    }

    #[test]
    fn followup_uses_injected_time_and_actual_space_not_session_replies() {
        let mut guardian = Guardian::default();
        guardian.config.reclaim_followup_secs = 10;
        guardian.begin_followup("owner", 1_000, Some(100));
        assert!(!guardian.needs_notice("owner"));
        assert!(!guardian.followup_due("owner", 10_999, Some(100)));
        assert!(guardian.followup_due("owner", 11_000, Some(100)));
        assert!(!guardian.followup_due("owner", 11_000, Some(101)));
        assert!(!guardian.followup_due("owner", 11_000, None), "missing headroom is not evidence that reclamation failed");
        guardian.card_sent("owner");
        assert!(!guardian.followup_due("owner", 12_000, Some(100)));
    }

    #[test]
    fn zero_space_is_critical_even_with_zero_percent_threshold() {
        let mut guardian = Guardian::default();
        guardian.config.critical_percent = 0.0;
        let mut sample = MachineSample {
            at_ms: 1,
            disks: vec![MachineDisk { mount: "/".into(), total: 100, available: 0, ..Default::default() }],
            ..Default::default()
        };
        assert!(guardian.sample(&sample).critical);
        assert!(guardian.needs_critical_notice());
        guardian.critical_notified();
        assert!(!guardian.needs_critical_notice());
        guardian.sample(&sample);
        assert!(!guardian.needs_critical_notice());
        sample.at_ms = 2;
        sample.disks[0].total = 100 * GIB;
        sample.disks[0].available = 100 * GIB;
        guardian.sample(&sample);
        assert!(!guardian.needs_critical_notice(), "one healthy sample does not end the episode");
        guardian.sample(&sample);
        assert!(!guardian.needs_critical_notice(), "a duplicate sample is not a second fresh observation");
        sample.at_ms = 3;
        guardian.sample(&sample);
        assert!(guardian.needs_critical_notice());
    }

    #[test]
    fn legacy_config_preserves_only_guardian_thresholds_without_rewriting_patterns() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("build-slots.json");
        let contents =
            r#"{"patterns":[{"command":"cargo build"}],"cores_per_slot":0,"disk_reserve":123,"warning_percent":20,"memory_reserve":42}"#;
        std::fs::write(&legacy, contents).unwrap();
        let guardian = Guardian::open(dir.path());
        assert_eq!(guardian.config.warning_percent, 20.0);
        assert_eq!(guardian.config.memory_reserve, 42);
        assert_eq!(guardian.config.forecast_secs, 120);
        assert_eq!(std::fs::read_to_string(&legacy).unwrap(), contents);

        let settings = dir.path().join("resource-guardian.json");
        std::fs::write(&settings, r#"{"warning_percent":25}"#).unwrap();
        assert_eq!(Guardian::open(dir.path()).config.warning_percent, 25.0);
        std::fs::write(&settings, r#"{"warning_percent":25,"patterns":[]}"#).unwrap();
        assert!(Config::load(dir.path()).is_err());
        assert_eq!(Guardian::open(dir.path()).config.warning_percent, Config::default().warning_percent);
    }

    #[test]
    fn disk_observation_uses_the_most_specific_mount_for_worker_and_session_paths() {
        let sample = MachineSample {
            disks: ["/", "/external", "/external/workspace", "/unrelated"]
                .into_iter()
                .map(|mount| MachineDisk { mount: mount.into(), total: 1000, ..Default::default() })
                .collect(),
            ..Default::default()
        };
        let scoped = scoped_sample(&sample, &["/worker/state".into(), "/external/workspace/session".into()]);
        assert_eq!(scoped.disks.iter().map(|disk| disk.mount.as_str()).collect::<Vec<_>>(), ["/", "/external/workspace"]);
        assert_eq!(sample.disks.len(), 4);
    }

    #[test]
    fn reclaim_plan_never_leaks_another_sessions_folders_or_deletes_foreign_output() {
        let owned = |path: &str, session: &str| MachineBuildFolder {
            path: path.into(),
            session_ids: vec![session.into()],
            bytes: 10,
            ..Default::default()
        };
        let orphan = MachineBuildFolder { path: "/managed/old".into(), carbon6_owned: true, ..Default::default() };
        let foreign = MachineBuildFolder { path: "/external/output".into(), ..Default::default() };
        let plan = plan(&[owned("/one/output", "one"), owned("/two/output", "two"), orphan, foreign]);
        assert_eq!(plan.sessions["one"].len(), 1);
        assert_eq!(plan.sessions["one"][0].path, "/one/output");
        assert_eq!(plan.sessions["two"][0].path, "/two/output");
        assert_eq!(plan.orphans[0].path, "/managed/old");
        assert_eq!(plan.foreign[0].path, "/external/output");
    }

    #[test]
    fn archived_owners_are_not_woken_for_reclamation() {
        let archived = MachineBuildFolder {
            path: "/managed/old-output".into(),
            session_ids: vec!["archived-owner".into()],
            archived_at_ms: Some(1000),
            carbon6_owned: true,
            ..Default::default()
        };
        let plan = plan(&[archived]);
        assert!(plan.sessions.is_empty());
        assert_eq!(plan.orphans.len(), 1);
    }

    #[test]
    fn eligible_orphans_use_the_existing_cleanup_policy_and_foreign_folders_become_cards() {
        let orphan = MachineBuildFolder {
            path: "/managed/old-output".into(),
            bytes: 10,
            carbon6_owned: true,
            archived_at_ms: Some(1000),
            last_used_ms: Some(1000),
            ..Default::default()
        };
        let foreign = MachineBuildFolder { path: "/external/output".into(), bytes: 20, ..Default::default() };
        let reclaim = plan(&[orphan, foreign]);
        let eligible = crate::machines::build_folders::plan(
            &reclaim.orphans,
            &crate::machines::build_folders::CleanupRequest::Archived,
            5000,
            std::time::Duration::from_secs(1),
        );
        let mut deleted = Vec::new();
        let cleaned = crate::machines::build_folders::cleanup_with(
            &eligible,
            true,
            |_| false,
            |path| {
                deleted.push(path.to_owned());
                Ok(())
            },
        );
        assert_eq!(cleaned.bytes, 10);
        assert_eq!(deleted, [std::path::PathBuf::from("/managed/old-output")]);
        assert_eq!(reclaim.foreign.len(), 1);
        assert_eq!(reclaim.foreign[0].path, "/external/output");
    }

    #[test]
    fn reclaim_notices_are_once_per_session_per_pressure_episode() {
        let config = Config { warning_bytes: 0, memory_reserve: 0, ..Default::default() };
        let mut guardian = Guardian { config, ..Default::default() };
        let sample = |at_ms, available| MachineSample {
            at_ms,
            disks: vec![MachineDisk { mount: "/fixture".into(), total: 1000, available, ..Default::default() }],
            ..Default::default()
        };
        assert!(guardian.sample(&sample(1, 100)).warning);
        let notice_id = guardian.notice_id("one", 1);
        assert_eq!(guardian.notice_id("one", 2), notice_id, "a retry reuses the durable notice identity");
        assert!(guardian.needs_notice("one"));
        guardian.noticed("one");
        assert!(!guardian.needs_notice("one"));
        assert!(guardian.needs_notice("two"));
        // Missing telemetry cannot prove recovery or re-arm notices.
        guardian.sample(&MachineSample::default());
        assert!(!guardian.needs_notice("one"));
        assert!(guardian.sample(&sample(2, 200)).warning);
        guardian.sample(&sample(3, 200));
        assert!(guardian.needs_notice("one"));
        assert_ne!(guardian.notice_id("one", 4), notice_id);
    }

    #[test]
    fn warning_boundary_oscillation_is_one_episode_until_hysteretic_recovery() {
        let mut guardian = Guardian {
            config: Config { warning_bytes: 0, memory_reserve: 0, forecast_secs: 0, ..Default::default() },
            ..Default::default()
        };
        let sample = |at_ms, available| MachineSample {
            at_ms,
            disks: vec![MachineDisk { mount: "/fixture".into(), total: 10_000, available, ..Default::default() }],
            ..Default::default()
        };
        assert!(guardian.sample(&sample(1, 1490)).warning);
        guardian.begin_followup("owner", 1, Some(1490));
        guardian.card_sent("review:/fixture/output");
        guardian.critical_notified();
        // A flat forecast and brief bounces above 15% used to clear every
        // suppression set, producing one notice on each subsequent dip.
        for at_ms in 2..42 {
            assert!(guardian.sample(&sample(at_ms, if at_ms % 2 == 0 { 1510 } else { 1490 })).warning);
            assert!(!guardian.needs_notice("owner"));
            assert!(!guardian.needs_card("review:/fixture/output"));
            assert!(!guardian.needs_critical_notice());
        }
        assert!(guardian.sample(&sample(42, 1700)).warning);
        assert!(!guardian.sample(&sample(43, 1700)).warning);
        assert!(guardian.needs_notice("owner"));
        assert!(guardian.needs_card("review:/fixture/output"));
        assert!(guardian.needs_critical_notice());
        assert!(guardian.sample(&sample(44, 1490)).warning);
    }

    #[tokio::test]
    async fn journal_restart_keeps_mount_episode_owner_suppression_and_card() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("resource-guardian.json"), r#"{"warning_bytes":0,"forecast_secs":0}"#).unwrap();
        let journal = crate::journal::Journal::open(&dir.path().join("journal.db")).await.unwrap();
        let sample = |at_ms, available| MachineSample {
            at_ms,
            disks: vec![MachineDisk { mount: "/fixture".into(), total: 10_000, available, ..Default::default() }],
            ..Default::default()
        };
        let mut state = Guardians::open(dir.path(), None).unwrap();
        let low = sample(1, 1400);
        assert!(state.sample(&low, &low)[0].1.warning);
        let guardian = state.mount("/fixture");
        let notice = guardian.notice_id("owner", 1);
        guardian.begin_followup("owner", 1, Some(1400));
        guardian.card_sent("review:/fixture/target");
        guardian.review_card(Some(42), false);
        let episode = guardian.episode("/fixture", Some(1400));
        journal.save_guardian_episodes(&serde_json::to_vec(&state).unwrap()).await.unwrap();
        let saved = journal.guardian_episodes().await.unwrap().unwrap();
        let mut restored = Guardians::open(dir.path(), Some(&saved)).unwrap();
        let low = sample(1000, 1400);
        assert!(restored.sample(&low, &low)[0].1.warning);
        let guardian = restored.mount("/fixture");
        assert_eq!(guardian.episode("/fixture", Some(1400)), episode);
        assert_eq!(guardian.notice_id("owner", 1000), notice);
        assert!(!guardian.needs_notice("owner"));
        assert!(!guardian.needs_card("review:/fixture/target"));
        assert!(guardian.needs_notice("other-owner"));
        // A separate mount has separate ownership and recovery bookkeeping.
        assert!(restored.mount("/other-fixture").needs_notice("owner"));
    }

    #[test]
    fn telemetry_gap_duplicate_samples_and_scope_refresh_cannot_end_episode() {
        let mut guardian = Guardian { config: Config { warning_bytes: 0, forecast_secs: 0, ..Default::default() }, ..Default::default() };
        let sample = |at_ms, available| MachineSample {
            at_ms,
            disks: vec![MachineDisk { mount: "/fixture".into(), total: 10_000, available, ..Default::default() }],
            ..Default::default()
        };
        guardian.sample(&sample(1, 1400));
        guardian.begin_followup("owner", 1, Some(1400));
        let id = guardian.episode("/fixture", None)["id"].clone();
        assert!(guardian.sample(&sample(2, 1800)).warning);
        assert!(guardian.sample(&sample(2, 1800)).warning, "duplicate is not a second observation");
        guardian.sample(&MachineSample { at_ms: 3, ..Default::default() });
        assert_eq!(guardian.episode("/fixture", None)["id"], id);
        let scoped = MachineSample { at_ms: 4, ..Default::default() };
        assert!(guardian.sample_with_recovery(&scoped, &sample(4, 1800)).warning);
        assert!(!guardian.needs_notice("owner"));
        assert!(guardian.sample_with_recovery(&scoped, &sample(5, 1800)).recovered);
        assert!(guardian.needs_notice("owner"));
    }

    #[test]
    fn mounts_recover_independently_without_rearming_other_owners() {
        let mut state = Guardians { config: Config { warning_bytes: 0, forecast_secs: 0, ..Default::default() }, ..Default::default() };
        let sample = |at_ms, first| MachineSample {
            at_ms,
            disks: vec![
                MachineDisk { mount: "/fixture-a".into(), total: 10_000, available: first, ..Default::default() },
                MachineDisk { mount: "/fixture-b".into(), total: 10_000, available: 1400, ..Default::default() },
            ],
            ..Default::default()
        };
        let low = sample(1, 1400);
        state.sample(&low, &low);
        for mount in ["/fixture-a", "/fixture-b"] {
            state.mount(mount).begin_followup("owner", 1, Some(1400));
        }
        assert_ne!(state.mount("/fixture-a").notice_id("owner", 1), state.mount("/fixture-b").notice_id("owner", 1));
        let id = state.mount("/fixture-b").episode("/fixture-b", None)["id"].clone();
        for at_ms in 2..=3 {
            let observed = sample(at_ms, 1800);
            state.sample(&observed, &observed);
        }
        assert!(state.mount("/fixture-a").needs_notice("owner"));
        assert!(!state.mount("/fixture-b").needs_notice("owner"));
        assert_eq!(state.mount("/fixture-b").episode("/fixture-b", None)["id"], id);
    }

    #[test]
    fn unknown_or_missing_pressured_mount_cannot_prove_recovery() {
        let mut guardian = Guardian::default();
        let mut sample = MachineSample {
            at_ms: 1,
            disks: vec![MachineDisk { mount: "/fixture".into(), total: 2000 * GIB, available: 220 * GIB, ..Default::default() }],
            ..Default::default()
        };
        assert!(!Guardian::default().sample(&MachineSample::default()).recovered);
        assert!(
            !Guardian::default()
                .sample(&MachineSample { memory_total: 100 * GIB, memory_available: 90 * GIB, ..Default::default() })
                .recovered,
            "memory-only telemetry cannot clear an unclassified head report after restart"
        );
        assert!(guardian.sample(&sample).warning);
        guardian.noticed("owner");
        sample.disks[0].total = 0;
        assert!(guardian.sample(&sample).warning);
        sample.disks.clear();
        sample.memory_total = 100 * GIB;
        sample.memory_available = 90 * GIB;
        assert!(guardian.sample(&sample).warning, "healthy memory cannot recover an unobserved disk");
        assert!(!guardian.needs_notice("owner"));
        sample.disks.push(MachineDisk { mount: "/fixture".into(), total: 2000 * GIB, available: 400 * GIB, ..Default::default() });
        let mut scoped = sample.clone();
        scoped.disks.clear();
        sample.at_ms = 2;
        scoped.at_ms = 2;
        assert!(!guardian.sample_with_recovery(&scoped, &sample).recovered);
        sample.at_ms = 3;
        scoped.at_ms = 3;
        assert!(
            guardian.sample_with_recovery(&scoped, &sample).recovered,
            "a mount leaving active session scope can still recover through raw telemetry"
        );
        assert!(guardian.needs_notice("owner"));
    }

    #[test]
    fn memory_pressure_needs_consecutive_recovery_samples() {
        let mut guardian = Guardians {
            config: Config { memory_reserve: 100, warning_bytes: 0, forecast_secs: 0, ..Default::default() },
            ..Default::default()
        };
        let memory = |at_ms, available| MachineSample {
            at_ms,
            memory_total: 1000,
            memory_available: available,
            cpu_count: 8,
            disks: vec![MachineDisk { mount: "/".into(), total: 1000, available: 500, ..Default::default() }],
            owned_processes: (1..=4)
                .map(|pid| c6_api::machines::OwnedProcess {
                    session_id: format!("owner{pid}"),
                    pid,
                    name: format!("compiler{pid}"),
                    rss: u64::from(pid) * 10,
                    cpu_percent: 80.0,
                })
                .collect(),
            ..Default::default()
        };
        let low = memory(1, 99);
        assert!(!guardian.sample(&low, &low)[0].1.measured_warning);
        assert!(!guardian.mount("/").episode_active);
        let notices = guardian.advisories(&low);
        assert_eq!(notices.len(), 3);
        assert!(!notices.contains_key("owner1"));
        for part in ["owner4", "compiler4", "RSS", "80.0%"] {
            assert!(notices["owner4"].contains(part));
        }
        assert!(!notices["owner4"].contains("compiler2"));
        assert!(guardian.advisories(&low).is_empty());
        guardian.advisories(&memory(2, 101));
        guardian.advisories(&memory(3, 110));
        assert!(!guardian.advised.is_empty());
        guardian.advisories(&memory(4, 110));
        let load = MachineSample { cpu_percent: 100.0, load: [100.0; 3], ..memory(5, 900) };
        assert_eq!(guardian.advisories(&load).len(), 3);
        assert!(guardian.advisories(&load).is_empty());
    }

    #[test]
    fn disk_requests_exclude_live_output_and_do_not_repeat() {
        let mut guardian = Guardian::default();
        let mut sample = MachineSample {
            disks: vec![MachineDisk { mount: "/".into(), total: 1000 * GIB, available: GIB, ..Default::default() }],
            ..Default::default()
        };
        let mut folders =
            [MachineBuildFolder { path: "/target".into(), active: true, session_ids: vec!["owner".into()], ..Default::default() }];
        assert!(guardian.sample(&sample).measured_warning);
        let live = plan(&folders);
        assert!(live.sessions.is_empty() && live.foreign.is_empty() && live.orphans.is_empty());
        assert!(listing(&folders).contains("in use"));
        folders[0].active = false;
        assert_eq!(plan(&folders).sessions["owner"].len(), 1);
        assert!(guardian.needs_notice("owner"));
        guardian.begin_followup("owner", 0, Some(GIB));
        sample.at_ms = 600_000;
        assert!(guardian.sample(&sample).measured_warning);
        assert!(!guardian.needs_notice("owner"));
        sample.disks[0].available = 500 * GIB;
        assert!(!guardian.sample(&sample).measured_warning);
    }

    #[test]
    fn forecast_warns_before_critical_and_recovers_with_injected_sample_times() {
        let config = Config { warning_bytes: 0, memory_reserve: 0, forecast_secs: 10, ..Default::default() };
        let mut guardian = Guardian { config, ..Default::default() };
        let sample = |at_ms, available| MachineSample {
            at_ms,
            disks: vec![MachineDisk { mount: "/".into(), total: 1000, available, ..Default::default() }],
            ..Default::default()
        };
        assert!(!guardian.sample(&sample(1000, 400)).warning);
        let forecast = guardian.sample(&sample(11000, 250));
        assert!(forecast.warning);
        assert!(!forecast.measured_warning);
        assert!(!forecast.critical);
        assert!(guardian.sample(&sample(21000, 40)).critical);
        assert!(!guardian.sample(&sample(31000, 500)).critical);
    }
}
