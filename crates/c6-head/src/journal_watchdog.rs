//! Worker journal observations and connection-local command recovery.

use std::collections::BTreeSet;
use std::time::Duration;

use c6_api::WorkerJournalHealth;
use c6_core::WorkerId;
use c6_proto::JournalHealth;
use tokio::time::Instant;

use crate::HeadState;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Alert {
    Uplink(i64, u64),
    Recovered(i64),
    Degraded(i64),
    Restarted(i64),
    LoopGuard(i64),
}

#[derive(Default)]
pub(crate) struct Journal {
    pub(crate) report: Option<(u64, WorkerJournalHealth)>,
    latest_restart: Option<i64>,
}

impl Journal {
    /// Kept across reattachments so a reconnect is not a new incident.
    pub(crate) fn observe(&mut self, conn: u64, now: i64, health: JournalHealth) -> Vec<Alert> {
        let old = self.report.as_ref().map(|(_, h)| h);
        let mut alerts = Vec::new();
        if let Some(since) = health.degraded_since_ms {
            let previous_episode = old.and_then(|h| h.degraded_since_ms);
            if previous_episode != Some(since) {
                alerts.push(Alert::Degraded(since));
            }
            if health.restart_guard && (previous_episode != Some(since) || !old.is_some_and(|h| h.restart_guard)) {
                alerts.push(Alert::LoopGuard(since));
            }
        }
        if let Some(at) = health.restarted_at_ms.filter(|at| self.latest_restart.is_none_or(|last| *at > last)) {
            self.latest_restart = Some(at);
            alerts.push(Alert::Restarted(at));
        }
        self.report = Some((
            conn,
            WorkerJournalHealth {
                observed_at_ms: now,
                degraded_since_ms: health.degraded_since_ms,
                last_error: health.last_error,
                holders: health.holders,
                restarted_at_ms: health.restarted_at_ms,
                restart_guard: health.restart_guard,
            },
        ));
        alerts
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Pulse {
    pub(crate) generation: u64,
    pub(crate) degraded: bool,
}

/// The lane retains its normal delivery cursor, but cannot advance it while
/// the journal is degraded. After a rejection, require affirmative evidence
/// newer than the rejection observation, not simply the last known good ping.
#[derive(Default)]
pub(crate) struct Replay {
    deferred: BTreeSet<i64>,
    last_rejection: Option<(u64, Instant)>,
}

impl Replay {
    pub(crate) fn defer(&mut self, seq: i64, pulse: Pulse, now: Instant) {
        self.deferred.insert(seq);
        self.last_rejection = Some((pulse.generation, now + Duration::from_secs(15)));
    }

    /// Before any explicit health report, older workers can only tell us
    /// about journal trouble by rejecting commands. Retry on a bounded delay.
    pub(crate) fn legacy_retry_at(&self, pulse: Pulse) -> Option<Instant> {
        if pulse.generation == 0 { self.last_rejection.map(|(_, at)| at) } else { None }
    }

    pub(crate) fn ready(&self, pulse: Pulse, now: Instant) -> bool {
        !pulse.degraded
            && self.last_rejection.is_none_or(|(generation, at)| pulse.generation > generation || (pulse.generation == 0 && now >= at))
    }

    pub(crate) fn oldest(&self) -> Option<i64> {
        self.deferred.first().copied()
    }

    pub(crate) fn sent(&mut self, seq: i64) {
        self.deferred.remove(&seq);
        if self.deferred.is_empty() {
            self.last_rejection = None;
        }
    }
}

pub(crate) fn recoverable(reason: &str) -> bool {
    let reason = reason.strip_prefix("worker error: ").unwrap_or(reason);
    let reason = reason.strip_prefix("could not record subagent report: ").unwrap_or(reason);
    // Only strip known append-admission context. A nested journal error in
    // an uncertain rewind/side-effect failure is not permission to replay.
    if reason.starts_with("starting append of seq ") || reason.starts_with("starting turn append to ") {
        let Some((_, cause)) = reason.split_once(": worker journal unavailable: ") else { return false };
        return cause.starts_with("acquiring ") || cause.starts_with("beginning transaction ");
    }
    reason.starts_with("worker journal unavailable: acquiring ")
        || reason.starts_with("worker journal unavailable: beginning transaction ")
        || reason == "pool timed out while waiting for an open connection"
        || reason == "parent stopped before taking the report"
}

async fn claim_alert(pool: &sqlx::SqlitePool, worker: &str, kind: &str, episode: i64) -> sqlx::Result<bool> {
    let result = sqlx::query("INSERT OR IGNORE INTO worker_journal_alerts (worker_id, kind, episode_ms) VALUES (?, ?, ?)")
        .bind(worker)
        .bind(kind)
        .bind(episode)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() == 1)
}

pub(crate) async fn notify(st: &HeadState, worker: WorkerId, alerts: Vec<Alert>) {
    let row = st.store.worker(worker).await.ok().flatten();
    let id = worker.to_string();
    let name = row.as_ref().map(|row| row.name.as_str()).filter(|name| !name.is_empty()).unwrap_or(&id);
    let labels: Vec<String> = row.as_ref().and_then(|row| serde_json::from_str(&row.labels).ok()).unwrap_or_default();
    for alert in alerts {
        if matches!(alert, Alert::Uplink(..) | Alert::Recovered(_)) {
            let (kind, episode, message, priority) = match alert {
                Alert::Uplink(id, 0) => ("uplink", id, format!("event sender on {name} stopped; reconnecting"), "high"),
                Alert::Uplink(id, n) => ("uplink", id, format!("events from {name} stalled for {n}s; reconnecting"), "high"),
                Alert::Recovered(id) => ("uplink_recovered", id, format!("events from {name} flowing again"), "normal"),
                _ => unreachable!(),
            };
            match claim_alert(st.store.pool(), &id, kind, episode).await {
                Ok(true) => st.notifier.send(crate::notify::Note {
                    event: "machine",
                    title: format!("Worker event uplink: {name}"),
                    message,
                    priority,
                    labels: labels.clone(),
                    path: Some("/machines".into()),
                    ..Default::default()
                }),
                Ok(false) => (),
                Err(error) => tracing::warn!(%worker, %error, kind, "could not record uplink notification"),
            }
            continue;
        }
        let (kind, episode, title, prompt, priority) = match alert {
            Alert::Uplink(..) | Alert::Recovered(_) => unreachable!(),
            Alert::Degraded(since) => ("degraded", since, "Worker journal unavailable", "worker.journal_degraded_notification", "high"),
            Alert::Restarted(at) => {
                ("restart", at, "Worker restarted by journal watchdog", "worker.journal_restarted_notification", "normal")
            }
            Alert::LoopGuard(since) => {
                ("guard", since, "Worker journal watchdog stopped restarting", "worker.journal_loop_guard_notification", "high")
            }
        };
        let template = crate::prompts::get(st, prompt, crate::realms::HOME).await;
        // Claim before sending. A replacement head observing the same
        // episode must not notify again, even if the worker reattaches.
        match claim_alert(st.store.pool(), &id, kind, episode).await {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                tracing::warn!(%worker, %error, kind, "could not record worker journal notification");
                continue;
            }
        }
        st.notifier.send(crate::notify::Note {
            event: "machine",
            title: format!("{title}: {name}"),
            message: c6_api::prompts::fill(&template, &[("worker", name)]),
            priority,
            labels: labels.clone(),
            path: Some("/machines".into()),
            ..Default::default()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn episode_claim_survives_a_head_restart() {
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

        let dir = tempfile::tempdir().unwrap();
        let options = SqliteConnectOptions::new().filename(dir.path().join("head.db")).create_if_missing(true);
        let pool = SqlitePoolOptions::new().connect_with(options.clone()).await.unwrap();
        sqlx::query("CREATE TABLE workers (id TEXT PRIMARY KEY)").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO workers (id) VALUES ('worker')").execute(&pool).await.unwrap();
        sqlx::query(include_str!("../migrations/0095_worker_journal_alerts.sql")).execute(&pool).await.unwrap();
        assert!(claim_alert(&pool, "worker", "degraded", 10).await.unwrap());
        pool.close().await;

        let pool = SqlitePoolOptions::new().connect_with(options).await.unwrap();
        assert!(!claim_alert(&pool, "worker", "degraded", 10).await.unwrap());
        assert!(claim_alert(&pool, "worker", "guard", 10).await.unwrap());
        assert!(claim_alert(&pool, "worker", "degraded", 20).await.unwrap());
    }

    #[test]
    fn deduplicates_alerts_and_rearms_on_new_episodes() {
        let mut journal = Journal::default();
        let degraded = JournalHealth { degraded_since_ms: Some(10), restarted_at_ms: Some(9), restart_guard: true, ..Default::default() };
        assert_eq!(journal.observe(1, 10, degraded.clone()), [Alert::Degraded(10), Alert::LoopGuard(10), Alert::Restarted(9)]);
        assert!(journal.observe(1, 11, degraded.clone()).is_empty());
        assert!(journal.observe(2, 12, JournalHealth::default()).is_empty());
        assert_eq!(
            journal.observe(2, 13, JournalHealth { degraded_since_ms: Some(13), ..degraded.clone() }),
            [Alert::Degraded(13), Alert::LoopGuard(13)]
        );
        assert_eq!(journal.observe(3, 14, JournalHealth { restarted_at_ms: Some(14), ..Default::default() }), [Alert::Restarted(14)]);
    }

    #[test]
    fn waits_for_fresh_healthy_evidence_and_keeps_only_rejected_sequences() {
        let now = Instant::now();
        let mut replay = Replay::default();
        let pulse = |generation, degraded| Pulse { generation, degraded };
        replay.defer(20, pulse(1, false), now);
        replay.defer(12, pulse(1, false), now);
        replay.defer(20, pulse(1, false), now);
        assert!(!replay.ready(pulse(1, false), now));
        assert!(!replay.ready(pulse(2, true), now));
        assert!(replay.ready(pulse(3, false), now));
        assert_eq!(replay.oldest(), Some(12));
        replay.sent(12);
        assert_eq!(replay.oldest(), Some(20));
        replay.sent(20);
        assert_eq!(replay.oldest(), None);
    }

    #[test]
    fn legacy_fallback_is_delayed_and_normal_errors_are_not_retried() {
        let now = Instant::now();
        let mut replay = Replay::default();
        let absent = Pulse::default();
        replay.defer(1, absent, now);
        assert!(!replay.ready(absent, now));
        assert!(replay.ready(absent, replay.legacy_retry_at(absent).unwrap()));
        assert!(recoverable("pool timed out while waiting for an open connection"));
        assert!(recoverable("worker journal unavailable: acquiring durable pool for create"));
        assert!(recoverable("worker error: worker journal unavailable: acquiring durable pool for create"));
        assert!(recoverable("worker journal unavailable: beginning transaction for create"));
        assert!(recoverable("could not record subagent report: worker journal unavailable: acquiring durable pool for append"));
        assert!(recoverable(
            "worker error: starting append of seq 3 to session: worker journal unavailable: acquiring durable pool for append_owned"
        ));
        assert!(recoverable(
            "could not record subagent report: starting append of seq 3 to session: worker journal unavailable: beginning transaction for append_owned"
        ));
        assert!(recoverable("starting turn append to session: worker journal unavailable: acquiring durable pool for append_turn_owned"));
        assert!(!recoverable(
            "could not record subagent report: Rewind could not be confirmed: worker journal unavailable: acquiring durable pool"
        ));
        assert!(!recoverable("starting append of seq 3 to session: worker journal unavailable: probe timed out running SQLite"));
        assert!(!recoverable("worker journal unavailable: probe timed out running SQLite"));
        assert!(!recoverable("Rewind could not be confirmed: worker journal unavailable: acquiring durable pool"));
        assert!(!recoverable("unknown session"));
        assert!(recoverable("parent stopped before taking the report"));
        assert!(!recoverable("parent stopped before recording the report"), "a dropped acknowledgment is ambiguous");
    }
}
