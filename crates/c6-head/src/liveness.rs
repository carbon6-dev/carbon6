//! Deterministic evidence and bounded waits (docs/liveness.md). No model calls.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use c6_core::{WorkerId, now_ms};
use c6_proto::{HeldProcessState, SessionActivityKind, SessionActorState, SessionLivenessReport};
use serde_json::{Value, json};
use sqlx::Row;

use crate::HeadState;
use crate::registry::ConnectionStamp;
use crate::store::SessionRow;

pub(crate) const PLANNED_RESTART_MS: i64 = 5 * 60 * 1000;
pub(crate) const HEAD_RESTART_UNTIL: &str = "liveness.head_restart_until";
const STARTUP_RECONNECT_MS: i64 = 2 * 60 * 1000;

struct Startup(i64);

impl Default for Startup {
    fn default() -> Self {
        Self(now_ms())
    }
}

#[derive(Clone)]
struct Evidence {
    worker: WorkerId,
    connection: u64,
    received: i64,
    generation: u64,
    changed: i64,
    report: c6_proto::SessionLiveness,
}

impl Evidence {
    fn fresh_after(&self, progress: Option<Progress>) -> bool {
        progress.is_none_or(|p| self.generation > p.generation)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Progress {
    at: i64,
    generation: u64,
}

#[derive(Default)]
pub(crate) struct Runtime {
    started: Startup,
    evidence: Mutex<HashMap<String, Evidence>>,
    disconnected: Mutex<HashMap<WorkerId, (ConnectionStamp, i64)>>,
    /// Sweep is also a public test hook; serialize it with scheduled sweeps.
    sweep: tokio::sync::Mutex<()>,
    changed: tokio::sync::Notify,
    progress: Mutex<HashMap<String, Progress>>,
    // Allocated under the liveness commit lock; timestamps only measure elapsed time.
    generation: AtomicU64,
}

pub(crate) async fn progress(st: &HeadState, session: &str) {
    let _fence = st.registry.liveness_commit.lock().await;
    let generation = st.liveness.generation.fetch_add(1, Ordering::Relaxed);
    st.liveness.progress.lock().unwrap().insert(session.to_owned(), Progress { at: now_ms(), generation });
}

/// Project ephemeral actor state onto authorized API rows, never persisting it
/// as a second source of session/task state. A previous connection or ownership
/// epoch cannot advertise a pending warm-up for the current actor.
pub(crate) async fn hydrate_sessions(st: &HeadState, sessions: &mut [c6_api::Session]) -> anyhow::Result<()> {
    let _fence = st.registry.liveness_commit.lock().await;
    let ids = serde_json::to_string(&sessions.iter().map(|s| &s.id).collect::<Vec<_>>())?;
    let owners: HashMap<String, (String, i64)> = sqlx::query_as::<_, (String, String, i64)>(
        "SELECT id, worker_id, ownership_epoch FROM sessions WHERE id IN (SELECT value FROM json_each(?))",
    )
    .bind(ids)
    .fetch_all(st.store.pool())
    .await?
    .into_iter()
    .map(|(id, worker, epoch)| (id, (worker, epoch)))
    .collect();
    let progress = st.liveness.progress.lock().unwrap();
    let evidence = st.liveness.evidence.lock().unwrap();
    for session in sessions {
        session.waiting_on.clear();
        session.keep_warm_next_ms = None;
        let Some((worker, epoch)) = owners.get(&session.id) else { continue };
        let Some(e) = evidence.get(&session.id).filter(|e| {
            e.worker == c6_core::WorkerId(session.worker_id)
                && e.worker.to_string() == *worker
                && e.report.ownership_epoch as i64 == *epoch
                && st.registry.connection_stamp(e.worker).live == Some(e.connection)
                && e.fresh_after(progress.get(&session.id).copied())
        }) else {
            continue;
        };
        session.waiting_on = e.report.waiting_on.clone();
        session.keep_warm_next_ms = (e.report.keep_warm_next_ms > 0).then_some(e.report.keep_warm_next_ms);
    }
    Ok(())
}

/// Apply a complete connection snapshot, reconstructed from deltas by the
/// hub. The loss commit fence orders both new and withdrawn evidence against
/// a declaration. This path never waits for worker event persistence.
pub(crate) async fn report(st: &HeadState, worker: WorkerId, connection: u64, report: SessionLivenessReport) {
    let _fence = st.registry.liveness_commit.lock().await;
    if st.registry.get(worker).is_none_or(|c| c.conn_id != connection) {
        return;
    }
    let now = now_ms();
    let generation = st.liveness.generation.fetch_add(1, Ordering::Relaxed);
    let mut book = st.liveness.evidence.lock().unwrap();
    {
        let present: HashSet<_> = report.sessions.iter().map(|r| r.session_id.as_str()).collect();
        book.retain(|id, e| e.worker != worker || e.connection != connection || present.contains(id.as_str()));
    }
    for r in report.sessions {
        let changed = book
            .get(&r.session_id)
            .filter(|old| {
                old.worker == worker
                    && old.connection == connection
                    && old.report.ownership_epoch == r.ownership_epoch
                    && old.report.activity_kind == r.activity_kind
                    && (old.report.actor_state == r.actor_state
                        || matches!(
                            SessionActorState::try_from(old.report.actor_state),
                            Ok(SessionActorState::Running | SessionActorState::Unresponsive)
                        ) && matches!(
                            SessionActorState::try_from(r.actor_state),
                            Ok(SessionActorState::Running | SessionActorState::Unresponsive)
                        ))
            })
            .map_or(now, |old| old.changed);
        book.insert(r.session_id.clone(), Evidence { worker, connection, received: now, generation, changed, report: r });
    }
    drop(book);
    st.liveness.changed.notify_one();
}

/// The report task owns this connection's evidence even after replacement.
/// A replacement (or a move to a different worker) may already have reported.
pub(crate) async fn forget_connection(st: &HeadState, worker: WorkerId, connection: u64) {
    let _fence = st.registry.liveness_commit.lock().await;
    st.liveness.evidence.lock().unwrap().retain(|_, e| e.worker != worker || e.connection != connection);
}

pub(crate) fn spawn(st: Arc<HeadState>) {
    tokio::spawn(async move {
        let mut workers = st.registry.subscribe();
        let mut attached = st.registry.connected_ids();
        loop {
            let seconds = crate::sessions::subagent_limits(&st, None).await.unwrap_or_default().liveness_sweep_seconds.max(1);
            tokio::select! {
                _ = st.shutdown.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_secs(seconds.into())) => {},
                _ = st.liveness.changed.notified() => {},
                // The registry changes for many reasons; only a worker
                // coming or going changes what a sweep finds.
                _ = workers.changed() => {
                    let now = st.registry.connected_ids();
                    if now == attached {
                        continue;
                    }
                    attached = now;
                },
            }
            if let Err(error) = sweep_at(&st, now_ms()).await {
                tracing::warn!(%error, "liveness sweep failed; retrying on next sweep");
            }
        }
    });
}

fn elapsed(now: i64, then: i64) -> i64 {
    now.saturating_sub(then).max(0)
}

/// Explicit observation time makes grace and silence tests deterministic.
/// A declaration never manufactures a sequence in the worker's journal.
pub async fn sweep_at(st: &HeadState, now: i64) -> anyhow::Result<()> {
    sweep_since(st, st.liveness.started.0, now).await
}

async fn sweep_since(st: &HeadState, started: i64, now: i64) -> anyhow::Result<()> {
    let _sweep = st.liveness.sweep.lock().await;
    if st.shutdown.is_cancelled() {
        return Ok(());
    }
    let progress_before_read = {
        let _fence = st.registry.liveness_commit.lock().await;
        st.liveness.generation.load(Ordering::Relaxed)
    };
    let sessions = background_sessions(st, true).await?;
    let evidence: HashMap<_, _> = {
        let book = st.liveness.evidence.lock().unwrap();
        sessions.iter().filter_map(|s| book.get(&s.id).map(|e| (s.id.clone(), e.clone()))).collect()
    };
    let progress: HashMap<_, _> = {
        // A missing actor report alone doesn't prove dormancy: fresh work
        // can reach the journal before its actor appears in a heartbeat.
        // Use durable eligibility and keep any progress since the read began.
        let _fence = st.registry.liveness_commit.lock().await;
        let eligible: HashSet<_> = sessions.iter().map(|s| s.id.as_str()).collect();
        let mut book = st.liveness.progress.lock().unwrap();
        book.retain(|id, p| p.generation >= progress_before_read || eligible.contains(id.as_str()));
        sessions.iter().filter_map(|s| book.get(&s.id).map(|p| (s.id.clone(), *p))).collect()
    };
    let head_restart_until = st.store.setting(HEAD_RESTART_UNTIL).await?.and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
    // The update protocol already persists installing/restarting before a
    // worker's installer can stop it. Only the latest status qualifies: a
    // failed/done update must not hide an unrelated subsequent disconnect.
    let planned: HashMap<String, i64> = sqlx::query_as::<_, (String, i64)>(
        "SELECT machine, updated_at FROM update_machines u WHERE state IN ('installing', 'restarting') \
         AND updated_at > ? AND NOT EXISTS (SELECT 1 FROM update_machines n WHERE n.machine = u.machine \
         AND (n.updated_at > u.updated_at OR (n.updated_at = u.updated_at AND n.rowid > u.rowid)))",
    )
    .bind(now.saturating_sub(PLANNED_RESTART_MS))
    .fetch_all(st.store.pool())
    .await?
    .into_iter()
    .collect();
    let pending: HashSet<String> = sqlx::query_scalar("SELECT DISTINCT child_id FROM remote_delegations WHERE state = 'waiting'")
        .fetch_all(st.store.pool())
        .await?
        .into_iter()
        .collect();
    let tasks: HashSet<String> = sqlx::query_scalar("SELECT DISTINCT session_id FROM running_tasks WHERE counted = 1")
        .fetch_all(st.store.pool())
        .await?
        .into_iter()
        .collect();
    reconcile_reconnects(st, now).await?;
    // Continued work resolves an earlier observation, never an unrelated
    // metadata edit or another heartbeat from the same dead incarnation.
    // Most sweeps have nothing open: don't take the write lock for them.
    let open: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM liveness_incidents WHERE resolved_at IS NULL)").fetch_one(st.store.pool()).await?;
    let resolved = if !open {
        0
    } else {
        sqlx::query(
            "UPDATE liveness_incidents SET resolved_at = ? WHERE resolved_at IS NULL AND EXISTS \
         (SELECT 1 FROM sessions s WHERE s.id = session_id AND (\
          (process_incident_id IS NULL AND s.last_seq > liveness_incidents.last_seq) \
          OR (process_incident_id IS NOT NULL AND (s.archived != 0 OR s.observed != 0)) \
          OR (liveness_incidents.worker_id IS NOT NULL AND (s.worker_id <> liveness_incidents.worker_id \
              OR s.ownership_epoch <> liveness_incidents.ownership_epoch))))",
        )
        .bind(now)
        .execute(st.store.pool())
        .await?
        .rows_affected()
    };
    if resolved != 0 {
        st.registry.bump();
        st.attention.changed();
    }
    let mut limits = HashMap::new();
    let open_processes: HashSet<String> = sqlx::query_scalar(
        "SELECT DISTINCT session_id FROM liveness_incidents WHERE process_incident_id IS NOT NULL AND resolved_at IS NULL",
    )
    .fetch_all(st.store.pool())
    .await?
    .into_iter()
    .collect();
    for s in &sessions {
        if let std::collections::hash_map::Entry::Vacant(entry) = limits.entry(s.realm.clone()) {
            entry.insert(crate::sessions::subagent_limits(st, Some(&s.realm)).await?);
        }
        let l = &limits[&s.realm];
        let Ok(worker) = s.worker_id.parse::<WorkerId>() else { continue };
        let stamp = st.registry.connection_stamp(worker);
        let current = evidence
            .get(&s.id)
            .filter(|e| e.worker == worker && Some(e.connection) == stamp.live && e.report.ownership_epoch as i64 == s.ownership_epoch);
        if let Some(e) = current.filter(|e| open_processes.contains(&s.id) || !e.report.process_incidents.is_empty()) {
            reconcile_processes(st, s, e, l.liveness_escalate_seconds, now).await?;
        }
        let waiting =
            matches!(s.status.as_str(), "running" | "waiting") || s.notices_proceeding || pending.contains(&s.id) || tasks.contains(&s.id);
        if !waiting {
            continue;
        }
        let mut checked_evidence = None;
        let cause = if stamp.live.is_some() {
            st.liveness.disconnected.lock().unwrap().remove(&worker);
            // Reports from superseded connections/owners cannot certify work.
            if let Some(e) = current {
                checked_evidence = Some(e);
                let r = &e.report;
                // The newest event, by key: MAX(ts) read the whole log.
                let last: Option<i64> = sqlx::query_scalar("SELECT ts FROM events WHERE session_id = ? ORDER BY seq DESC LIMIT 1")
                    .bind(&s.id)
                    .fetch_optional(st.store.pool())
                    .await?;
                let silent = elapsed(now, last.unwrap_or(s.created_at).max(e.changed).max(progress.get(&s.id).map_or(0, |p| p.at)));
                let actor = SessionActorState::try_from(r.actor_state).unwrap_or(SessionActorState::Unspecified);
                let current = e.fresh_after(progress.get(&s.id).copied());
                match actor {
                    // Resource recovery may wait indefinitely. A previously
                    // exited held process is not evidence that this actor died.
                    SessionActorState::WaitingForDisk => None,
                    SessionActorState::Stopped if current => Some(format!("session actor stopped: {}", r.reason)),
                    _ if current && r.held_process == HeldProcessState::Exited as i32 => Some("held process exited".into()),
                    SessionActorState::Unresponsive if current => Some(format!("session actor unresponsive: {}", r.reason)),
                    SessionActorState::Recovering if current && elapsed(now, e.changed) >= i64::from(l.session_recovery_seconds) * 1000 => {
                        Some(format!("session recovering beyond {} seconds: {}", l.session_recovery_seconds, r.reason))
                    }
                    SessionActorState::Idle
                        if current
                            && s.status == "running"
                            && r.running_background_tasks == 0
                            && r.last_event_seq == Some(s.last_seq as u64) =>
                    {
                        // The independent control lane can overtake event replay
                        // for arbitrarily long. Require the exact journal frontier
                        // as well as a report newer than the last ingested event.
                        (elapsed(now, e.changed) >= i64::from(l.liveness_sweep_seconds) * 1000)
                            .then(|| "turn marked running but its actor is idle with no live work".into())
                    }
                    SessionActorState::Running
                        if current
                            && !matches!(
                                SessionActivityKind::try_from(r.activity_kind),
                                Ok(SessionActivityKind::Tool | SessionActivityKind::Subagent)
                            )
                            && silent >= i64::from(l.liveness_model_silence_seconds) * 1000 =>
                    {
                        Some(format!("no model progress for {} seconds; last activity at {}", silent / 1000, last.unwrap_or(e.changed)))
                    }
                    _ => None,
                }
            } else {
                // Missing evidence is not actor death. An upgraded worker
                // that cannot report still needs a bounded visible warning.
                None
            }
        } else {
            // A worker unseen by this head gets a fresh grace from startup,
            // independent of downtime and the timing of the first sweep.
            let since = if stamp.last.is_none() {
                started
            } else {
                let mut disconnected = st.liveness.disconnected.lock().unwrap();
                let entry = disconnected.entry(worker).or_insert((stamp, now));
                if entry.0 != stamp {
                    *entry = (stamp, now);
                }
                entry.1.max(started)
            };
            // With no attachment since boot, absence is not evidence that the
            // worker process died: its old stream died with this head. After a
            // successful attach, ordinary disconnect grace applies again.
            let startup_until = if stamp.last.is_none() {
                (started + STARTUP_RECONNECT_MS).max(head_restart_until.min(started + PLANNED_RESTART_MS))
            } else {
                0
            };
            let planned_until = planned.get(&worker.to_string()).map_or(0, |at| at + PLANNED_RESTART_MS);
            (now >= startup_until.max(planned_until) && elapsed(now, since) >= i64::from(l.liveness_worker_grace_seconds) * 1000)
                .then(|| format!("worker disconnected for {} seconds", elapsed(now, since) / 1000))
        };
        if let Some(cause) = cause {
            let fence = LossFence { worker, stamp, evidence: checked_evidence, progress: progress.get(&s.id).copied() };
            record_loss(st, s, fence, &cause, now).await?;
        }
    }
    for parent in &sessions {
        let mut tree: HashSet<&str> = HashSet::from([parent.id.as_str()]);
        // Include descendants at every depth, including idle intermediates.
        loop {
            let old = tree.len();
            for s in &sessions {
                if s.parent_id.as_deref().is_some_and(|p| tree.contains(p)) {
                    tree.insert(&s.id);
                }
            }
            if tree.len() == old {
                break;
            }
        }
        let descendants: Vec<&SessionRow> = sessions
            .iter()
            .filter(|s| {
                s.id != parent.id
                    && tree.contains(s.id.as_str())
                    && s.parent_call_id.is_some()
                    && (pending.contains(&s.id)
                        || matches!(s.status.as_str(), "running" | "waiting")
                        || s.notices_proceeding
                        || tasks.contains(&s.id))
            })
            .collect();
        if descendants.is_empty() {
            continue;
        }
        // A long tool or counted background process is work, not silence.
        // Check the whole tree (including idle intermediates and the parent),
        // using the same connection/ownership and progress fences as loss.
        let live_work = sessions.iter().filter(|s| tree.contains(s.id.as_str())).any(|s| {
            let Ok(worker) = s.worker_id.parse::<WorkerId>() else { return false };
            evidence.get(&s.id).is_some_and(|e| {
                e.worker == worker
                    && Some(e.connection) == st.registry.connection_stamp(worker).live
                    && e.report.ownership_epoch as i64 == s.ownership_epoch
                    && e.fresh_after(progress.get(&s.id).copied())
                    && matches!(SessionActorState::try_from(e.report.actor_state), Ok(SessionActorState::Running | SessionActorState::Idle))
                    && e.report.held_process != HeldProcessState::Exited as i32
                    && exempts_tree_silence(&e.report)
            })
        });
        if live_work {
            continue;
        }
        let last = sessions
            .iter()
            .filter(|s| tree.contains(s.id.as_str()))
            .map(|s| s.updated_at.max(progress.get(&s.id).map_or(0, |p| p.at)))
            .max()
            .unwrap_or(parent.updated_at);
        let window = i64::from(limits[&parent.realm].liveness_tree_silence_seconds) * 1000;
        if elapsed(now, last) < window {
            continue;
        }
        let pending =
            descendants.iter().map(|s| format!("{} ({}) pending since {}", s.id, s.title, s.updated_at)).collect::<Vec<_>>().join("\n");
        record_silence(st, parent, &pending, now).await?;
    }
    // Retry durable incidents whose parent could not be queued last time.
    let undelivered = sqlx::query(
        "SELECT i.id, i.session_id, i.kind, i.cause, i.reconnect_pending FROM liveness_incidents i JOIN sessions s ON s.id = i.session_id \
         WHERE i.process_incident_id IS NULL AND i.delivered = 0 AND i.resolved_at IS NULL AND (i.kind <> 'lost' OR \
           (i.last_seq = s.last_seq AND (i.worker_id IS NULL OR (i.worker_id = s.worker_id AND i.ownership_epoch = s.ownership_epoch))))",
    )
    .fetch_all(st.store.pool())
    .await?;
    for row in undelivered {
        let Some(s) = sessions.iter().find(|s| s.id == row.get::<String, _>("session_id")) else { continue };
        // Attach can win after record_loss commits but before delivery.
        if row.get::<bool, _>("reconnect_pending") && st.registry.connection_stamp(s.worker_id.parse()?).live.is_some() {
            reconcile_reconnects(st, now).await?;
            continue;
        }
        deliver(st, s, &row.get::<String, _>("id"), &row.get::<String, _>("kind"), &row.get::<String, _>("cause")).await?;
    }
    crate::status_updates::sweep(st, now).await?;
    crate::idle_metrics::sweep_at(st, now).await?;
    Ok(())
}

// A live link refutes a disconnect, not an actor failure. Even a gated model
// turn with no new journal entries can recover. Sweeps serialize retries.
async fn reconcile_reconnects(st: &HeadState, now: i64) -> anyhow::Result<()> {
    let rows =
        sqlx::query("SELECT id, session_id, worker_id, ownership_epoch, delivered FROM liveness_incidents WHERE reconnect_pending = 1")
            .fetch_all(st.store.pool())
            .await?;
    for row in rows {
        let worker: String = row.get("worker_id");
        let child = st.store.session(&row.get::<String, _>("session_id")).await?;
        let same_owner = child.filter(|s| s.worker_id == worker && s.ownership_epoch == row.get::<i64, _>("ownership_epoch"));
        let id: String = row.get("id");
        if let Some(child) = same_owner {
            if st.registry.connection_stamp(worker.parse()?).live.is_none() {
                continue;
            }
            // A crash can split the parent command commit from delivered=1.
            let prefix = format!("liveness:lost:{}:{id}:", child.id);
            if row.get::<bool, _>("delivered")
                || sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM commands WHERE session_id = ? AND substr(id, 1, length(?)) = ?)",
                )
                .bind(&child.parent_id)
                .bind(&prefix)
                .bind(&prefix)
                .fetch_one(st.store.pool())
                .await?
            {
                crate::remote::recovered_notice(st, &child, &id).await?;
            }
        }
        sqlx::query("UPDATE liveness_incidents SET resolved_at = COALESCE(resolved_at, ?), reconnect_pending = 0 WHERE id = ?")
            .bind(now)
            .bind(id)
            .execute(st.store.pool())
            .await?;
        st.registry.bump();
        st.attention.changed();
    }
    Ok(())
}

fn exempts_tree_silence(r: &c6_proto::SessionLiveness) -> bool {
    r.non_stalled_background_processes.unwrap_or(r.running_background_processes) > 0
        || r.actor_state == SessionActorState::Running as i32
            && r.activity_kind == SessionActivityKind::Tool as i32
            && !r.waiting_on_subagents
            && !r.waiting_on_background
}

fn process_prompt(p: &c6_proto::ProcessLivenessIncident) -> Option<&'static str> {
    if p.incident_id.is_empty() || p.task_id.is_empty() {
        return None;
    }
    match p.kind.as_str() {
        "stall" => Some("session.liveness_stall"),
        "deadlock" => Some("session.liveness_deadlock"),
        "hung" => Some("session.liveness_hung"),
        "budget" => Some("session.liveness_budget"),
        "orphan" => Some("session.liveness_orphan"),
        _ => None,
    }
}

/// Reconcile worker episodes independently of journal activity: reacting to a
/// notice (or any other turn progress) doesn't fix a background process.
async fn reconcile_processes(st: &HeadState, s: &SessionRow, e: &Evidence, escalate_seconds: u32, now: i64) -> anyhow::Result<()> {
    let mut seen = HashSet::new();
    let episodes: Vec<_> = e
        .report
        .process_incidents
        .iter()
        .filter_map(|p| Some((p, process_prompt(p)?)))
        .filter(|(p, _)| seen.insert(p.incident_id.as_str()))
        .collect();
    let templates = if episodes.is_empty() { None } else { Some(crate::prompts::all(st, &s.realm).await) };
    let mut tx = st.store.pool().begin_with("BEGIN IMMEDIATE").await?;
    let Some(owner) = sqlx::query_as::<_, SessionRow>(
        "SELECT * FROM sessions WHERE id = ? AND worker_id = ? AND ownership_epoch = ? AND archived = 0 AND observed = 0",
    )
    .bind(&s.id)
    .bind(&s.worker_id)
    .bind(s.ownership_epoch)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(());
    };
    // Absence in an explicitly supported report, not a disconnect or a report
    // from an old worker, means the process resumed or ended.
    let mut changed = false;
    if e.report.non_stalled_background_processes.is_some() {
        changed = sqlx::query(
            "UPDATE liveness_incidents SET resolved_at = ? WHERE session_id = ? AND process_incident_id IS NOT NULL \
             AND resolved_at IS NULL AND process_incident_id NOT IN (SELECT value FROM json_each(?))",
        )
        .bind(now)
        .bind(&s.id)
        .bind(serde_json::to_string(&seen)?)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            != 0;
    }
    let mut deliveries = HashSet::new();
    let mut notes = Vec::new();
    if let Some(templates) = templates {
        for (p, prompt) in episodes {
            let upserted = sqlx::query(
                "INSERT INTO liveness_incidents (id, session_id, kind, cause, observed_at, last_seq, worker_id, ownership_epoch, \
                 process_incident_id, process_task_id, process_stalled_since_ms) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(session_id, process_incident_id) WHERE process_incident_id IS NOT NULL DO UPDATE SET \
                   kind = excluded.kind, cause = excluded.cause, resolved_at = NULL, worker_id = excluded.worker_id, \
                   ownership_epoch = excluded.ownership_epoch WHERE resolved_at IS NOT NULL OR kind <> excluded.kind OR cause <> excluded.cause",
            )
            .bind(uuid::Uuid::now_v7().to_string())
            .bind(&s.id)
            .bind(&p.kind)
            .bind(&p.evidence)
            .bind(now)
            .bind(owner.last_seq)
            .bind(&s.worker_id)
            .bind(s.ownership_epoch)
            .bind(&p.incident_id)
            .bind(&p.task_id)
            .bind(p.stalled_since_ms)
            .execute(&mut *tx)
            .await?;
            changed |= upserted.rows_affected() != 0;
            let (id, previous, at, notified): (String, Option<String>, Option<i64>, bool) = sqlx::query_as(
                "SELECT id, process_last_recipient, process_last_issued_at, delivered FROM liveness_incidents \
                 WHERE session_id = ? AND process_incident_id = ?",
            )
            .bind(&s.id)
            .bind(&p.incident_id)
            .fetch_one(&mut *tx)
            .await?;
            if notified || at.is_some_and(|at| elapsed(now, at) < i64::from(escalate_seconds) * 1000) {
                continue;
            }
            let since = chrono::DateTime::from_timestamp_millis(p.stalled_since_ms)
                .map(|t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string())
                .unwrap_or_else(|| p.stalled_since_ms.to_string());
            let substitutions =
                [("child", s.id.as_str()), ("task", &p.task_id), ("kind", &p.kind), ("since", &since), ("evidence", &p.evidence)];
            if let Some(previous) = previous {
                // Traverse one durable edge per interval. A missing, hidden or
                // cross-realm ancestor must not receive the observation.
                let Some(last) = sqlx::query_as::<_, SessionRow>("SELECT * FROM sessions WHERE id = ? AND realm = ?")
                    .bind(&previous)
                    .bind(&owner.realm)
                    .fetch_optional(&mut *tx)
                    .await?
                else {
                    continue;
                };
                let text = c6_api::prompts::fill(templates["session.liveness_escalate"].as_str().unwrap_or_default(), &substitutions);
                if let Some(parent) = &last.parent_id {
                    let Some(parent) = sqlx::query_as::<_, SessionRow>(
                        "SELECT * FROM sessions WHERE id = ? AND realm = ? AND archived = 0 AND observed = 0",
                    )
                    .bind(parent)
                    .bind(&owner.realm)
                    .fetch_optional(&mut *tx)
                    .await?
                    else {
                        continue;
                    };
                    deliveries.insert(issue_process_wake(&mut tx, &parent, &id, ("", ""), "escalate", text, now).await?);
                } else {
                    sqlx::query("UPDATE liveness_incidents SET delivered = 1 WHERE id = ?").bind(&id).execute(&mut *tx).await?;
                    notes.push(crate::notify::Note {
                        event: "failed",
                        title: format!("Background process needs attention: {}", owner.title),
                        message: text,
                        priority: "high",
                        session_id: Some(owner.id.clone()),
                        labels: owner.all_labels(),
                        ..Default::default()
                    });
                }
            } else {
                // A stale episode stays reportable for escalation, but must
                // not end a newer registration on the same task.
                if matches!(p.kind.as_str(), "hung" | "budget") && (!e.report.waiting_on_background || p.wait_command_id.is_empty()) {
                    continue;
                }
                let text = c6_api::prompts::fill(templates[prompt].as_str().unwrap_or_default(), &substitutions);
                deliveries.insert(issue_process_wake(&mut tx, &owner, &id, (&p.task_id, &p.wait_command_id), &p.kind, text, now).await?);
            }
            changed = true;
        }
    }
    // Pin the same connection-scoped episode snapshot at commit, but never
    // hold this fence while waiting for a SQLite writer.
    let commit = st.registry.liveness_commit.lock().await;
    if st.shutdown.is_cancelled()
        || st.registry.connection_stamp(e.worker).live != Some(e.connection)
        || !st.liveness.evidence.lock().unwrap().get(&s.id).is_some_and(|latest| latest.generation == e.generation)
    {
        drop(commit);
        tx.rollback().await?;
        return Ok(());
    }
    tx.commit().await?;
    drop(commit);
    for worker in deliveries {
        st.registry.deliver(worker);
    }
    for note in notes {
        st.notifier.send(note);
    }
    if changed {
        st.registry.bump();
        st.attention.changed();
    }
    Ok(())
}

async fn issue_process_wake(
    tx: &mut sqlx::SqliteConnection,
    recipient: &SessionRow,
    id: &str,
    task: (&str, &str),
    status: &str,
    text: String,
    now: i64,
) -> anyhow::Result<WorkerId> {
    let command_id = format!("liveness:process:{id}:{}", recipient.id);
    let worker = crate::remote::queue_process_notice(tx, recipient, &command_id, task, status, text).await?;
    sqlx::query("UPDATE liveness_incidents SET process_last_recipient = ?, process_last_issued_at = ? WHERE id = ?")
        .bind(&recipient.id)
        .bind(now)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    Ok(worker)
}

async fn record_silence(st: &HeadState, s: &SessionRow, cause: &str, now: i64) -> anyhow::Result<()> {
    let id = uuid::Uuid::now_v7().to_string();
    let result = sqlx::query(
        "INSERT INTO liveness_incidents (id, session_id, kind, cause, observed_at, last_seq) \
         SELECT ?, ?, 'silence', ?, ?, ? WHERE NOT EXISTS \
         (SELECT 1 FROM liveness_incidents WHERE session_id = ? AND kind = 'silence' AND resolved_at IS NULL)",
    )
    .bind(&id)
    .bind(&s.id)
    .bind(cause)
    .bind(now)
    .bind(s.last_seq)
    .bind(&s.id)
    .execute(st.store.pool())
    .await?;
    if result.rows_affected() > 0 {
        st.registry.bump();
        st.attention.changed();
    }
    Ok(())
}

struct LossFence<'a> {
    worker: WorkerId,
    stamp: ConnectionStamp,
    evidence: Option<&'a Evidence>,
    progress: Option<Progress>,
}

async fn record_loss(st: &HeadState, s: &SessionRow, fence: LossFence<'_>, cause: &str, now: i64) -> anyhow::Result<()> {
    // The write transaction pins the owner and durable journal position until
    // commit. Stage the incident and its projections together before taking
    // the registry's narrow commit lock; never hold it while waiting for a
    // SQLite writer or delivering a report.
    let mut tx = st.store.pool().begin_with("BEGIN IMMEDIATE").await?;
    if fence.stamp.live.is_none() {
        // Installing may have been acknowledged after the sweep's snapshot.
        // Serialize the final check with that durable update before claiming
        // the disconnected worker is lost.
        let until: Option<i64> = sqlx::query_scalar(
            "SELECT CASE WHEN state IN ('installing', 'restarting') THEN updated_at + ? ELSE 0 END \
             FROM update_machines WHERE machine = ? ORDER BY updated_at DESC, rowid DESC LIMIT 1",
        )
        .bind(PLANNED_RESTART_MS)
        .bind(fence.worker.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        if until.is_some_and(|until| now < until) {
            tx.rollback().await?;
            return Ok(());
        }
    }
    // A same-millisecond local registration may have committed after the
    // report but not yet published its runtime generation. Wait for new evidence.
    let result = sqlx::query(
        "INSERT INTO liveness_incidents (id, session_id, kind, cause, observed_at, last_seq, worker_id, ownership_epoch, reconnect_pending) \
         SELECT ?, id, 'lost', ?, ?, last_seq, worker_id, ownership_epoch, ? FROM sessions \
         WHERE id = ? AND worker_id = ? AND ownership_epoch = ? AND last_seq = ? AND archived = 0 AND observed = 0 \
         AND (?9 IS NULL OR NOT EXISTS (SELECT 1 FROM remote_delegations d WHERE d.child_id = sessions.id \
         AND d.parent_id = sessions.parent_id AND d.state = 'waiting' AND d.command_id LIKE 'subagent:local-wait:delegation:%' AND d.created_at >= ?9)) \
         AND NOT EXISTS (SELECT 1 FROM liveness_incidents WHERE session_id = sessions.id AND kind = 'lost' AND resolved_at IS NULL)",
    )
    .bind(uuid::Uuid::now_v7().to_string())
    .bind(cause)
    .bind(now)
    .bind(fence.stamp.live.is_none())
    .bind(&s.id)
    .bind(&s.worker_id)
    .bind(s.ownership_epoch)
    .bind(s.last_seq)
    .bind(fence.evidence.map(|e| e.received))
    .execute(&mut *tx)
    .await?;
    if result.rows_affected() == 0 {
        tx.rollback().await?;
        return Ok(());
    }
    // An affirmative death can close the projection without inventing a
    // worker sequence. Do not transition a goal if no running row was closed.
    let mut goal_changed = false;
    if cause.starts_with("session actor stopped:") || cause.starts_with("turn marked running") || cause == "held process exited" {
        let closed = sqlx::query(
            "UPDATE sessions SET status = 'idle', error = ?, end_reason = 'error', turn_ended_at = ? WHERE id = ? AND status = 'running'",
        )
        .bind(cause)
        .bind(now)
        .bind(&s.id)
        .execute(&mut *tx)
        .await?;
        if closed.rows_affected() != 0 {
            goal_changed =
                sqlx::query("UPDATE goals SET state = 'needs_you', why = ?, updated_at = ? WHERE session_id = ? AND state = 'active'")
                    .bind(cause)
                    .bind(now)
                    .bind(&s.id)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected()
                    != 0;
        }
    }
    let commit = st.registry.liveness_commit.lock().await;
    let evidence_current = fence.evidence.is_none_or(|selected| {
        selected.fresh_after(fence.progress)
            && st.liveness.evidence.lock().unwrap().get(&s.id).is_some_and(|latest| latest.generation == selected.generation)
    });
    if st.shutdown.is_cancelled()
        || st.registry.connection_stamp(fence.worker) != fence.stamp
        || !evidence_current
        || st.liveness.progress.lock().unwrap().get(&s.id).copied() != fence.progress
    {
        drop(commit);
        tx.rollback().await?;
        return Ok(());
    }
    tx.commit().await?;
    drop(commit);
    if goal_changed {
        crate::goals::liveness_lost(st, s, cause);
    }
    st.registry.bump();
    st.attention.changed();
    Ok(())
}

async fn deliver(st: &HeadState, s: &SessionRow, id: &str, kind: &str, cause: &str) -> anyhow::Result<()> {
    if kind == "silence" {
        crate::remote::silence_notice(st, s, id, cause).await?;
    } else {
        crate::remote::liveness_notice(st, s, id, cause).await?;
        // Always inform the user as well: notice guards or an offline parent
        // must not turn the failure into another invisible wait.
        let template = crate::prompts::get(st, "session.liveness_notification", &s.realm).await;
        let message = c6_api::prompts::fill(&template, &[("child", &s.id), ("reason", cause)]);
        st.notifier.send(crate::notify::Note {
            event: "failed",
            title: format!("Session lost: {}", s.title),
            message,
            priority: "high",
            session_id: Some(s.id.clone()),
            labels: s.all_labels(),
            ..Default::default()
        });
    }
    sqlx::query("UPDATE liveness_incidents SET delivered = 1 WHERE id = ?").bind(id).execute(st.store.pool()).await?;
    Ok(())
}

pub(crate) async fn is_lost(st: &HeadState, id: &str) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM active_liveness_losses WHERE session_id = ?)")
        .bind(id)
        .fetch_one(st.store.pool())
        .await?)
}

async fn background_sessions(st: &HeadState, ancestors: bool) -> anyhow::Result<Vec<SessionRow>> {
    // Keep an idle intermediate only while it connects a live descendant
    // to the tree sweep. Standalone dormant children aren't materialized.
    // Include freshly reported process owners even before they have an
    // open incident in SQLite, including orphaned tasks no longer tracked there.
    let process_owners = {
        let book = st.liveness.evidence.lock().unwrap();
        book.iter()
            .filter(|(_, e)| {
                e.report.process_incidents.iter().any(|p| process_prompt(p).is_some())
                    && st.registry.connection_stamp(e.worker).live == Some(e.connection)
            })
            .map(|(id, e)| (id.clone(), e.worker.to_string(), e.report.ownership_epoch as i64))
            .collect::<Vec<_>>()
    };
    Ok(sqlx::query_as(concat!(
        "WITH RECURSIVE active(id, parent_id) AS (\
            SELECT s.id, s.parent_id FROM sessions s WHERE s.archived = 0 AND s.observed = 0 AND (",
        crate::sessions::background_session_sql!(),
        " OR s.id IN (SELECT r.id FROM json_each(?) j JOIN sessions r ON r.id = json_extract(j.value, '$[0]') \
                     AND r.worker_id = json_extract(j.value, '$[1]') AND r.ownership_epoch = json_extract(j.value, '$[2]')) \
          OR EXISTS (SELECT 1 FROM liveness_incidents i WHERE i.session_id = s.id \
                    AND i.process_incident_id IS NOT NULL AND i.resolved_at IS NULL))\
         UNION SELECT p.id, p.parent_id FROM active a JOIN sessions p ON p.id = a.parent_id \
           WHERE ? AND p.archived = 0 AND p.observed = 0\
         ) SELECT s.* FROM active a JOIN sessions s ON s.id = a.id",
    ))
    .bind(serde_json::to_string(&process_owners)?)
    .bind(ancestors)
    .fetch_all(st.store.pool())
    .await?)
}

/// Read-only, realm-filterable evidence and retained incident history.
pub async fn snapshot(st: &HeadState) -> anyhow::Result<Value> {
    let idle = crate::idle_metrics::metrics(st, None).await?;
    let rows = sqlx::query(
        "SELECT i.*, s.realm, s.title FROM liveness_incidents i JOIN sessions s ON s.id = i.session_id ORDER BY observed_at DESC LIMIT 200",
    )
    .fetch_all(st.store.pool())
    .await?;
    let incidents: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.get::<String,_>("id"), "session_id": r.get::<String,_>("session_id"), "realm": r.get::<String,_>("realm"),
                "title": r.get::<String,_>("title"), "kind": r.get::<String,_>("kind"), "cause": r.get::<String,_>("cause"),
                "observed_at": r.get::<i64,_>("observed_at"), "resolved_at": r.get::<Option<i64>,_>("resolved_at"),
                "process_incident_id": r.get::<Option<String>,_>("process_incident_id"),
                "task_id": r.get::<Option<String>,_>("process_task_id"),
                "stalled_since_ms": r.get::<Option<i64>,_>("process_stalled_since_ms"),
                "last_issued_at": r.get::<Option<i64>,_>("process_last_issued_at"),
                "user_notification_issued": r.get::<Option<String>,_>("process_incident_id").map(|_| r.get::<bool,_>("delivered")),
            })
        })
        .collect();
    let sessions = background_sessions(st, false).await?;
    let book = st.liveness.evidence.lock().unwrap();
    let evidence: Vec<Value> = sessions.iter().map(|s| {
        let worker = s.worker_id.parse::<WorkerId>().ok();
        let connection = worker.and_then(|w| st.registry.get(w));
        let e = book.get(&s.id).filter(|e| Some(e.worker) == worker
            && e.report.ownership_epoch as i64 == s.ownership_epoch
            && connection.as_ref().is_some_and(|c| c.conn_id == e.connection));
        json!({
            "session_id": s.id, "realm": s.realm, "worker_id": s.worker_id, "connected": connection.is_some(),
            "turn_status": s.status, "last_activity_at": s.updated_at, "received_at": e.map(|e| e.received),
            "actor_state": e.map(|e| SessionActorState::try_from(e.report.actor_state).unwrap_or(SessionActorState::Unspecified).as_str_name())
                .unwrap_or("SESSION_ACTOR_STATE_UNSPECIFIED"),
            "reason": e.map(|e| e.report.reason.as_str()).unwrap_or("no current worker evidence"),
            "activity_kind": e.map_or(0, |e| e.report.activity_kind), "held_process": e.map_or(0, |e| e.report.held_process),
            "running_background_tasks": e.map_or(0, |e| e.report.running_background_tasks),
            "running_background_processes": e.map_or(0, |e| e.report.running_background_processes),
            "non_stalled_background_processes": e.and_then(|e| e.report.non_stalled_background_processes),
            "process_incidents": e.map(|e| e.report.process_incidents.iter().map(|p| json!({
                "task_id": p.task_id, "incident_id": p.incident_id, "kind": p.kind,
                "stalled_since_ms": p.stalled_since_ms, "evidence": p.evidence,
            })).collect::<Vec<_>>()).unwrap_or_default(),
            "waiting_on_subagents": e.is_some_and(|e| e.report.waiting_on_subagents),
            "waiting_on_background": e.is_some_and(|e| e.report.waiting_on_background),
            "waiting_on": e.map(|e| e.report.waiting_on.as_str()).unwrap_or(""),
            "keep_warm_next_ms": e.and_then(|e| (e.report.keep_warm_next_ms > 0).then_some(e.report.keep_warm_next_ms)),
        })
    }).collect();
    Ok(json!({"incidents": incidents, "sessions": evidence, "idle": idle, "worker_journals": st.registry.journal_snapshot()}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stalled_process_and_its_wait_do_not_mask_tree_silence() {
        let mut r = c6_proto::SessionLiveness {
            actor_state: SessionActorState::Running as i32,
            activity_kind: SessionActivityKind::Tool as i32,
            running_background_processes: 1,
            waiting_on_background: true,
            ..Default::default()
        };
        assert!(exempts_tree_silence(&r), "missing new health retains the previous process exemption");
        r.non_stalled_background_processes = Some(0);
        assert!(!exempts_tree_silence(&r), "a tool waiting on the stalled process does not certify work");
        r.non_stalled_background_processes = Some(1);
        assert!(exempts_tree_silence(&r), "another non-stalled process still certifies work");
        r.non_stalled_background_processes = Some(0);
        r.waiting_on_background = false;
        assert!(exempts_tree_silence(&r), "an unrelated live tool still certifies work");
    }

    #[tokio::test]
    async fn a_process_episode_wakes_once_per_hop_at_durable_intervals() {
        use prost::Message;

        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let _sweep = st.liveness.sweep.lock().await;
        let worker = WorkerId::new();
        sqlx::query("UPDATE sessions SET worker_id = ? WHERE id = 'session'")
            .bind(worker.to_string())
            .execute(st.store.pool())
            .await
            .unwrap();
        for (id, parent) in [("middle", "session"), ("owner", "middle")] {
            sqlx::query(
                "INSERT INTO sessions (id, worker_id, title, cwd, connection_id, model, status, created_at, updated_at, realm, \
                 parent_id, parent_call_id, root_id) SELECT ?, worker_id, ?, cwd, connection_id, model, 'idle', 1, 1, realm, ?, \
                 'call', id FROM sessions WHERE id = 'session'",
            )
            .bind(id)
            .bind(id)
            .bind(parent)
            .execute(st.store.pool())
            .await
            .unwrap();
        }
        let (tx, _rx) = crate::registry::HeadTx::new();
        let live = st.registry.attach(worker, 1, tx, vec![], "worker").await;
        let health = |episode, supported| SessionLivenessReport {
            sessions: vec![c6_proto::SessionLiveness {
                session_id: "owner".into(),
                actor_state: SessionActorState::Idle as i32,
                non_stalled_background_processes: if supported { Some(0) } else { None },
                process_incidents: if episode {
                    vec![c6_proto::ProcessLivenessIncident {
                        task_id: "background-1".into(),
                        incident_id: "episode-1".into(),
                        kind: "deadlock".into(),
                        stalled_since_ms: 8000,
                        evidence: "process still exists; no progress".into(),
                        ..Default::default()
                    }]
                } else {
                    Vec::new()
                },
                ..Default::default()
            }],
            ..Default::default()
        };
        let owner = st.store.session("owner").await.unwrap().unwrap();
        let reconcile = |now| {
            let e = st.liveness.evidence.lock().unwrap()["owner"].clone();
            let owner = &owner;
            async move { reconcile_processes(st, owner, &e, 900, now).await.unwrap() }
        };
        let commands = || async {
            sqlx::query_as::<_, (String, Vec<u8>)>(
                "SELECT session_id, data FROM commands WHERE id LIKE 'liveness:process:%' ORDER BY rowid",
            )
            .fetch_all(st.store.pool())
            .await
            .unwrap()
        };
        let issued = || async {
            sqlx::query_as::<_, (Option<String>, Option<i64>, bool, Option<i64>)>(
                "SELECT process_last_recipient, process_last_issued_at, delivered, resolved_at FROM liveness_incidents \
                 WHERE process_incident_id = 'episode-1'",
            )
            .fetch_one(st.store.pool())
            .await
            .unwrap()
        };
        report(st, worker, live.conn_id, health(true, true)).await;
        reconcile(10_000).await;
        reconcile(909_999).await;
        assert_eq!(commands().await.len(), 1);
        assert_eq!(issued().await, (Some("owner".into()), Some(10_000), false, None));
        progress(st, "owner").await;
        reconcile(1_000_000).await;
        assert_eq!(issued().await, (Some("middle".into()), Some(1_000_000), false, None));
        reconcile(1_899_999).await;
        assert_eq!(commands().await.len(), 2, "a late issue starts a new full interval");
        reconcile(1_900_000).await;
        reconcile(2_799_999).await;
        assert_eq!(issued().await, (Some("session".into()), Some(1_900_000), false, None));
        reconcile(2_800_000).await;
        reconcile(2_800_001).await;
        assert_eq!(issued().await, (Some("session".into()), Some(1_900_000), true, None));
        let queued = commands().await;
        assert_eq!(queued.iter().map(|(s, _)| s.as_str()).collect::<Vec<_>>(), ["owner", "middle", "session"]);
        for (i, (_, data)) in queued.iter().enumerate() {
            let cmd = c6_proto::SessionCommand::decode(data.as_slice()).unwrap();
            let Some(c6_proto::session_command::Kind::DelegationEnded(ended)) = cmd.kind else { panic!("not a notice") };
            assert!(ended.wake && ended.call_id.is_empty());
            assert_eq!(ended.child_session_id, cmd.command_id, "synthetic non-group source");
            let notice = ended.task_notice.unwrap();
            assert_eq!(notice.kind, "liveness");
            assert_eq!(notice.status, if i == 0 { "deadlock" } else { "escalate" });
            assert_eq!(notice.task_id, if i == 0 { "background-1" } else { "" });
        }
        assert_eq!(snapshot(st).await.unwrap()["incidents"][0]["task_id"], "background-1");
        report(st, worker, live.conn_id, health(false, false)).await;
        reconcile(2_800_002).await;
        assert_eq!(issued().await.3, None, "a legacy report cannot clear known process health");
        report(st, worker, live.conn_id, health(false, true)).await;
        reconcile(2_800_003).await;
        assert_eq!(issued().await.3, Some(2_800_003));
    }

    #[tokio::test]
    async fn process_wakes_use_kind_specific_prompts_and_include_a_dormant_orphan_owner() {
        use prost::Message;

        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let _sweep = st.liveness.sweep.lock().await;
        let worker = WorkerId::new();
        sqlx::query(
            "INSERT INTO sessions (id, worker_id, title, cwd, connection_id, model, status, created_at, updated_at, realm, \
             parent_id, parent_call_id, root_id, end_reason) \
             SELECT 'owner', ?, 'owner', cwd, connection_id, model, 'idle', 1, 1, realm, id, 'call', id, 'completed' \
             FROM sessions WHERE id = 'session'",
        )
        .bind(worker.to_string())
        .execute(st.store.pool())
        .await
        .unwrap();
        assert!(!background_sessions(st, false).await.unwrap().iter().any(|s| s.id == "owner"));

        let (tx, _rx) = crate::registry::HeadTx::new();
        let live = st.registry.attach(worker, 1, tx, vec![], "worker").await;
        let owner = st.store.session("owner").await.unwrap().unwrap();
        let episodes = [
            ("orphan", false, 1, "An orphaned process was detected"),
            ("hung", false, 0, "appears hung"),
            ("hung", true, 1, "appears hung"),
            ("budget", false, 0, "exceeded its time budget"),
            ("budget", true, 1, "exceeded its time budget"),
            ("stall", false, 1, "has shown no progress"),
        ];
        let mut total = 0;
        for (kind, waiting, wakes, expected) in episodes {
            report(
                st,
                worker,
                live.conn_id,
                SessionLivenessReport {
                    sessions: vec![c6_proto::SessionLiveness {
                        session_id: owner.id.clone(),
                        waiting_on_background: waiting,
                        non_stalled_background_processes: Some(0),
                        process_incidents: vec![c6_proto::ProcessLivenessIncident {
                            incident_id: kind.into(),
                            task_id: "background-1".into(),
                            kind: kind.into(),
                            stalled_since_ms: 8000,
                            evidence: "worker evidence".into(),
                            wait_command_id: if waiting { "wait-command".into() } else { String::new() },
                        }],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )
            .await;
            assert!(background_sessions(st, true).await.unwrap().iter().any(|s| s.id == "owner"));
            let projection = snapshot(st).await.unwrap();
            let health = projection["sessions"].as_array().unwrap().iter().find(|row| row["session_id"] == "owner").unwrap();
            assert_eq!(health["process_incidents"][0]["kind"], kind);
            let e = st.liveness.evidence.lock().unwrap()["owner"].clone();
            reconcile_processes(st, &owner, &e, 900, 10_000).await.unwrap();

            let queued: Vec<Vec<u8>> = sqlx::query_scalar("SELECT data FROM commands WHERE id LIKE 'liveness:process:%' ORDER BY rowid")
                .fetch_all(st.store.pool())
                .await
                .unwrap();
            total += wakes;
            assert_eq!(queued.len(), total);
            if wakes != 0 {
                let command = c6_proto::SessionCommand::decode(queued.last().unwrap().as_slice()).unwrap();
                let Some(c6_proto::session_command::Kind::DelegationEnded(ended)) = command.kind else { panic!("expected a notice") };
                assert!(ended.wake);
                assert!(ended.report.contains(expected) && ended.report.contains("worker evidence"));
                let notice = ended.task_notice.unwrap();
                assert_eq!(notice.status, kind);
                assert_eq!(notice.task_id, "background-1");
            }
        }
    }

    #[tokio::test]
    async fn a_full_report_withdraws_only_its_own_missing_evidence() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let _sweep = st.liveness.sweep.lock().await;
        let worker = WorkerId::new();
        let other = WorkerId::new();
        let (tx, _rx) = crate::registry::HeadTx::new();
        let old = st.registry.attach(worker, 1, tx, vec![], "worker").await;
        let (tx, _rx) = crate::registry::HeadTx::new();
        let other_live = st.registry.attach(other, 1, tx, vec![], "worker").await;
        let full = |sessions: &[(&str, u64)]| SessionLivenessReport {
            sessions: sessions
                .iter()
                .map(|(id, epoch)| c6_proto::SessionLiveness { session_id: (*id).into(), ownership_epoch: *epoch, ..Default::default() })
                .collect(),
            ..Default::default()
        };
        report(st, worker, old.conn_id, full(&[("retired", 0), ("moved", 0), ("old-connection", 0)])).await;
        report(st, other, other_live.conn_id, full(&[("moved", 1)])).await;
        // Progress can arrive before a report that includes the newly active actor.
        progress(st, "retired").await;
        report(st, worker, old.conn_id, full(&[("old-connection", 0)])).await;
        {
            let evidence = st.liveness.evidence.lock().unwrap();
            assert!(!evidence.contains_key("retired"));
            assert_eq!(evidence["moved"].worker, other);
            assert_eq!(evidence["moved"].report.ownership_epoch, 1);
            assert_eq!(evidence["old-connection"].connection, old.conn_id);
        }
        assert!(st.liveness.progress.lock().unwrap().contains_key("retired"));

        let (tx, _rx) = crate::registry::HeadTx::new();
        let current = st.registry.attach(worker, 2, tx, vec![], "worker").await;
        report(st, worker, current.conn_id, full(&[("current-connection", 0)])).await;
        report(st, worker, old.conn_id, full(&[])).await;
        assert!(
            st.liveness.evidence.lock().unwrap().contains_key("old-connection"),
            "a replacement report cannot prune another connection"
        );
        forget_connection(st, worker, old.conn_id).await;
        let evidence = st.liveness.evidence.lock().unwrap();
        assert!(!evidence.contains_key("old-connection"));
        assert_eq!(evidence["current-connection"].connection, current.conn_id);
        assert_eq!(evidence["moved"].worker, other);
    }

    #[tokio::test]
    async fn dormant_children_are_not_evidence_rows_but_can_link_a_running_descendant() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        for (id, parent, status) in [("dormant", "session", "idle"), ("link", "session", "idle"), ("running", "link", "running")] {
            sqlx::query(
                "INSERT INTO sessions (id, worker_id, title, cwd, connection_id, model, status, created_at, updated_at, \
                 realm, parent_id, parent_call_id, root_id, end_reason) \
                 SELECT ?, worker_id, ?, cwd, connection_id, model, ?, 1, 1, realm, ?, 'call', id, 'completed' \
                 FROM sessions WHERE id = 'session'",
            )
            .bind(id)
            .bind(id)
            .bind(status)
            .bind(parent)
            .execute(st.store.pool())
            .await
            .unwrap();
        }
        for (ancestors, expected) in [(false, vec!["running"]), (true, vec!["link", "running"])] {
            let mut children: Vec<_> = background_sessions(st, ancestors)
                .await
                .unwrap()
                .into_iter()
                .filter(|s| s.parent_call_id.is_some())
                .map(|s| s.id)
                .collect();
            children.sort();
            assert_eq!(children, expected);
        }
    }

    #[tokio::test]
    async fn api_waits_use_only_current_connection_owner_and_progress() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let _sweep = st.liveness.sweep.lock().await;
        let worker = WorkerId::new();
        sqlx::query("UPDATE sessions SET worker_id = ?, ownership_epoch = 3 WHERE id = 'session'")
            .bind(worker.to_string())
            .execute(st.store.pool())
            .await
            .unwrap();
        let (tx, _rx) = crate::registry::HeadTx::new();
        let live = st.registry.attach(worker, 1, tx, vec![], "worker").await;
        let health = |epoch, next| SessionLivenessReport {
            sessions: vec![c6_proto::SessionLiveness {
                session_id: "session".into(),
                ownership_epoch: epoch,
                waiting_on: "background".into(),
                keep_warm_next_ms: next,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut rows = vec![crate::convert::session(&st.store.session("session").await.unwrap().unwrap(), None)];
        report(st, worker, live.conn_id, health(3, 123_000)).await;
        crate::api::project_session_health(st, &mut rows).await.unwrap();
        assert_eq!(rows[0].waiting_on, "background");
        assert_eq!(rows[0].keep_warm_next_ms, Some(123_000));

        progress(st, "session").await;
        hydrate_sessions(st, &mut rows).await.unwrap();
        assert!(rows[0].waiting_on.is_empty(), "progress invalidates the previous actor report");
        assert_eq!(rows[0].keep_warm_next_ms, None);
        report(st, worker, live.conn_id, health(3, 0)).await;
        hydrate_sessions(st, &mut rows).await.unwrap();
        assert_eq!(rows[0].waiting_on, "background");
        assert_eq!(rows[0].keep_warm_next_ms, None, "zero is not a scheduled warm-up");

        report(st, worker, live.conn_id, health(2, 123_000)).await;
        hydrate_sessions(st, &mut rows).await.unwrap();
        assert!(rows[0].waiting_on.is_empty(), "an old owner cannot certify a wait");
        report(st, worker, live.conn_id, health(3, 123_000)).await;
        sqlx::query("UPDATE sessions SET ownership_epoch = 4 WHERE id = 'session'").execute(st.store.pool()).await.unwrap();
        hydrate_sessions(st, &mut rows).await.unwrap();
        assert_eq!(rows[0].keep_warm_next_ms, None, "ownership transfer invalidates the old deadline");
        sqlx::query("UPDATE sessions SET ownership_epoch = 3 WHERE id = 'session'").execute(st.store.pool()).await.unwrap();

        let (tx, _rx) = crate::registry::HeadTx::new();
        let replacement = st.registry.attach(worker, 1, tx, vec![], "worker").await;
        hydrate_sessions(st, &mut rows).await.unwrap();
        assert!(rows[0].waiting_on.is_empty(), "reconnection invalidates previous connection evidence");
        report(st, worker, live.conn_id, health(3, 123_000)).await;
        hydrate_sessions(st, &mut rows).await.unwrap();
        assert_eq!(rows[0].keep_warm_next_ms, None, "superseded connections cannot update evidence");
        report(st, worker, replacement.conn_id, health(3, 456_000)).await;
        hydrate_sessions(st, &mut rows).await.unwrap();
        assert_eq!(rows[0].keep_warm_next_ms, Some(456_000));
        drop(replacement);
        hydrate_sessions(st, &mut rows).await.unwrap();
        assert_eq!(rows[0].keep_warm_next_ms, None, "disconnect clears the projected schedule");
    }

    #[tokio::test]
    async fn disk_wait_is_not_terminal_even_after_recovery_deadline_or_held_process_exit() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let sweep = st.liveness.sweep.lock().await;
        let worker = WorkerId::new();
        sqlx::query("UPDATE sessions SET worker_id = ?, status = 'running', created_at = 0, updated_at = 0 WHERE id = 'session'")
            .bind(worker.to_string())
            .execute(st.store.pool())
            .await
            .unwrap();
        let (tx, _rx) = crate::registry::HeadTx::new();
        let live = st.registry.attach(worker, 1, tx, vec![], "worker").await;
        report(
            st,
            worker,
            live.conn_id,
            SessionLivenessReport {
                sessions: vec![SessionLiveness {
                    session_id: "session".into(),
                    actor_state: SessionActorState::WaitingForDisk as i32,
                    held_process: HeldProcessState::Exited as i32,
                    reason: "waiting for disk space".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .await;
        drop(sweep);
        sweep_at(st, now_ms() + 7 * 86400 * 1000).await.unwrap();
        assert!(!is_lost(st, "session").await.unwrap());
        assert_eq!(st.store.session("session").await.unwrap().unwrap().status, "running");
    }

    #[tokio::test]
    async fn head_startup_waits_for_old_workers_but_a_dead_worker_eventually_is_lost() {
        for planned in [false, true] {
            let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
            let st = &head.state;
            let setup = st.liveness.sweep.lock().await;
            let worker = WorkerId::new();
            sqlx::query("UPDATE sessions SET worker_id = ?, status = 'running' WHERE id = 'session'")
                .bind(worker.to_string())
                .execute(st.store.pool())
                .await
                .unwrap();
            let now = st.liveness.started.0 + 600_000;
            if planned {
                st.store.set_setting(HEAD_RESTART_UNTIL, &(now + PLANNED_RESTART_MS).to_string()).await.unwrap();
            }
            drop(setup);
            sweep_since(st, now, now + 90_000).await.unwrap();
            sweep_since(st, now, now + 179_999).await.unwrap();
            assert!(!is_lost(st, "session").await.unwrap(), "old worker may still be reconnecting after head restart");
            if planned {
                sweep_since(st, now, now + 180_000).await.unwrap();
                assert!(!is_lost(st, "session").await.unwrap(), "planned installer gets the persisted longer grace");
            }
            let budget = if planned { PLANNED_RESTART_MS } else { 180_000 };
            sweep_since(st, now, now + budget).await.unwrap();
            assert!(is_lost(st, "session").await.unwrap(), "restart expectation is bounded, not proof of life");
            let restart = now + budget + 1;
            sweep_since(st, restart, restart + 200_000).await.unwrap();
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM liveness_incidents WHERE session_id = 'session' AND kind = 'lost'")
                .fetch_one(st.store.pool())
                .await
                .unwrap();
            assert_eq!(count, 1, "another restart must not duplicate an open loss");
        }
    }

    #[tokio::test]
    async fn workers_reattaching_after_ninety_seconds_of_head_startup_have_no_incidents() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let workers = [WorkerId::new(), WorkerId::new()];
        for (id, worker) in ["first", "second"].into_iter().zip(workers) {
            sqlx::query(
                "INSERT INTO sessions (id, worker_id, title, cwd, connection_id, model, status, created_at, updated_at) \
                 VALUES (?, ?, '', '', '', '', 'running', 0, 0)",
            )
            .bind(id)
            .bind(worker.to_string())
            .execute(st.store.pool())
            .await
            .unwrap();
        }
        let start = st.liveness.started.0 + 600_000;
        sweep_since(st, start, start + 90_000).await.unwrap();
        let mut connections = Vec::new();
        for worker in workers {
            let (tx, rx) = crate::registry::HeadTx::new();
            connections.push((st.registry.attach(worker, start + 90_000, tx, vec![], "worker").await, rx));
        }
        sweep_since(st, start, start + 200_000).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM liveness_incidents WHERE session_id IN ('first', 'second')")
            .fetch_one(st.store.pool())
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn planned_worker_install_gets_bounded_grace_not_an_immediate_lost_report() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let setup = st.liveness.sweep.lock().await;
        let worker = WorkerId::new();
        sqlx::query("UPDATE sessions SET worker_id = ?, status = 'running' WHERE id = 'session'")
            .bind(worker.to_string())
            .execute(st.store.pool())
            .await
            .unwrap();
        let now = now_ms();
        let (tx, _rx) = crate::registry::HeadTx::new();
        let live = st.registry.attach(worker, now, tx, vec![], "worker").await;
        drop(live);
        sqlx::query("INSERT INTO update_machines (machine, version, state, started_at, updated_at) VALUES (?, 'test', 'installing', ?, ?)")
            .bind(worker.to_string())
            .bind(now)
            .bind(now)
            .execute(st.store.pool())
            .await
            .unwrap();
        drop(setup);
        sweep_at(st, now).await.unwrap();
        sweep_at(st, now + 200_000).await.unwrap();
        assert!(!is_lost(st, "session").await.unwrap());
        sweep_at(st, now + PLANNED_RESTART_MS + 1).await.unwrap();
        assert!(is_lost(st, "session").await.unwrap(), "an installer that never returns must not hide a dead worker");
    }
    use c6_proto::SessionLiveness;
    use prost::Message;

    #[tokio::test]
    async fn delivered_continuation_and_self_woken_reports_clear_tree_pending() {
        use c6_proto::{SessionEvent, SubagentReported, UserMessage, session_event::Kind};

        for self_woken in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let head = crate::start(crate::HeadConfig {
                data_dir: dir.path().to_owned(),
                bind: vec!["127.0.0.1".parse().unwrap()],
                ui_port: 0,
                worker_port: 0,
                auth: false,
                ..Default::default()
            })
            .await
            .unwrap();
            let st = &head.state;
            let sweep = st.liveness.sweep.lock().await;
            let worker = WorkerId::new();
            for (id, parent) in [("parent", None), ("child", Some("parent"))] {
                sqlx::query("INSERT INTO sessions (id, worker_id, title, cwd, connection_id, model, status, created_at, updated_at, parent_id, parent_call_id) VALUES (?, ?, ?, '', '', '', 'idle', 0, 0, ?, ?)")
                    .bind(id).bind(worker.to_string()).bind(id).bind(parent).bind(parent.map(|_| "call"))
                    .execute(st.store.pool()).await.unwrap();
            }
            let event = |seq, kind| SessionEvent { seq, ts_ms: 0, kind: Some(kind) };
            let waiting = |input: &str| {
                Kind::SubagentReported(SubagentReported {
                    command_id: format!("subagent:local-wait:{input}"),
                    child_session_id: "child".into(),
                    call_id: "reused-call".into(),
                    status: "waiting".into(),
                })
            };
            let user = |input: &str| {
                Kind::User(UserMessage { command_id: input.into(), delegated_by: "reused-call".into(), ..Default::default() })
            };
            let ended =
                || Kind::TurnEnded(c6_proto::TurnEnded { turn: 1, reason: c6_proto::TurnEndReason::Completed as i32, failure: None });
            let input = "delegation:continued:bg78";
            st.store.ingest(worker, "parent", &[event(1, waiting(input))]).await.unwrap();
            st.store
                .ingest(
                    worker,
                    "child",
                    &[
                        event(
                            1,
                            Kind::SubagentReported(SubagentReported {
                                command_id: "subagent:local:child:tracking".into(),
                                ..Default::default()
                            }),
                        ),
                        event(2, user(input)),
                    ],
                )
                .await
                .unwrap();
            if self_woken {
                st.store
                    .ingest(
                        worker,
                        "child",
                        &[
                            event(
                                3,
                                Kind::BackgroundTask(c6_proto::BackgroundTask {
                                    task_id: "own-shell".into(),
                                    kind: "command".into(),
                                    state: "started".into(),
                                    notify: true,
                                    ..Default::default()
                                }),
                            ),
                            event(4, ended()),
                        ],
                    )
                    .await
                    .unwrap();
            } else {
                st.store.ingest(worker, "child", &[event(3, ended())]).await.unwrap();
            }
            assert_eq!(st.store.waiting_delegations("child").await.unwrap().len(), 1, "turn end is not report delivery");
            let (end_seq, receipt_seq) = if self_woken {
                st.store
                    .ingest(
                        worker,
                        "child",
                        &[
                            event(
                                5,
                                Kind::BackgroundTask(c6_proto::BackgroundTask {
                                    task_id: "own-shell".into(),
                                    kind: "command".into(),
                                    state: "finished".into(),
                                    notify: true,
                                    ..Default::default()
                                }),
                            ),
                            event(6, Kind::User(UserMessage { command: "task-notification".into(), ..Default::default() })),
                            event(7, ended()),
                        ],
                    )
                    .await
                    .unwrap();
                assert_eq!(st.store.waiting_delegations("child").await.unwrap().len(), 1, "even quiescence waits for delivery");
                // The task notification starts an independent idle interval.
                // Its later report must not implicitly acknowledge the earlier
                // interval that owned the delegation.
                (4, 8)
            } else {
                (3, 4)
            };
            let report_id = format!("subagent:local:child:{end_seq}");
            st.store
                .ingest(
                    worker,
                    "parent",
                    &[event(2, Kind::NoticeQueued(c6_proto::NoticeQueued { command_id: report_id.clone(), ..Default::default() }))],
                )
                .await
                .unwrap();
            st.store
                .ingest(
                    worker,
                    "child",
                    &[event(
                        receipt_seq,
                        Kind::SubagentReported(SubagentReported {
                            command_id: report_id,
                            child_session_id: "child".into(),
                            status: "completed".into(),
                            ..Default::default()
                        }),
                    )],
                )
                .await
                .unwrap();
            assert!(
                st.store.waiting_delegations("child").await.unwrap().is_empty(),
                "delivered report retires the consumed input (self_woken={self_woken})"
            );
            if self_woken {
                st.store
                    .ingest(
                        worker,
                        "child",
                        &[event(
                            9,
                            Kind::SubagentReported(SubagentReported {
                                command_id: "subagent:local:child:7".into(),
                                child_session_id: "child".into(),
                                status: "completed".into(),
                                ..Default::default()
                            }),
                        )],
                    )
                    .await
                    .unwrap();
                assert!(st.store.waiting_delegations("child").await.unwrap().is_empty());
            }
            // A later call can reuse the tool id without being settled by the old receipt.
            let next = "delegation:next:bg79";
            st.store.ingest(worker, "parent", &[event(3, waiting(next))]).await.unwrap();
            assert_eq!(st.store.waiting_delegations("child").await.unwrap().len(), 1);
            st.store.delegation_reported(&format!("subagent:local-wait:{next}")).await.unwrap();
            sqlx::query("UPDATE sessions SET updated_at = 0").execute(st.store.pool()).await.unwrap();
            drop(sweep);
            sweep_at(st, now_ms() + 3_600_000).await.unwrap();
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM liveness_incidents WHERE kind = 'silence'")
                .fetch_one(st.store.pool())
                .await
                .unwrap();
            assert_eq!(count, 0, "a delivered child is no longer a pending tree");
            head.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn tree_silence_waits_for_live_tools_and_background_processes() {
        for background in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let head = crate::start(crate::HeadConfig {
                data_dir: dir.path().to_owned(),
                bind: vec!["127.0.0.1".parse().unwrap()],
                ui_port: 0,
                worker_port: 0,
                auth: false,
                ..Default::default()
            })
            .await
            .unwrap();
            let st = &head.state;
            let sweep = st.liveness.sweep.lock().await;
            let worker = WorkerId::new();
            for (id, parent) in [("parent", None), ("child", Some("parent"))] {
                sqlx::query("INSERT INTO sessions (id, worker_id, title, cwd, connection_id, model, status, created_at, updated_at, parent_id, parent_call_id) VALUES (?, ?, ?, '', '', '', 'idle', 0, 0, ?, ?)")
                    .bind(id).bind(worker.to_string()).bind(id).bind(parent).bind(parent.map(|_| "call"))
                    .execute(st.store.pool()).await.unwrap();
            }
            st.store.add_remote_delegation("input", "child", "parent", "call").await.unwrap();
            let (tx, _rx) = crate::registry::HeadTx::new();
            let live = st.registry.attach(worker, 1, tx, vec![], "worker").await;
            let health = |alive| SessionLivenessReport {
                sessions: vec![
                    SessionLiveness {
                        session_id: "child".into(),
                        actor_state: if alive && !background { SessionActorState::Running } else { SessionActorState::Idle } as i32,
                        activity_kind: if alive && !background { SessionActivityKind::Tool } else { SessionActivityKind::Unspecified }
                            as i32,
                        running_background_tasks: u32::from(alive && background),
                        running_background_processes: u32::from(alive && background),
                        held_process: HeldProcessState::None as i32,
                        ..Default::default()
                    },
                    SessionLiveness {
                        // Waiting on the child is not itself a live process. This
                        // must not hide silence once the child's real work dies.
                        session_id: "parent".into(),
                        actor_state: if background { SessionActorState::Idle } else { SessionActorState::Running } as i32,
                        activity_kind: if background { SessionActivityKind::Unspecified } else { SessionActivityKind::Tool } as i32,
                        waiting_on_subagents: !background,
                        running_background_tasks: u32::from(background),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            };
            report(st, worker, live.conn_id, health(true)).await;
            let now = now_ms() + 3_600_000;
            drop(sweep);
            sweep_at(st, now).await.unwrap();
            let notices = || async {
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM liveness_incidents WHERE kind = 'silence' AND session_id = 'parent'")
                    .fetch_one(st.store.pool())
                    .await
                    .unwrap()
            };
            assert_eq!(notices().await, 0, "a live process is activity (background={background})");
            report(st, worker, live.conn_id, health(false)).await;
            sweep_at(st, now + 1).await.unwrap();
            assert_eq!(notices().await, 1, "a dead process cannot suppress tree silence");
            sweep_at(st, now + 2).await.unwrap();
            assert_eq!(notices().await, 1, "the notice is idempotent");
            drop(live);
            head.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn unavailable_parent_with_automatic_group_hold_needs_you_and_receives_child_loss() {
        let dir = tempfile::tempdir().unwrap();
        let head = crate::start(crate::HeadConfig {
            data_dir: dir.path().to_owned(),
            bind: vec!["127.0.0.1".parse().unwrap()],
            ui_port: 0,
            worker_port: 0,
            auth: false,
            ..Default::default()
        })
        .await
        .unwrap();
        let st = &head.state;
        let parent = WorkerId::new();
        let child = WorkerId::new();
        for (id, worker, owner, call) in [("parent", parent, None, None), ("child", child, Some("parent"), Some("call"))] {
            sqlx::query("INSERT INTO sessions (id, worker_id, title, cwd, connection_id, model, status, created_at, updated_at, parent_id, parent_call_id) \
                         VALUES (?, ?, ?, '', '', '', 'idle', 0, 0, ?, ?)")
                .bind(id).bind(worker.to_string()).bind(id).bind(owner).bind(call).execute(st.store.pool()).await.unwrap();
        }
        // Both processes were observed on this head, then genuinely vanished;
        // this is ordinary disconnect grace, not startup reattachment.
        for worker in [parent, child] {
            let (tx, _rx) = crate::registry::HeadTx::new();
            drop(st.registry.attach(worker, now_ms(), tx, vec![], "worker").await);
        }
        let now = now_ms();
        let notice = c6_proto::SessionEvent {
            seq: 1,
            ts_ms: now,
            kind: Some(c6_proto::session_event::Kind::NoticeQueued(c6_proto::NoticeQueued {
                command_id: "first-child".into(),
                wake: true,
                reason: "group audit: 1 of 2 finished; waiting for 1".into(),
                ..Default::default()
            })),
        };
        st.store.ingest(parent, "parent", &[notice]).await.unwrap();
        let wait = format!("{}call", crate::remote::LOCAL_WAIT_PREFIX);
        st.store.add_remote_delegation(&wait, "child", "parent", "call").await.unwrap();
        let work = || async { crate::work::session_live(st, "home", "parent").await.unwrap().state };
        assert_eq!(work().await, "running");
        sweep_at(st, now).await.unwrap();
        let grace = crate::sessions::subagent_limits(st, Some("home")).await.unwrap().liveness_worker_grace_seconds;
        sweep_at(st, now + (i64::from(grace) + 1) * 1000).await.unwrap();
        assert!(is_lost(st, "parent").await.unwrap(), "the notice is its only pending work");
        let parent_row = st.store.session("parent").await.unwrap().unwrap();
        let mut display = crate::convert::session(&parent_row, None);
        crate::api::project_session_health(st, std::slice::from_mut(&mut display)).await.unwrap();
        assert!(display.notices_proceeding && display.needs_you());
        assert_eq!(work().await, "needs_you");
        let attention = crate::attention::get(st, &crate::realms::Caller::in_realm("home")).await.unwrap();
        assert!(attention.waiting.iter().any(|r| r.key == "notice:parent" && r.title == "Session lost: needs you"));
        assert!(!attention.worth.iter().any(|r| r.session_id.as_deref() == Some("parent")));
        let rows = st.store.pending_commands(parent, 0).await.unwrap();
        let report = rows.iter().find(|r| r.id.starts_with("liveness:lost:child:")).unwrap();
        let command = c6_proto::decode_stored_command(&report.data).unwrap();
        let Some(c6_proto::session_command::Kind::DelegationEnded(ended)) = command.kind else { panic!("expected terminal report") };
        assert!(ended.wake);
        assert_eq!(ended.call_id, "call");
        assert_eq!(ended.task_notice.unwrap().status, "lost");
        assert!(st.store.waiting_delegations("child").await.unwrap().is_empty());
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn idle_loss_waits_for_replay_and_a_fresh_matching_journal_frontier() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let setup = st.liveness.sweep.lock().await;
        let worker = WorkerId::new();
        sqlx::query("UPDATE sessions SET worker_id = ?, status = 'running', last_seq = 4 WHERE id = 'session'")
            .bind(worker.to_string())
            .execute(st.store.pool())
            .await
            .unwrap();
        let (tx, _rx) = crate::registry::HeadTx::new();
        let live = st.registry.attach(worker, 1, tx, vec![], "worker").await;
        let health = |last_event_seq| SessionLivenessReport {
            sessions: vec![SessionLiveness {
                session_id: "session".into(),
                actor_state: SessionActorState::Idle as i32,
                last_event_seq,
                ..Default::default()
            }],
            ..Default::default()
        };
        let later = now_ms() + 60_000;
        // After restart the independent control lane can deliver the worker's
        // completed state while the ordered lane still has TurnEnded to replay.
        report(st, worker, live.conn_id, health(Some(5))).await;
        drop(setup);
        sweep_at(st, later).await.unwrap();
        assert!(!is_lost(st, "session").await.unwrap());
        assert_eq!(st.store.session("session").await.unwrap().unwrap().status, "running");

        // Replay publishes its normal completion, never an invented error.
        sqlx::query("UPDATE sessions SET status = 'idle', end_reason = 'completed', last_seq = 5 WHERE id = 'session'")
            .execute(st.store.pool())
            .await
            .unwrap();
        progress(st, "session").await;
        sweep_at(st, later).await.unwrap();
        assert_eq!(st.store.session("session").await.unwrap().unwrap().end_reason, "completed");
        assert!(!is_lost(st, "session").await.unwrap());

        sqlx::query("UPDATE sessions SET status = 'running', end_reason = '', last_seq = 6 WHERE id = 'session'")
            .execute(st.store.pool())
            .await
            .unwrap();
        progress(st, "session").await;
        // Unknown frontiers (old workers), a preceding turn, and events still
        // in flight cannot certify the current turn's death, even in new pings.
        for frontier in [None, Some(5), Some(7)] {
            report(st, worker, live.conn_id, health(frontier)).await;
            sweep_at(st, later).await.unwrap();
            assert!(!is_lost(st, "session").await.unwrap(), "frontier {frontier:?}");
        }
        report(st, worker, live.conn_id, health(Some(6))).await;
        progress(st, "session").await;
        sweep_at(st, later).await.unwrap();
        assert!(!is_lost(st, "session").await.unwrap(), "progress requires a newer observation");

        // A genuinely idle actor with no pending events is still detected.
        report(st, worker, live.conn_id, health(Some(6))).await;
        sweep_at(st, later).await.unwrap();
        assert!(is_lost(st, "session").await.unwrap());
        let row = st.store.session("session").await.unwrap().unwrap();
        assert_eq!(row.end_reason, "error");
        assert_eq!(row.error.as_deref(), Some("turn marked running but its actor is idle with no live work"));
        drop(live);
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn stale_connection_evidence_and_session_generation_do_not_commit_loss() {
        let dir = tempfile::tempdir().unwrap();
        let head = crate::start(crate::HeadConfig {
            data_dir: dir.path().to_owned(),
            bind: vec!["127.0.0.1".parse().unwrap()],
            ui_port: 0,
            worker_port: 0,
            auth: false,
            ..Default::default()
        })
        .await
        .unwrap();
        let st = &head.state;
        // Isolate the staged-observation checks from the scheduled sweep.
        let sweep = st.liveness.sweep.lock().await;
        let pool = st.store.pool();
        let worker = WorkerId::new();
        for id in ["parent", "child:one"] {
            sqlx::query("INSERT INTO sessions (id, worker_id, title, cwd, connection_id, model, status, created_at, updated_at, last_seq) VALUES (?, ?, '', '', '', '', 'running', 0, 0, 4)")
                .bind(id).bind(worker.to_string()).execute(pool).await.unwrap();
        }
        sqlx::query("INSERT INTO goals (session_id, text, state, max_turns, deadline, created_at, updated_at) VALUES ('child:one', '', 'active', 3, 0, 0, 0)")
            .execute(pool).await.unwrap();
        let (tx, _rx) = crate::registry::HeadTx::new();
        let first = st.registry.attach(worker, 1, tx.clone(), vec![], "worker").await;
        let original = st.store.session("child:one").await.unwrap().unwrap();
        let stamp = st.registry.connection_stamp(worker);
        let health = |state| SessionLivenessReport {
            sessions: vec![SessionLiveness { session_id: original.id.clone(), actor_state: state as i32, ..Default::default() }],
            ..Default::default()
        };
        let cause = "session actor stopped: test";
        report(st, worker, first.conn_id, health(SessionActorState::Stopped)).await;
        let stopped = st.liveness.evidence.lock().unwrap()[&original.id].clone();
        let stale = || LossFence { worker, stamp, evidence: Some(&stopped), progress: None };

        // Health can improve even before there is a new durable event.
        report(st, worker, first.conn_id, health(SessionActorState::Running)).await;
        record_loss(st, &original, stale(), cause, 10).await.unwrap();

        // Keep the stopped evidence unchanged, so only the connection fence
        // can reject the same observation after a replacement attaches.
        report(st, worker, first.conn_id, health(SessionActorState::Stopped)).await;
        let stopped = st.liveness.evidence.lock().unwrap()[&original.id].clone();
        let replacement = st.registry.attach(worker, 2, tx, vec![], "worker").await;
        let stale_connection = LossFence { worker, stamp, evidence: Some(&stopped), progress: None };
        record_loss(st, &original, stale_connection, cause, 11).await.unwrap();
        let stamp = st.registry.connection_stamp(worker);
        report(st, worker, replacement.conn_id, health(SessionActorState::Stopped)).await;
        let stopped = st.liveness.evidence.lock().unwrap()[&original.id].clone();
        let current = || LossFence { worker, stamp, evidence: Some(&stopped), progress: None };

        // The connection can remain identical while a newer journal row
        // invalidates the selected session snapshot.
        sqlx::query("UPDATE sessions SET last_seq = 5 WHERE id = 'child:one'").execute(pool).await.unwrap();
        record_loss(st, &original, current(), cause, 12).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM liveness_incidents").fetch_one(pool).await.unwrap();
        assert_eq!(count, 0);
        let row = st.store.session("child:one").await.unwrap().unwrap();
        assert_eq!(row.status, "running");
        let goal: String = sqlx::query_scalar("SELECT state FROM goals WHERE session_id = 'child:one'").fetch_one(pool).await.unwrap();
        assert_eq!(goal, "active");

        // Progress and reports can share a wall-clock millisecond. Only their
        // runtime order determines whether the newer evidence is usable.
        let at = stopped.received;
        let progress = Progress { at, generation: stopped.generation + 1 };
        assert!(!stopped.fresh_after(Some(progress)));
        let later = Evidence { generation: stopped.generation + 2, ..stopped.clone() };
        assert!(later.fresh_after(Some(progress)));

        // Exercise the durable gap before registration progress is published:
        // equal milliseconds must not retire a newly registered local waiter.
        sqlx::query("UPDATE sessions SET parent_id = 'parent' WHERE id = 'child:one'").execute(pool).await.unwrap();
        let input = format!("{}call", crate::remote::LOCAL_WAIT_PREFIX);
        st.store.add_remote_delegation(&input, &row.id, "parent", "call").await.unwrap();
        sqlx::query("UPDATE remote_delegations SET created_at = ? WHERE command_id = ?").bind(at).bind(&input).execute(pool).await.unwrap();
        record_loss(st, &row, current(), cause, 13).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM liveness_incidents").fetch_one(pool).await.unwrap();
        assert_eq!(count, 0);
        sqlx::query("UPDATE remote_delegations SET created_at = ? WHERE command_id = ?")
            .bind(at - 1)
            .bind(&input)
            .execute(pool)
            .await
            .unwrap();

        // A current observation can commit, but cannot retire a waiter if
        // owner or sequence changed while its delivery was being prepared.
        record_loss(st, &row, current(), cause, 14).await.unwrap();
        let incident: String = sqlx::query_scalar("SELECT id FROM liveness_incidents").fetch_one(pool).await.unwrap();
        let id = format!("liveness:lost:child:one:{incident}:call");
        let command = crate::store::NewCommand {
            id: &id,
            session_id: "parent",
            worker_id: worker,
            data: c6_proto::SessionCommand {
                kind: Some(c6_proto::session_command::Kind::DelegationEnded(c6_proto::DelegationEnded {
                    child_session_id: row.id.clone(),
                    ..Default::default()
                })),
                ..Default::default()
            }
            .encode_to_vec(),
            text: None,
        };
        sqlx::query("UPDATE sessions SET ownership_epoch = 1 WHERE id = 'child:one'").execute(pool).await.unwrap();
        st.store.enqueue_subagent_report(&command, &[input]).await.unwrap();
        assert_eq!(st.store.waiting_delegations(&row.id).await.unwrap().len(), 1);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM commands WHERE id = ?").bind(&id).fetch_one(pool).await.unwrap();
        assert_eq!(count, 0);
        drop(replacement);
        drop(first);
        drop(sweep);
        head.shutdown().await.unwrap();
    }
}
