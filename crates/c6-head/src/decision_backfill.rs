//! One-time, resumable presentation migration. It never settles a decision.
//! Per-card markers and reserved call slots survive head restarts. Every write
//! rechecks the original revision under the same lock as answering a card.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use c6_api as api;
use c6_core::now_ms;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::HeadState;
use crate::realms::Caller;

const VERSION: i64 = 1;
const MARKER: &str = "_decision_backfill";
pub(crate) const ENABLED: &str = "decision_backfill_enabled";
pub(crate) const BATCH_SIZE: &str = "decision_backfill_batch_size";
pub(crate) const CALL_CAP: &str = "decision_backfill_model_call_cap";
pub(crate) const STALE_DAYS: &str = "decision_stale_days";

#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Config {
    pub enabled: bool,
    pub batch_size: u32,
    pub model_call_cap: u32,
    pub stale_days: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self { enabled: true, batch_size: 10, model_call_cap: 50, stale_days: 7 }
    }
}

// Identify a head generation, not just its database directory. A replacement
// head must never inherit the in-memory guard of a stopped generation.
type RunKey = (usize, String);
static RUNNING: LazyLock<Mutex<BTreeMap<RunKey, (std::path::PathBuf, u64)>>> = LazyLock::new(Default::default);
static NEXT_RUN: AtomicU64 = AtomicU64::new(1);
static ACTIVITY: LazyLock<Mutex<BTreeMap<RunKey, Value>>> = LazyLock::new(Default::default);
static RUNS_CHANGED: LazyLock<tokio::sync::Notify> = LazyLock::new(tokio::sync::Notify::new);
static RUNNERS: LazyLock<Mutex<BTreeMap<usize, Vec<tokio::task::AbortHandle>>>> = LazyLock::new(Default::default);

struct RunOwner {
    head: usize,
    shutdown: tokio_util::sync::CancellationToken,
}

impl Drop for RunOwner {
    fn drop(&mut self) {
        self.shutdown.cancel();
        for task in RUNNERS.lock().unwrap().remove(&self.head).unwrap_or_default() {
            task.abort();
        }
        ACTIVITY.lock().unwrap().retain(|(head, _), _| *head != self.head);
    }
}

struct Running(RunKey);
impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.lock().unwrap().remove(&self.0);
        RUNS_CHANGED.notify_waiters();
    }
}

fn key(st: &HeadState, realm: &str) -> RunKey {
    (st as *const HeadState as usize, realm.to_owned())
}

fn predecessors_pending(predecessors: &[(RunKey, u64)], running: &BTreeMap<RunKey, (std::path::PathBuf, u64)>) -> bool {
    predecessors.iter().any(|(key, id)| running.get(key).is_some_and(|(_, current)| current == id))
}

fn state_key(realm: &str) -> String {
    format!("decision_backfill_v1:{realm}")
}

fn caller_realm(caller: &Caller) -> &str {
    caller.realm.as_deref().unwrap_or(crate::realms::ROOT)
}

async fn config_for(st: &HeadState, realm: &str) -> anyhow::Result<Config> {
    let number =
        |raw: Option<String>, default: u32, max: u32| raw.and_then(|v| serde_json::from_str::<u32>(&v).ok()).unwrap_or(default).min(max);
    Ok(Config {
        enabled: crate::decision_clarity::enabled(st.store.setting_for(ENABLED, realm).await?.as_deref()),
        batch_size: number(st.store.setting_for(BATCH_SIZE, realm).await?, 10, 50).max(1),
        model_call_cap: number(st.store.setting_for(CALL_CAP, realm).await?, 50, 10_000),
        stale_days: number(st.store.setting_for(STALE_DAYS, realm).await?, 7, 3650).max(1),
    })
}

pub(crate) async fn get_config(st: &HeadState, caller: &Caller) -> anyhow::Result<Config> {
    let realm = settings_realm(caller);
    config_for(st, &realm).await
}

fn settings_realm(caller: &Caller) -> String {
    caller.realm.clone().or_else(|| crate::store::SETTINGS_REALM.try_with(Clone::clone).ok()).unwrap_or_else(|| crate::realms::ROOT.into())
}

pub(crate) async fn put_config(st: &HeadState, caller: &Caller, config: Config) -> anyhow::Result<()> {
    if !caller.human_origin(st.auth.required) && !crate::authority::acting("settings") {
        return Err(crate::forbidden("only the user may configure decision backfill"));
    }
    if !(1..=50).contains(&config.batch_size) || config.model_call_cap > 10_000 || !(1..=3650).contains(&config.stale_days) {
        return Err(crate::bad_request("batch_size must be 1–50, model_call_cap 0–10000 and stale_days 1–3650"));
    }
    let values = [
        (ENABLED, json!(config.enabled)),
        (BATCH_SIZE, json!(config.batch_size)),
        (CALL_CAP, json!(config.model_call_cap)),
        (STALE_DAYS, json!(config.stale_days)),
    ];
    let realm = settings_realm(caller);
    let mut tx = st.store.pool.begin().await?;
    for (name, value) in values {
        let name = if realm == crate::realms::ROOT { name.to_owned() } else { format!("{name}@{realm}") };
        sqlx::query("INSERT INTO settings (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
            .bind(name)
            .bind(value.to_string())
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    st.registry.bump();
    Ok(())
}

/// Freeze the upgrade cohort before the head serves new sessions. Enrollment
/// is metadata only: no wording, action, answer or notification is changed.
pub(crate) async fn prepare(st: &HeadState) -> anyhow::Result<()> {
    let realms: Vec<String> = sqlx::query_scalar("SELECT id FROM realms ORDER BY id").fetch_all(&st.store.pool).await?;
    for realm in realms {
        enroll(st, &realm).await?;
    }
    Ok(())
}

async fn enroll(st: &HeadState, realm: &str) -> anyhow::Result<()> {
    let mut tx = st.store.pool.begin().await?;
    let inserted = sqlx::query("INSERT OR IGNORE INTO settings (key, value) VALUES (?, ?)")
        .bind(state_key(realm))
        .bind(json!({"version":VERSION,"model_calls":0,"started_at":now_ms()}).to_string())
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if inserted != 0 {
        sqlx::query(
            "UPDATE decisions SET context = json_set(context, '$._decision_backfill', json_set(json(?), '$.id', id)) \
             WHERE realm = ? AND state = 'open' AND answer IS NULL AND answered_at IS NULL \
             AND json_type(context) = 'object' AND json_type(context, '$._decision_backfill') IS NULL",
        )
        .bind(json!({"version":VERSION,"deterministic":"pending","rewrite":"pending"}).to_string())
        .bind(realm)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn model_calls(st: &HeadState, realm: &str) -> anyhow::Result<u32> {
    let calls: Option<i64> = sqlx::query_scalar("SELECT json_extract(value, '$.model_calls') FROM settings WHERE key = ?")
        .bind(state_key(realm))
        .fetch_optional(&st.store.pool)
        .await?;
    Ok(calls.unwrap_or(0).max(0) as u32)
}

async fn route_available(st: &HeadState, realm: &str) -> bool {
    crate::decision_clarity::route_available(st, realm).await
}

pub(crate) async fn status(st: &HeadState, caller: &Caller) -> anyhow::Result<Value> {
    let realm = caller_realm(caller);
    let config = config_for(st, realm).await?;
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM decisions WHERE realm = ? AND state = 'open' AND answer IS NULL \
         AND kind IN ('choose', 'question') AND source LIKE 'session:%' \
         AND json_type(context, '$._presentation') IS NULL \
         AND json_extract(context, '$._decision_backfill.version') = 1 \
         AND json_extract(context, '$._decision_backfill.rewrite') NOT IN ('done', 'not_needed')",
    )
    .bind(realm)
    .fetch_one(&st.store.pool)
    .await?;
    Ok(json!({"enabled":config.enabled,"route_available":route_available(st,realm).await,
        "pending_rewrite":pending,"model_calls":model_calls(st,realm).await?,"model_call_cap":config.model_call_cap,
        "batch_size":config.batch_size,"running":RUNNING.lock().unwrap().contains_key(&key(st,realm))}))
}

pub(crate) fn activity(st: &HeadState) -> Value {
    json!(
        ACTIVITY
            .lock()
            .unwrap()
            .iter()
            .filter(|((head, _), _)| *head == st as *const HeadState as usize)
            .map(|((_, realm), value)| json!({"realm":realm,"progress":value}))
            .collect::<Vec<_>>()
    )
}

pub(crate) async fn spawn(st: Arc<HeadState>, tasks: &mut tokio::task::JoinSet<anyhow::Result<()>>) -> anyhow::Result<()> {
    // Supervise upgrade and later user-started passes until their guards have
    // released. A same-process head restart cannot miss an unfinished pass.
    let owned = st.clone();
    let owner = RunOwner { head: key(&st, "").0, shutdown: st.shutdown.clone() };
    tasks.spawn(async move {
        let _owner = owner;
        owned.shutdown.cancelled().await;
        loop {
            let notified = RUNS_CHANGED.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !RUNNING.lock().unwrap().keys().any(|(head, _)| *head == key(&owned, "").0) {
                return Ok(());
            }
            notified.await;
        }
    });
    let realms: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT realm FROM decisions WHERE state = 'open' AND answer IS NULL \
         AND json_extract(context, '$._decision_backfill.version') = 1 \
         AND (json_extract(context, '$._decision_backfill.deterministic') = 'pending' \
              OR json_extract(context, '$._decision_backfill.rewrite') = 'reserved') ORDER BY realm",
    )
    .fetch_all(&st.store.pool)
    .await?;
    for realm in realms {
        if st.shutdown.is_cancelled() {
            break;
        }
        launch(st.clone(), realm, false);
    }
    Ok(())
}

pub(crate) async fn start(st: Arc<HeadState>, caller: &Caller) -> anyhow::Result<Value> {
    if !caller.human_origin(st.auth.required) {
        return Err(crate::forbidden("only the user may start decision backfill"));
    }
    let realm = caller_realm(caller).to_owned();
    enroll(&st, &realm).await?;
    launch(st.clone(), realm, true);
    status(&st, caller).await
}

fn launch(st: Arc<HeadState>, realm: String, retry: bool) {
    let run_key = key(&st, &realm);
    let mut running = RUNNING.lock().unwrap();
    if st.shutdown.is_cancelled() || running.contains_key(&run_key) {
        return;
    }
    // Abort is asynchronous. A replacement head must wait for runners from
    // the same database/realm to actually drop, even after startup failure or
    // a direct Head drop. Snapshot predecessors before registering this run
    // so two generations cannot end up waiting on one another.
    let predecessors: Vec<(RunKey, u64)> = running
        .iter()
        .filter(|((_, old_realm), (path, _))| old_realm == &realm && path == &st.data_dir)
        .map(|(key, (_, id))| (key.clone(), *id))
        .collect();
    running.insert(run_key.clone(), (st.data_dir.clone(), NEXT_RUN.fetch_add(1, Ordering::Relaxed)));
    drop(running);
    let guard = Running(run_key.clone());
    let head = run_key.0;
    let shutdown = st.shutdown.clone();
    let task = tokio::spawn(async move {
        let _running = guard;
        ACTIVITY.lock().unwrap().insert(run_key.clone(), json!({"started_at":now_ms(),"running":true,"cards":0}));
        let result = tokio::select! {
            _ = st.shutdown.cancelled() => Ok(()),
            result = async {
                loop {
                    let notified = RUNS_CHANGED.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if !predecessors_pending(&predecessors, &RUNNING.lock().unwrap()) {
                        break;
                    }
                    notified.await;
                }
                run(&st, &realm, retry).await
            } => result,
        };
        let mut activity = ACTIVITY.lock().unwrap();
        let entry = activity.entry(run_key).or_insert_with(|| json!({}));
        entry["running"] = json!(false);
        entry["ended_at"] = json!(now_ms());
        if let Err(e) = result {
            tracing::warn!(%realm, "decision backfill: {e:#}");
            entry["error"] = json!(e.to_string());
        }
    });
    let mut runners = RUNNERS.lock().unwrap();
    if shutdown.is_cancelled() {
        task.abort();
    } else {
        let handles = runners.entry(head).or_default();
        handles.retain(|handle| !handle.is_finished());
        handles.push(task.abort_handle());
    }
}

async fn run(st: &HeadState, realm: &str, retry: bool) -> anyhow::Result<()> {
    let retry_cursor: i64 = if retry {
        sqlx::query_scalar("SELECT COALESCE(json_extract(value,'$.retry_cursor'),0) FROM settings WHERE key = ?")
            .bind(state_key(realm))
            .fetch_optional(&st.store.pool)
            .await?
            .unwrap_or(0)
    } else {
        0
    };
    let mut cursor = retry_cursor;
    let mut wrapped = false;
    let mut processed = 0u32;
    loop {
        if st.shutdown.is_cancelled() {
            return Ok(());
        }
        let config = config_for(st, realm).await?;
        if !config.enabled {
            return Ok(());
        }
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM decisions WHERE realm = ? AND id > ? AND (NOT ? OR id <= ?) AND state = 'open' AND answer IS NULL AND answered_at IS NULL \
             AND json_extract(context, '$._decision_backfill.version') = 1 AND \
             (json_extract(context, '$._decision_backfill.deterministic') = 'pending' \
              OR json_extract(context, '$._decision_backfill.rewrite') = 'reserved' \
              OR (? AND json_extract(context, '$._decision_backfill.rewrite') IN ('no_route','capped','failed','disabled','budget_blocked'))) \
             ORDER BY id LIMIT ?",
        )
        .bind(realm)
        .bind(cursor)
        .bind(wrapped)
        .bind(retry_cursor)
        .bind(retry)
        .bind(config.batch_size)
        .fetch_all(&st.store.pool)
        .await?;
        if ids.is_empty() {
            if retry && retry_cursor > 0 && !wrapped {
                cursor = 0;
                wrapped = true;
                continue;
            }
            return Ok(());
        }
        for id in ids {
            cursor = id;
            if st.shutdown.is_cancelled() || !config_for(st, realm).await?.enabled {
                return Ok(());
            }
            process(st, realm, id, &config).await?;
            if retry {
                sqlx::query("UPDATE settings SET value = json_set(value,'$.retry_cursor',?) WHERE key = ?")
                    .bind(id)
                    .bind(state_key(realm))
                    .execute(&st.store.pool)
                    .await?;
            }
            processed += 1;
            if let Some(entry) = ACTIVITY.lock().unwrap().get_mut(&key(st, realm)) {
                entry["cards"] = json!(entry["cards"].as_u64().unwrap_or(0) + 1);
                entry["last_card"] = json!(id);
            }
            // Explicit retries are one displayed batch; the upgrade pass can
            // page through the cohort, with the same durable total call cap.
            if retry && processed >= config.batch_size {
                return Ok(());
            }
        }
        tokio::task::yield_now().await;
    }
}

fn as_input(d: &api::Decision) -> api::DecisionIn {
    api::DecisionIn {
        kind: d.kind.clone(),
        title: d.title.clone(),
        document: d.document.clone(),
        presentation: d.presentation.clone(),
        options: d.options.clone(),
        context: d.context.clone(),
        source: d.source.clone(),
        priority: d.priority.clone(),
        group: d.group.clone(),
        form: d.form.clone(),
        deadline: d.deadline,
        default_answer: d.default_answer.clone(),
    }
}

async fn reserve(st: &HeadState, realm: &str, id: i64, version: i64, cap: u32) -> anyhow::Result<bool> {
    let mut tx = st.store.pool.begin().await?;
    let changed = sqlx::query(
        "UPDATE settings SET value = json_set(value, '$.model_calls', json_extract(value,'$.model_calls') + 1) \
         WHERE key = ? AND json_extract(value,'$.model_calls') < MIN(?, \
           MAX(0, MIN(10000, CAST(COALESCE((SELECT value FROM settings WHERE key = ?), \
             (SELECT value FROM settings WHERE key = 'decision_backfill_model_call_cap'), '50') AS INTEGER)))) \
         AND COALESCE((SELECT value FROM settings WHERE key = ?), \
             (SELECT value FROM settings WHERE key = 'decision_backfill_enabled'), 'true') = 'true' AND EXISTS \
         (SELECT 1 FROM decisions WHERE id = ? AND realm = ? AND state = 'open' AND answer IS NULL AND answered_at IS NULL AND updated_at = ?)",
    )
    .bind(state_key(realm))
    .bind(cap)
    .bind(format!("{CALL_CAP}@{realm}"))
    .bind(format!("{ENABLED}@{realm}"))
    .bind(id)
    .bind(realm)
    .bind(version)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if changed != 0 {
        sqlx::query(
            "UPDATE decisions SET context = json_set(context, '$._decision_backfill.rewrite', 'reserved') WHERE id = ? AND realm = ?",
        )
        .bind(id)
        .bind(realm)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(changed != 0)
}

async fn process(st: &HeadState, realm: &str, id: i64, config: &Config) -> anyhow::Result<()> {
    let Some(original) = crate::decisions::get(st, id)
        .await?
        .filter(|d| d.realm == realm && d.state == "open" && d.answer.is_none() && d.answered_at.is_none())
    else {
        return Ok(());
    };
    let reference: String =
        sqlx::query_scalar("SELECT ref FROM decisions WHERE id = ? AND realm = ?").bind(id).bind(realm).fetch_one(&st.store.pool).await?;
    let mut next = if reference.starts_with("watch:") {
        crate::watchers::backfill_card(&original).unwrap_or_else(|| as_input(&original))
    } else {
        as_input(&original)
    };
    let candidates = supersede_candidates(st, &original).await?;
    let mut rewrite = "not_needed";
    let needs_model = original.source.starts_with("session:") && crate::decision_clarity::prepare_legacy(&original).is_some();
    if needs_model {
        if !route_available(st, realm).await {
            rewrite = "no_route";
        } else if let Err(reason) = crate::decision_clarity::backfill_ready(st, realm).await {
            rewrite = match reason {
                "skipped_no_route" => "no_route",
                "disabled" | "budget_blocked" => reason,
                _ => "failed",
            };
        } else if reserve(st, realm, id, original.updated_at, config.model_call_cap).await? {
            let outcome = crate::decision_clarity::backfill_rewrite_outcome(st, realm, &mut next).await;
            // Refund only if dispatch provably never started. Crash-ambiguous
            // reservations and timed-out calls remain charged permanently.
            if !outcome.called {
                sqlx::query("UPDATE settings SET value = json_set(value,'$.model_calls',MAX(0,json_extract(value,'$.model_calls')-1)) WHERE key = ?")
                    .bind(state_key(realm)).execute(&st.store.pool).await?;
            }
            rewrite = if outcome.rewritten {
                "done"
            } else if outcome.reason == "skipped_no_route" {
                "no_route"
            } else if outcome.reason == "disabled" || outcome.reason == "budget_blocked" {
                outcome.reason
            } else {
                "failed"
            };
        } else {
            rewrite = "capped";
        }
    }
    let marker = json!({"version":VERSION,"id":id,"deterministic":"done","rewrite":rewrite,"at":now_ms()});
    if !persist(st, &original, &next, marker, candidates).await? {
        // A concurrent edit wins. Keep its enrollment marker intact so a
        // later pass can reconsider the current case, without spending a
        // second model slot in this pass or overwriting a settled answer.
        if let Some(entry) = ACTIVITY.lock().unwrap().get_mut(&key(st, realm)) {
            entry["deferred"] = json!(entry["deferred"].as_u64().unwrap_or(0) + 1);
        }
    }
    Ok(())
}

/// Explicit references only, bounded by the same realm and exact raising
/// session. These links are a proposal to review, never closure authority.
async fn supersede_candidates(st: &HeadState, d: &api::Decision) -> anyhow::Result<Vec<Value>> {
    if !d.source.starts_with("session:") {
        return Ok(Vec::new());
    }
    let mut candidates = Vec::new();
    for id in explicit_references(&format!("{}\n{}", d.title, d.document)).into_iter().take(20) {
        if id >= d.id {
            continue;
        }
        let Some(old) = crate::decisions::get(st, id).await? else { continue };
        if old.realm == d.realm && old.source == d.source && old.state == "open" && old.answer.is_none() && old.answered_at.is_none() {
            candidates.push(json!({"id":old.id,"title":old.title,"reason":"The newer request explicitly refers to this earlier request. Review whether it replaces it; neither card was closed."}));
        }
    }
    Ok(candidates)
}

fn explicit_references(text: &str) -> BTreeSet<i64> {
    let lower = text.to_ascii_lowercase();
    let mut found = BTreeSet::new();
    for phrase in ["for decision", "supersedes", "amends"] {
        for (at, _) in lower.match_indices(phrase) {
            if at > 0 && lower.as_bytes()[at - 1].is_ascii_alphanumeric() {
                continue;
            }
            let suffix = &lower[at + phrase.len()..];
            if !suffix.starts_with(|c: char| c.is_whitespace() || matches!(c, ':' | '#')) {
                continue;
            }
            let suffix = suffix.trim_start_matches(|c: char| c.is_whitespace() || c == ':');
            let suffix = if let Some(rest) = suffix.strip_prefix("decision") {
                if !rest.starts_with(|c: char| c.is_whitespace() || c == '#') {
                    continue;
                }
                rest
            } else {
                suffix
            };
            let suffix = suffix.trim_start().strip_prefix('#').unwrap_or(suffix.trim_start());
            let digits: String = suffix.chars().take_while(char::is_ascii_digit).collect();
            if suffix[digits.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '_') {
                continue;
            }
            if let Ok(id) = digits.parse::<i64>()
                && id > 0
            {
                found.insert(id);
            }
        }
    }
    found
}

async fn persist(
    st: &HeadState,
    before: &api::Decision,
    next: &api::DecisionIn,
    marker: Value,
    candidates: Vec<Value>,
) -> anyhow::Result<bool> {
    anyhow::ensure!(before.options == next.options, "decision backfill cannot change bound option labels or actions");
    let _guard = crate::card_chat::lock(st, before.id).await;
    // Read/merge/write under one writer reservation, not a stale WAL snapshot.
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    let raw: Option<String> = sqlx::query_scalar(
        "SELECT context FROM decisions WHERE id = ? AND realm = ? AND state = 'open' AND answer IS NULL AND answered_at IS NULL AND updated_at = ?",
    ).bind(before.id).bind(&before.realm).bind(before.updated_at).fetch_optional(&mut *tx).await?;
    let Some(raw) = raw else { return Ok(false) };
    let mut context: Value = serde_json::from_str(&raw)?;
    let mut merged = context[MARKER].as_object().cloned().unwrap_or_default();
    merged.extend(marker.as_object().cloned().unwrap_or_default());
    context[MARKER] = Value::Object(merged);
    if let Some(presentation) = &next.presentation {
        context["_presentation"] = serde_json::to_value(presentation)?;
    }
    if !candidates.is_empty() {
        context["supersede_candidates"] = json!(candidates);
    }
    let changed = before.title != next.title
        || before.document != next.document
        || before.presentation != next.presentation
        || (!candidates.is_empty() && before.context["supersede_candidates"] != json!(candidates));
    let now = if changed { now_ms().max(before.updated_at.saturating_add(1)) } else { before.updated_at };
    if changed {
        let activity_at = if before.context[MARKER]["revised_at"].as_i64() == Some(before.updated_at) {
            before.context[MARKER]["activity_at"].as_i64().unwrap_or(before.updated_at)
        } else {
            before.updated_at
        };
        context[MARKER]["activity_at"] = json!(activity_at);
        context[MARKER]["revised_at"] = json!(now);
    }
    let n = sqlx::query(
        "UPDATE decisions SET title = ?, document = ?, context = ?, updated_at = ? \
         WHERE id = ? AND realm = ? AND state = 'open' AND answer IS NULL AND updated_at = ?",
    )
    .bind(&next.title)
    .bind(&next.document)
    .bind(context.to_string())
    .bind(now)
    .bind(before.id)
    .bind(&before.realm)
    .bind(before.updated_at)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if n != 0 && changed {
        let old = json!({"title":before.title,"document":before.document,"context":before.context,"presentation":before.presentation,"options":before.options});
        let new =
            json!({"title":next.title,"document":next.document,"context":context,"presentation":next.presentation,"options":next.options});
        sqlx::query("INSERT INTO decision_revisions (decision_id,before_text,after_text,created_at) VALUES (?,?,?,?)")
            .bind(before.id)
            .bind(old.to_string())
            .bind(new.to_string())
            .bind(now)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    if n != 0 {
        st.registry.bump();
        st.attention.changed();
    }
    Ok(n != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predecessor_wait_does_not_follow_a_reused_head_slot() {
        let key = (1, "sample-realm".to_owned());
        let observed = vec![(key.clone(), 11)];
        let mut running = BTreeMap::from([(key.clone(), ("sample-store".into(), 11))]);
        assert!(predecessors_pending(&observed, &running));
        running.remove(&key);
        assert!(!predecessors_pending(&observed, &running));
        running.insert(key, ("sample-store".into(), 12));
        assert!(!predecessors_pending(&observed, &running), "a successor must not wait on a later run that may itself be waiting");
    }

    fn agent_card(document: &str) -> api::DecisionIn {
        serde_json::from_value(json!({"kind":"choose","title":"Pick a sample room?","document":document,
            "source":"session:sample","options":[{"label":"Keep","does":"Keep the sample room."},{"label":"Wait","does":"Wait for another room."}]})).unwrap()
    }

    fn model_reply() -> Value {
        let options = json!(agent_card("").options);
        json!({"question":"Keep the sample room?","situation":"A sample room is available.",
            "impact":"A room must be chosen before the next step.","options":options,"bound_options":options,
            "recommendation":{"option":"Keep","why":"The available room meets the stated need.","confidence":"low"},
            "tradeoffs":[{"label":"Keep","does":"Keep the sample room.","pros":[],"cons":[]},
                {"label":"Wait","does":"Wait for another room.","pros":[],"cons":[]}]})
    }

    async fn enroll_fixture(st: &HeadState, realm: &str) {
        // A fresh test head has already enrolled an empty upgrade cohort.
        // Simulate an older database only after its legacy fixtures exist.
        sqlx::query("DELETE FROM settings WHERE key = ?").bind(state_key(realm)).execute(&st.store.pool).await.unwrap();
        enroll(st, realm).await.unwrap();
    }

    #[test]
    fn only_explicit_decision_references_are_candidates() {
        assert_eq!(explicit_references("For decision #12. supersedes: decision #13; AMENDS #14. supersedes 15"), [12, 13, 14, 15].into());
        assert!(explicit_references("Mention #12 and decision #13; a word supersedesomething #14.").is_empty());
        assert!(explicit_references("Amends #12abc. Supersedes decision13. For decision #14_item.").is_empty());
    }

    #[tokio::test]
    async fn missing_route_is_recorded_once_and_watcher_allow_revision_keeps_history() {
        let (_dir, head, mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let realm = crate::realms::HOME;
        let legacy = crate::decisions::open(st, &agent_card("  Original sample evidence.\n "), realm, "").await.unwrap();
        let watcher: api::DecisionIn = serde_json::from_value(json!({"kind":"approve","title":"Change a sample policy",
            "source":"session:sample-watcher","document":"Original watcher evidence.","group":"Watchers",
            "context":{"what":"change","kind":"policy","change":"Use the sample rule","watcher_session":"sample-watcher"},
            "options":[{"label":"Allow","does":"Record agreement only."},{"label":"Not this","does":"Decline."}]}))
        .unwrap();
        let old = crate::decisions::open(st, &watcher, realm, "watch:0:sample").await.unwrap();
        enroll_fixture(st, realm).await;
        run(st, realm, false).await.unwrap();
        let skipped = crate::decisions::get(st, legacy.id).await.unwrap().unwrap();
        assert_eq!(skipped.context[MARKER]["rewrite"], "no_route");
        assert_eq!(skipped.options, legacy.options);
        let migrated = crate::decisions::get(st, old.id).await.unwrap().unwrap();
        assert_eq!(migrated.options, old.options, "backfill never relabels or rebinds historical options");
        assert!(migrated.presentation.as_ref().unwrap().recommendation.is_some());
        assert_eq!(migrated.state, "open");
        assert!(migrated.answer.is_none() && migrated.answered_at.is_none());
        let history: String = sqlx::query_scalar("SELECT before_text FROM decision_revisions WHERE decision_id = ?")
            .bind(old.id)
            .fetch_one(&st.store.pool)
            .await
            .unwrap();
        assert_eq!(serde_json::from_str::<Value>(&history).unwrap()["options"], json!(old.options));
        let before = serde_json::to_value(migrated).unwrap();
        run(st, realm, false).await.unwrap();
        assert_eq!(serde_json::to_value(crate::decisions::get(st, old.id).await.unwrap().unwrap()).unwrap(), before);
        let revisions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM decision_revisions WHERE decision_id = ?")
            .bind(old.id)
            .fetch_one(&st.store.pool)
            .await
            .unwrap();
        assert_eq!(revisions, 1);
        assert!(mock.requests().is_empty());
        let user = Caller { browser: true, ..Caller::in_realm(realm) };
        let state = status(st, &user).await.unwrap();
        assert_eq!(state["route_available"], false);
        assert_eq!(state["pending_rewrite"], 1);
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn reserved_call_cap_survives_reruns_and_preserves_exact_options() {
        let (_dir, head, mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let realm = crate::realms::HOME;
        st.store
            .set_setting(
                crate::sessions::ROUTES,
                &json!([
                    {"name":"Sample clarity","applies_to":["task:decision"],"connection":"api","model":"sample-small","enabled":true}
                ])
                .to_string(),
            )
            .await
            .unwrap();
        st.store.set_setting(CALL_CAP, "1").await.unwrap();
        st.store.set_setting(BATCH_SIZE, "1").await.unwrap();
        let first = crate::decisions::open(st, &agent_card("  First original sample.\n"), realm, "").await.unwrap();
        let second = crate::decisions::open(st, &agent_card("Second original sample."), realm, "").await.unwrap();
        enroll_fixture(st, realm).await;
        mock.push_about("Decision presentation (data)", c6_testkit::Reply::Text(model_reply().to_string()));
        run(st, realm, false).await.unwrap();
        let revised = crate::decisions::get(st, first.id).await.unwrap().unwrap();
        assert_eq!(revised.options, first.options);
        assert_eq!(revised.document, first.document);
        let p = revised.presentation.unwrap();
        assert!(p.rewritten && p.details.contains(&first.document));
        assert_eq!(
            p.options.iter().map(|o| (&o.label, &o.does)).collect::<Vec<_>>(),
            first.options.iter().map(|o| (&o.label, &o.does)).collect::<Vec<_>>()
        );
        assert_eq!(crate::decisions::get(st, second.id).await.unwrap().unwrap().context[MARKER]["rewrite"], "capped");
        assert_eq!(model_calls(st, realm).await.unwrap(), 1);
        assert_eq!(mock.requests().len(), 1);
        run(st, realm, false).await.unwrap();
        run(st, realm, true).await.unwrap();
        assert_eq!(mock.requests().len(), 1);
        assert_eq!(model_calls(st, realm).await.unwrap(), 1);
        // Losing a process after admission also spends the slot: no restart
        // may turn a timeout or crash into unbounded model calls.
        assert!(!reserve(st, realm, second.id, second.updated_at, 1).await.unwrap());
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn single_card_retries_advance_past_a_failed_card() {
        let (_dir, head, mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let realm = crate::realms::HOME;
        st.store.set_setting(BATCH_SIZE, "1").await.unwrap();
        let first = crate::decisions::open(st, &agent_card("First sample."), realm, "").await.unwrap();
        let second = crate::decisions::open(st, &agent_card("Second sample."), realm, "").await.unwrap();
        enroll_fixture(st, realm).await;
        run(st, realm, false).await.unwrap();
        async fn rewrite(st: &HeadState, id: i64) -> Value {
            crate::decisions::get(st, id).await.unwrap().unwrap().context[MARKER]["rewrite"].clone()
        }
        assert_eq!(rewrite(st, first.id).await, "no_route");
        assert_eq!(rewrite(st, second.id).await, "no_route");

        st.store
            .set_setting(
                crate::sessions::ROUTES,
                &json!([
                    {"name":"Sample clarity","applies_to":["task:decision"],"connection":"api","model":"sample-small","enabled":true}
                ])
                .to_string(),
            )
            .await
            .unwrap();
        mock.push_about("Decision presentation (data)", c6_testkit::Reply::Text("{}".into()));
        run(st, realm, true).await.unwrap();
        assert_eq!(rewrite(st, first.id).await, "failed");
        assert_eq!(rewrite(st, second.id).await, "no_route", "one retry processes only one card");

        mock.push_about("Decision presentation (data)", c6_testkit::Reply::Text(model_reply().to_string()));
        run(st, realm, true).await.unwrap();
        assert_eq!(rewrite(st, first.id).await, "failed", "the next batch must not restart at the first card");
        assert_eq!(rewrite(st, second.id).await, "done");
        assert_eq!(model_calls(st, realm).await.unwrap(), 2);
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn reserve_checks_the_current_realm_cap_even_with_a_stale_batch_cap() {
        let (_dir, head, _, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let realm = crate::realms::HOME;
        st.store.set_setting(CALL_CAP, "2").await.unwrap();
        let first = crate::decisions::open(st, &agent_card("First sample."), realm, "").await.unwrap();
        let second = crate::decisions::open(st, &agent_card("Second sample."), realm, "").await.unwrap();
        enroll_fixture(st, realm).await;
        let stale_cap = config_for(st, realm).await.unwrap().model_call_cap;
        assert_eq!(stale_cap, 2);
        assert!(reserve(st, realm, first.id, first.updated_at, stale_cap).await.unwrap());

        crate::store::SETTINGS_REALM.scope(realm.to_owned(), st.store.set_setting(CALL_CAP, "1")).await.unwrap();
        assert_eq!(config_for(st, realm).await.unwrap().model_call_cap, 1);
        let before = crate::decisions::get(st, second.id).await.unwrap().unwrap();
        assert!(!reserve(st, realm, second.id, before.updated_at, stale_cap).await.unwrap());
        assert_eq!(model_calls(st, realm).await.unwrap(), 1);
        assert_eq!(crate::decisions::get(st, second.id).await.unwrap().unwrap(), before);
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn admin_settings_follow_the_task_local_realm_without_overwriting_root() {
        let (_dir, head, _, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let realm = crate::realms::HOME;
        let admin = Caller { browser: true, authenticated_browser: true, ..Caller::root() };
        let root = Config { enabled: true, batch_size: 4, model_call_cap: 8, stale_days: 12 };
        let scoped = Config { enabled: false, batch_size: 1, model_call_cap: 0, stale_days: 3 };
        let root_expected = json!(&root);
        let scoped_expected = json!(&scoped);
        put_config(st, &admin, root).await.unwrap();

        crate::store::SETTINGS_REALM
            .scope(realm.to_owned(), async {
                assert_eq!(json!(get_config(st, &admin).await.unwrap()), root_expected, "inherit before writing an override");
                put_config(st, &admin, scoped).await.unwrap();
                assert_eq!(json!(get_config(st, &admin).await.unwrap()), scoped_expected);
            })
            .await;

        assert_eq!(json!(get_config(st, &admin).await.unwrap()), root_expected);
        assert_eq!(json!(get_config(st, &Caller::in_realm(realm)).await.unwrap()), scoped_expected);
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn persistence_rejects_relabeling_and_rebinding_without_mutating_the_card() {
        let (_dir, head, mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let original = crate::decisions::open(st, &agent_card("Original sample."), crate::realms::HOME, "").await.unwrap();
        for label in [true, false] {
            let mut proposed = as_input(&original);
            if label {
                proposed.options[0].label = "Different answer".into();
            } else {
                proposed.options[0].does = "Perform a different action".into();
            }
            assert!(persist(st, &original, &proposed, json!({"version":1}), vec![]).await.is_err());
            assert_eq!(crate::decisions::get(st, original.id).await.unwrap().unwrap(), original);
        }
        assert!(mock.requests().is_empty());
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn answered_cards_and_concurrent_answers_are_never_revised() {
        let (_dir, head, mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let realm = crate::realms::HOME;
        let d = crate::decisions::open(st, &agent_card("Original sample."), realm, "").await.unwrap();
        enroll_fixture(st, realm).await;
        let answer = api::DecisionAnswer { option: Some("Wait".into()), ..Default::default() };
        let answered = crate::decisions::answer(st, d.id, &answer, "test").await.unwrap();
        assert!(!persist(st, &d, &agent_card("Replacement sample."), json!({"version":1}), vec![]).await.unwrap());
        run(st, realm, false).await.unwrap();
        assert_eq!(crate::decisions::get(st, d.id).await.unwrap().unwrap(), answered);
        assert!(mock.requests().is_empty());
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn persistence_preserves_bindings_while_unrelated_writers_commit() {
        let (_dir, head, _, _) = crate::work::tests::routing_fixture().await;
        let st = head.state.clone();
        head.shutdown().await.unwrap();
        let d = crate::decisions::open(&st, &agent_card("Original sample."), crate::realms::HOME, "").await.unwrap();
        let writer = async {
            for n in 0..64 {
                let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
                sqlx::query("INSERT OR REPLACE INTO settings (key, value) VALUES ('backfill-test-writer', ?)")
                    .bind(n.to_string())
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                tokio::task::yield_now().await;
                tx.commit().await.unwrap();
            }
        };
        let revisions = async {
            for n in 0..16 {
                let current = crate::decisions::get(&st, d.id).await.unwrap().unwrap();
                let mut next = agent_card("Original sample.");
                next.title = format!("Backfill revision {n}");
                assert!(persist(&st, &current, &next, json!({"version": 1}), vec![]).await.unwrap());
            }
        };
        c6_testkit::within("backfill alongside an unrelated database writer", async { tokio::join!(writer, revisions) }).await;
        let current = crate::decisions::get(&st, d.id).await.unwrap().unwrap();
        assert_eq!(current.title, "Backfill revision 15");
        assert_eq!(current.options, d.options);
        assert_eq!(current.state, "open");
        assert!(current.answer.is_none() && current.answered_at.is_none());
        assert_eq!(crate::card_chat::get(&st, d.id).await.unwrap().revisions.len(), 16);
    }

    #[tokio::test]
    async fn superseding_pairs_are_only_proposed_within_the_same_session_and_realm() {
        let (_dir, head, _, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let realm = crate::realms::HOME;
        let old = crate::decisions::open(st, &agent_card("Original sample."), realm, "").await.unwrap();
        let mut other = agent_card("Other session's sample.");
        other.source = "session:other-sample".into();
        let other = crate::decisions::open(st, &other, realm, "").await.unwrap();
        let mut foreign = agent_card("Other realm's sample.");
        foreign.source = "session:sample".into();
        let foreign = crate::decisions::open(st, &foreign, crate::realms::ROOT, "").await.unwrap();
        let newer = crate::decisions::open(
            st,
            &agent_card(&format!("For decision #{}. Amends #{}. Supersedes #{}.", old.id, other.id, foreign.id)),
            realm,
            "",
        )
        .await
        .unwrap();
        enroll_fixture(st, realm).await;
        run(st, realm, false).await.unwrap();
        let revised = crate::decisions::get(st, newer.id).await.unwrap().unwrap();
        assert_eq!(revised.context["supersede_candidates"].as_array().unwrap().len(), 1);
        assert_eq!(revised.context["supersede_candidates"][0]["id"], old.id);
        for id in [old.id, other.id, foreign.id, newer.id] {
            let d = crate::decisions::get(st, id).await.unwrap().unwrap();
            assert_eq!(d.state, "open");
            assert!(d.answer.is_none() && d.answered_at.is_none());
        }
        run(st, realm, false).await.unwrap();
        assert_eq!(crate::decisions::get(st, newer.id).await.unwrap().unwrap(), revised);
        head.shutdown().await.unwrap();
    }
}
