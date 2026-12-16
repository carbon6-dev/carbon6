//! Independent of the head connection, so reconnects cannot reset a stall.

use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use c6_proto::JournalHealth;
use serde::{Deserialize, de::DeserializeOwned};
use tokio::time::Instant;

use crate::Worker;

pub const EXIT_CODE: i32 = 76;
const HOUR_MS: i64 = 3_600_000;

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    journal_hold_warn_seconds: u64,
    journal_probe_seconds: u64,
    journal_stall_restart_seconds: u64,
    journal_restart_max_per_hour: usize,
    journal_restart_enabled: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            journal_hold_warn_seconds: 60,
            journal_probe_seconds: 15,
            journal_stall_restart_seconds: 120,
            journal_restart_max_per_hour: 3,
            journal_restart_enabled: true,
        }
    }
}

fn read_json<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| format!("reading {}", path.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

struct History {
    path: PathBuf,
    timestamps: Vec<i64>,
}

impl History {
    fn open(dir: &Path) -> Result<Self> {
        let path = dir.join("journal-restarts.json");
        Ok(Self { timestamps: read_json(&path)?, path })
    }

    fn latest(&self) -> Option<i64> {
        self.timestamps.iter().copied().max()
    }

    /// Reserve a restart durably before exiting. An unreadable or unwritable
    /// history is not permission to restart in a loop.
    fn record(&mut self, now: i64, limit: usize) -> Result<bool> {
        let mut recent: Vec<_> = self.timestamps.iter().copied().filter(|t| *t > now.saturating_sub(HOUR_MS)).collect();
        if recent.len() >= limit {
            return Ok(false);
        }
        // Preserve increasing IDs across wall-clock corrections.
        recent.push(self.latest().map_or(now, |last| now.max(last.saturating_add(1))));
        let dir = self.path.parent().expect("history file is in the state directory");
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut tmp, &recent)?;
        tmp.flush()?;
        tmp.as_file().sync_all()?;
        tmp.persist(&self.path)?;
        std::fs::File::open(dir)?.sync_all()?;
        self.timestamps = recent;
        Ok(true)
    }
}

#[derive(Default)]
struct Observation {
    failed_at: Option<Instant>,
    consecutive_failures: u64,
    report: JournalHealth,
}

impl Observation {
    async fn sample(
        &mut self,
        probe: impl Future<Output = Result<()>>,
        clock: impl FnOnce() -> (Instant, i64),
        holders: impl FnOnce() -> String,
        settings: &Settings,
    ) -> bool {
        match probe.await {
            Ok(()) => {
                self.failed_at = None;
                self.consecutive_failures = 0;
                self.report.degraded_since_ms = None;
                self.report.last_error = None;
                self.report.holders.clear();
                self.report.restart_guard = false;
                false
            }
            Err(error) => {
                let (now, wall_ms) = clock();
                let first = *self.failed_at.get_or_insert(now);
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                self.report.degraded_since_ms.get_or_insert(wall_ms);
                self.report.last_error = Some(format!("{error:#}"));
                self.report.holders = holders();
                settings.journal_restart_enabled
                    && !self.report.restart_guard
                    && now.saturating_duration_since(first) >= Duration::from_secs(settings.journal_stall_restart_seconds)
            }
        }
    }
}

/// Returns only when the watchdog has committed to a service-manager restart.
pub async fn run(worker: &Worker) -> Result<()> {
    let settings: Settings = read_json(&worker.state_dir.join("journal-watchdog.json"))?;
    if settings.journal_probe_seconds == 0 || settings.journal_stall_restart_seconds == 0 || settings.journal_hold_warn_seconds == 0 {
        anyhow::bail!("journal watchdog timing settings must be positive");
    }

    let mut history = History::open(&worker.state_dir);
    let mut observation = Observation::default();
    observation.report.restarted_at_ms = history.as_ref().ok().and_then(History::latest);
    let mut interval = tokio::time::interval(Duration::from_secs(settings.journal_probe_seconds));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        worker.journal.warn_long_holds(Duration::from_secs(settings.journal_hold_warn_seconds));
        let restart = observation
            .sample(
                async { Ok(worker.journal.probe().await?) },
                || (Instant::now(), c6_core::now_ms()),
                || worker.journal.holders_summary(),
                &settings,
            )
            .await;
        if restart {
            let allowed = match &mut history {
                Ok(history) => history.record(c6_core::now_ms(), settings.journal_restart_max_per_hour),
                Err(e) => Err(anyhow::anyhow!("{e:#}")),
            };
            match allowed {
                Ok(true) => {
                    tracing::error!(
                        failures = observation.consecutive_failures,
                        stalled_seconds = observation.failed_at.map_or(0, |first| first.elapsed().as_secs()),
                        last_error = ?observation.report.last_error,
                        holders = %observation.report.holders,
                        exit_code = EXIT_CODE,
                        "worker journal write probe stalled; exiting for service-manager restart"
                    );
                    // No journal wait here: committed events replay on attach.
                    worker.link.flush_ephemeral();
                    return Ok(());
                }
                Ok(false) => tracing::warn!("worker journal restart limit reached; staying up degraded"),
                Err(error) => tracing::warn!(%error, "cannot persist worker journal restart history; staying up degraded"),
            }
            observation.report.restart_guard = true;
        }
        *worker.journal_health.lock().unwrap() = Some(observation.report.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_default_when_omitted() {
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(s.journal_hold_warn_seconds, 60);
        assert_eq!(s.journal_probe_seconds, 15);
        assert_eq!(s.journal_stall_restart_seconds, 120);
        assert_eq!(s.journal_restart_max_per_hour, 3);
        assert!(s.journal_restart_enabled);
    }

    #[tokio::test]
    async fn continuous_failures_trigger_once_guarded_and_success_clears_episode() {
        let mut o = Observation::default();
        let start = Instant::now();
        let mut settings = Settings::default();
        async fn sample(o: &mut Observation, s: &Settings, start: Instant, at: u64, healthy: bool) -> bool {
            o.sample(
                async { if healthy { Ok(()) } else { anyhow::bail!("fake journal pool timeout") } },
                || (start + Duration::from_secs(at), 1_000 + at as i64 * 1_000),
                || "fake_write (60s)".into(),
                s,
            )
            .await
        }
        assert!(!sample(&mut o, &settings, start, 0, false).await);
        assert!(!sample(&mut o, &settings, start, 119, false).await);
        assert_eq!(o.report.degraded_since_ms, Some(1_000));
        settings.journal_restart_enabled = false;
        assert!(!sample(&mut o, &settings, start, 120, false).await);
        settings.journal_restart_enabled = true;
        assert!(sample(&mut o, &settings, start, 121, false).await);
        assert_eq!(o.consecutive_failures, 4);
        assert_eq!(o.report.holders, "fake_write (60s)");
        o.report.restart_guard = true;
        assert!(!sample(&mut o, &settings, start, 136, false).await);
        assert!(!sample(&mut o, &settings, start, 151, true).await);
        assert_eq!(o.consecutive_failures, 0);
        assert_eq!(o.report.degraded_since_ms, None);
        assert_eq!(o.report.last_error, None);
        assert!(!o.report.restart_guard);
        assert!(!sample(&mut o, &settings, start, 166, false).await);
    }

    #[test]
    fn rolling_limit_survives_open_and_denies_the_fourth_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mut history = History::open(dir.path()).unwrap();
        let now = 1_000_000;
        for offset in [0, 100, 200] {
            assert!(history.record(now + offset, 3).unwrap());
        }
        let mut history = History::open(dir.path()).unwrap();
        assert_eq!(history.latest(), Some(now + 200));
        assert!(!history.record(now + 300, 3).unwrap());
        assert!(history.record(now + HOUR_MS, 3).unwrap());
    }
}
