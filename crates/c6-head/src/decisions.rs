//! Decisions (docs/os.md §4.2): every time carbon6 needs you, in one list.
//! An agent's question (asked without stopping: the answer comes back to
//! its session as a message), a tool call or workflow step waiting for
//! approval, a question from the assistant, something to confirm or
//! provide, a dispute to settle. A decision with `ref` has something
//! waiting on it: answering it here answers that, and answering that
//! elsewhere (the session, a link) settles the decision. With a deadline,
//! an unanswered decision takes its default answer (else "no").

use std::sync::Arc;
use std::time::Duration;

use c6_api as api;
use c6_core::now_ms;
use c6_proto::{SessionEvent, session_event};
use serde_json::{Value, json};
use sqlx::Row;
use tracing::{info, warn};

use crate::realms::Caller;
use crate::{HeadState, bad_request, not_found};

const KINDS: [&str; 8] = ["approve", "choose", "confirm", "provide", "question", "dispute", "follow_up", "task"];
/// How long a tool call waits for approval on the worker (then it is "no").
const APPROVAL_WAIT_MS: i64 = 60 * 60 * 1000;

fn decision_of(r: &sqlx::sqlite::SqliteRow) -> api::Decision {
    let json_col = |c: &str| serde_json::from_str::<Value>(&r.get::<String, _>(c)).unwrap_or(Value::Null);
    api::Decision {
        id: r.get("id"),
        realm: r.get("realm"),
        kind: r.get("kind"),
        title: r.get("title"),
        document: r.get("document"),
        context: serde_json::from_str(&r.get::<String, _>("context")).unwrap_or(json!({})),
        source: r.get("source"),
        priority: r.get("priority"),
        group: r.get("grp"),
        options: serde_json::from_value(json_col("options")).unwrap_or_default(),
        form: serde_json::from_value(json_col("form")).unwrap_or_default(),
        state: r.get("state"),
        snooze_until: r.get("snooze_until"),
        deadline: r.get("deadline"),
        default_answer: r.get("default_answer"),
        answer: r.get::<Option<String>, _>("answer").and_then(|a| {
            let mut answer: Value = serde_json::from_str(&a).ok()?;
            if let Some(fields) = answer.as_object_mut() {
                fields.remove("_browser_note");
            }
            Some(answer)
        }),
        note: r.get("note"),
        answered_via: r.get("answered_via"),
        answered_at: r.get("answered_at"),
        // Something waits on it, unless it's a task card (that only offers work).
        waiting: {
            let r: String = r.get("ref");
            !r.is_empty() && !r.starts_with("task:")
        },
        sessions: serde_json::from_str(&r.get::<String, _>("sessions")).unwrap_or_default(),
        count: r.get::<i64, _>("count") as u32,
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

/// Opens a decision in `realm`, with `reference` naming what waits on it
/// (empty: nothing). An open one of the same group there is raised again
/// instead; so is an open one with the same reference.
pub async fn open(st: &HeadState, d: &api::DecisionIn, realm: &str, reference: &str) -> anyhow::Result<api::Decision> {
    let title = d.title.trim();
    if title.is_empty() || title.len() > 500 {
        return Err(bad_request("a decision needs a title (up to 500 characters)"));
    }
    let kind = if KINDS.contains(&d.kind.as_str()) { d.kind.as_str() } else { "question" };
    let priority = if matches!(d.priority.as_str(), "high" | "low") { d.priority.as_str() } else { "normal" };
    if d.options.iter().any(|o| o.label.trim().is_empty()) {
        return Err(bad_request("every option needs a label"));
    }
    if let Some(def) = &d.default_answer
        && !d.options.iter().any(|o| &o.label == def)
    {
        return Err(bad_request(format!("the default answer {def:?} is not one of the options")));
    }
    let now = now_ms();
    let same: Option<i64> = if !reference.is_empty() {
        sqlx::query_scalar("SELECT id FROM decisions WHERE ref = ? AND state IN ('open', 'snoozed') LIMIT 1")
            .bind(reference)
            .fetch_optional(&st.store.pool)
            .await?
    } else if !d.group.is_empty() {
        sqlx::query_scalar("SELECT id FROM decisions WHERE grp = ? AND realm = ? AND state IN ('open', 'snoozed') LIMIT 1")
            .bind(&d.group)
            .bind(realm)
            .fetch_optional(&st.store.pool)
            .await?
    } else {
        None
    };
    if let Some(id) = same {
        if reference.starts_with(crate::fabric::CLEANUP_REFERENCE) {
            // Keep the display, inventory, and selection revision together.
            // An answer uses the same lock while it spends the selection.
            let _guard = crate::card_chat::lock(st, id).await;
            let updated = sqlx::query(
                "UPDATE decisions SET count = count + 1, updated_at = ?, document = ?, context = ?, options = ?, form = ? \
                 WHERE id = ? AND state IN ('open', 'snoozed')",
            )
            .bind(now)
            .bind(&d.document)
            .bind(d.context.to_string())
            .bind(serde_json::to_string(&d.options)?)
            .bind(serde_json::to_string(&d.form)?)
            .bind(id)
            .execute(&st.store.pool)
            .await?;
            if updated.rows_affected() > 0 {
                st.registry.bump();
                st.attention.changed();
                return get(st, id).await?.ok_or_else(|| anyhow::anyhow!("decision gone"));
            }
            // This card was answered while the refresh waited; open a new one.
        } else {
            sqlx::query(
                "UPDATE decisions SET count = count + 1, updated_at = ?, document = CASE WHEN ? = '' THEN document ELSE ? END WHERE id = ?",
            )
            .bind(now)
            .bind(&d.document)
            .bind(&d.document)
            .bind(id)
            .execute(&st.store.pool)
            .await?;
            st.registry.bump();
            st.attention.changed();
            return get(st, id).await?.ok_or_else(|| anyhow::anyhow!("decision gone"));
        }
    }
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO decisions (kind, title, document, context, source, priority, grp, created_at, updated_at, realm, options, form, \
         deadline, default_answer, ref) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
    )
    .bind(kind)
    .bind(title)
    .bind(d.document.trim())
    .bind(if d.context.is_null() { "{}".to_owned() } else { d.context.to_string() })
    .bind(if d.source.is_empty() { "you" } else { d.source.as_str() })
    .bind(priority)
    .bind(&d.group)
    .bind(now)
    .bind(now)
    .bind(realm)
    .bind(serde_json::to_string(&d.options)?)
    .bind(serde_json::to_string(&d.form)?)
    .bind(d.deadline)
    .bind(&d.default_answer)
    .bind(reference)
    .fetch_one(&st.store.pool)
    .await?;
    st.registry.bump();
    st.attention.changed();
    let decision = get(st, id).await?.ok_or_else(|| anyhow::anyhow!("decision gone"))?;
    announce(st, &decision, reference).await;
    crate::triggers::on_decision(st, &decision, "opened").await;
    if let Some(session) = reference.strip_prefix("approval:").and_then(|r| r.split(':').next()) {
        crate::triggers::on_session(st, session, "needs_approval", &decision.title).await;
    }
    Ok(decision)
}

/// Tells you about a new decision (approvals have their own notification,
/// with their link; those you raised yourself, and task cards, need none).
async fn announce(st: &HeadState, d: &api::Decision, reference: &str) {
    // Task cards aren't urgent: they wait in their session and in Decisions.
    if reference.starts_with("approval:") || reference.starts_with("workflow:") || reference.starts_with("task:") || d.source == "you" {
        return;
    }
    let cleanup = reference.starts_with(crate::fabric::CLEANUP_REFERENCE);
    let actionable = !d.options.is_empty()
        && !cleanup
        && !reference.starts_with("contract:")
        && !reference.starts_with("line:")
        && !reference.starts_with("topology:")
        && !reference.starts_with("settings-proposal:");
    st.notifier.send(crate::notify::Note {
        event: "decision",
        title: format!("Decision needed: {}", d.title),
        message: if cleanup {
            "Review the storage inventory in Decisions in your console.".into()
        } else {
            d.document.chars().take(600).collect()
        },
        priority: if d.priority == "high" { "high" } else { "normal" },
        // Policy acceptance needs the browser's authenticated origin, not
        // an actionable notification bearer link.
        session_id: actionable.then(|| "dc:".to_owned()),
        call_id: actionable.then(|| d.id.to_string()),
        labels: Vec::new(),
        path: None,
    });
}

pub async fn get(st: &HeadState, id: i64) -> anyhow::Result<Option<api::Decision>> {
    Ok(sqlx::query("SELECT * FROM decisions WHERE id = ?").bind(id).fetch_optional(&st.store.pool).await?.as_ref().map(decision_of))
}

/// Decisions in a state ("open" includes snoozed ones whose time has
/// come), that the caller may see.
pub async fn list(st: &HeadState, state: &str, caller: &Caller) -> anyhow::Result<Vec<api::Decision>> {
    let now = now_ms();
    let rows =
        match state {
            "" | "open" => sqlx::query(
                "SELECT * FROM decisions WHERE (state = 'open' OR (state = 'snoozed' AND snooze_until <= ?)) AND (? IS NULL OR realm = ?) \
                 ORDER BY (ref = '' OR ref LIKE 'task:%'), CASE priority WHEN 'high' THEN 0 WHEN 'normal' THEN 1 ELSE 2 END, grp, updated_at DESC",
            )
            .bind(now)
            .bind(caller.listing_realm())
            .bind(caller.listing_realm())
            .fetch_all(&st.store.pool)
            .await?,
            s => {
                sqlx::query("SELECT * FROM decisions WHERE state = ? AND (? IS NULL OR realm = ?) ORDER BY updated_at DESC LIMIT 200")
                    .bind(s)
                    .bind(caller.listing_realm())
                    .bind(caller.listing_realm())
                    .fetch_all(&st.store.pool)
                    .await?
            }
        };
    Ok(rows.iter().map(decision_of).collect())
}

/// A session's open decisions, to answer in it: what its agent raised or
/// asked without stopping, what it asked a grant for, and what it was
/// started to work on. Not its tool approvals and questions: the session
/// shows those itself, from its log.
pub async fn of_session(st: &HeadState, session_id: &str, caller: &Caller) -> anyhow::Result<Vec<api::Decision>> {
    let rows = sqlx::query(
        "SELECT * FROM decisions WHERE (state = 'open' OR (state = 'snoozed' AND snooze_until <= ?)) AND (? IS NULL OR realm = ?) \
         AND (json_extract(context, '$.session') = ? OR EXISTS (SELECT 1 FROM json_each(decisions.sessions) WHERE value = ?)) \
         AND ref NOT LIKE 'approval:%' AND ref NOT LIKE 'question:%' ORDER BY created_at",
    )
    .bind(now_ms())
    .bind(caller.listing_realm())
    .bind(caller.listing_realm())
    .bind(session_id)
    .bind(session_id)
    .fetch_all(&st.store.pool)
    .await?;
    Ok(rows.iter().map(decision_of).collect())
}

pub async fn open_count(st: &HeadState, caller: &Caller) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT COUNT(*) FROM decisions WHERE (state = 'open' OR (state = 'snoozed' AND snooze_until <= ?)) AND (? IS NULL OR realm = ?)",
    )
    .bind(now_ms())
    .bind(caller.listing_realm())
    .bind(caller.listing_realm())
    .fetch_one(&st.store.pool)
    .await?)
}

/// Snoozes, dismisses or reopens a decision (answering is `answer`).
pub async fn edit(st: &HeadState, id: i64, e: &api::DecisionEdit) -> anyhow::Result<api::Decision> {
    let _guard = crate::card_chat::lock(st, id).await;
    let mut d = get(st, id).await?.ok_or_else(|| not_found("no such decision"))?;
    if let Some(s) = &e.state {
        if matches!(s.as_str(), "open" | "snoozed")
            && d.context["op"] == "docs.archive_many"
            && (d.state == "answered" || !d.context["archive_consumed"].is_null())
        {
            return Err(bad_request("a document cleanup approval is one-use and cannot be reopened; ask for a new exact selection"));
        }
        if d.state == "answered" && matches!(s.as_str(), "open" | "snoozed") {
            let reference: String = sqlx::query_scalar("SELECT ref FROM decisions WHERE id = ?").bind(id).fetch_one(&st.store.pool).await?;
            if reference.starts_with(crate::fabric::CLEANUP_REFERENCE) {
                return Err(bad_request("a build-folder cleanup card is one-use; review the next inventory instead"));
            }
        }
        if !matches!(s.as_str(), "open" | "snoozed" | "dismissed") {
            return Err(bad_request("a decision is opened, snoozed or dismissed here; answer it with …/answer"));
        }
        if d.waiting && s == "dismissed" {
            return Err(bad_request("something waits on this decision: answer it instead"));
        }
        d.state = s.clone();
    }
    if let Some(n) = &e.note {
        d.note = n.trim().to_owned();
    }
    if d.state == "snoozed" {
        d.snooze_until = Some(e.snooze_until.unwrap_or_else(|| now_ms() + 86_400_000));
    }
    sqlx::query("UPDATE decisions SET state = ?, note = ?, snooze_until = ?, updated_at = ? WHERE id = ?")
        .bind(&d.state)
        .bind(&d.note)
        .bind(d.snooze_until)
        .bind(now_ms())
        .bind(id)
        .execute(&st.store.pool)
        .await?;
    st.registry.bump();
    st.attention.changed();
    Ok(d)
}

/// Answers a decision: records it, then answers what waits on it.
pub async fn answer(st: &HeadState, id: i64, a: &api::DecisionAnswer, via: &str) -> anyhow::Result<api::Decision> {
    answer_as(st, id, a, via, None).await
}

pub(crate) async fn answer_as(
    st: &HeadState,
    id: i64,
    a: &api::DecisionAnswer,
    via: &str,
    caller: Option<&Caller>,
) -> anyhow::Result<api::Decision> {
    let _guard = crate::card_chat::lock(st, id).await;
    let d = get(st, id).await?.ok_or_else(|| not_found("no such decision"))?;
    if !matches!(d.state.as_str(), "open" | "snoozed") {
        return Err(bad_request(format!("decision {id} is already {}", d.state)));
    }
    let option = a.option.as_deref().map(str::trim).filter(|o| !o.is_empty());
    let reference: String = sqlx::query_scalar("SELECT ref FROM decisions WHERE id = ?").bind(id).fetch_one(&st.store.pool).await?;
    // Destinations are chosen at answer time, including for older cards.
    // The work writer checks that the target is open and in this realm.
    let task_destination = d.kind == "task" && reference.starts_with("task:") && option.is_some_and(|o| o.starts_with(TASK_TO_WORK_PREFIX));
    let task_new_work = d.kind == "task" && reference.starts_with("task:") && option == Some(TASK_TO_NEW_WORK);
    match option {
        Some(o) if !task_destination && !d.options.iter().any(|x| x.label == o) => {
            return Err(bad_request(format!("{o:?} is not one of its options")));
        }
        None if !d.options.is_empty() => return Err(bad_request("choose one of its options")),
        _ => {}
    }
    for f in &d.form {
        let v = a.values.get(&f.name);
        if f.required && v.is_none_or(|v| v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty())) {
            return Err(bad_request(format!("{} is required", if f.label.is_empty() { &f.name } else { &f.label })));
        }
        if !f.choices.is_empty()
            && let Some(s) = v.and_then(Value::as_str)
            && !f.choices.iter().any(|c| c == s)
        {
            return Err(bad_request(format!("{}: {s:?} is not one of its choices", f.name)));
        }
    }
    if a.values.keys().any(|k| !(task_new_work && k == "work_title") && !d.form.iter().any(|f| &f.name == k)) {
        return Err(bad_request("answer only the fields it asks for"));
    }
    let mut answer = json!({"option": option, "values": a.values});
    let mut note = a.note.clone();
    // What waits on it first: if that fails, the decision stays open.
    if reference.starts_with(crate::fabric::CLEANUP_REFERENCE) {
        if let Some(outcome) = crate::fabric::answer_build_folder_cleanup(st, &d, &reference, option, a, caller).await? {
            if !note.is_empty() {
                note.push_str("\n\n");
            }
            note.push_str(&outcome);
        }
    } else if reference.starts_with("topology:")
        || (reference.starts_with("settings-proposal:") && d.source == "topology-throughput-setting")
        || (reference.starts_with("contract:")
            && d.source.starts_with("topology-throughput:")
            && d.context["topology_proposal"].is_object())
    {
        crate::throughput::decided(st, &d, option, caller).await?;
    } else {
        act(st, &d, &reference, option, &a.values, &a.note).await?;
    }
    if reference.starts_with("session:") && caller.is_some_and(|c| c.human_origin(st.auth.required) && c.sees(&d.realm)) {
        // Present (even if empty) only for a browser-user answer, not for
        // a token named `carbon6`. Unlike the display note it is immutable.
        answer["_browser_note"] = json!(a.note);
    }
    record(st, id, "answered", &answer, &note, via).await?;
    info!(decision = id, ?option, via, "decision answered");
    get(st, id).await?.ok_or_else(|| anyhow::anyhow!("decision gone"))
}

async fn record(st: &HeadState, id: i64, state: &str, answer: &Value, note: &str, via: &str) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE decisions SET state = ?, answer = ?, note = CASE WHEN ? = '' THEN note ELSE ? END, answered_via = ?, answered_at = ?, \
         updated_at = ? WHERE id = ?",
    )
    .bind(state)
    .bind(answer.to_string())
    .bind(note)
    .bind(note)
    .bind(via)
    .bind(now_ms())
    .bind(now_ms())
    .bind(id)
    .execute(&st.store.pool)
    .await?;
    st.registry.bump();
    st.attention.changed();
    if let Ok(Some(d)) = get(st, id).await {
        crate::triggers::on_decision(st, &d, state).await;
    }
    Ok(())
}

/// Answers what waits on a decision.
async fn act(
    st: &HeadState,
    d: &api::Decision,
    reference: &str,
    option: Option<&str>,
    values: &serde_json::Map<String, Value>,
    note: &str,
) -> anyhow::Result<()> {
    let mut parts = reference.splitn(3, ':');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("approval"), Some(session), Some(call)) => {
            let allow = option == Some("Allow");
            if !crate::sessions::decide(st, session, call, allow).await? {
                return Err(anyhow::Error::new(crate::UserError::BadRequest(
                    "the session's worker is not connected; try again when it is back".into(),
                )));
            }
        }
        (Some("docwrite"), Some(_), Some(_)) => crate::docs::session::decided(st, reference, option).await?,
        (Some("contract"), Some(_), Some(_)) => crate::project_contract::decided(st, d, option).await?,
        (Some("line"), Some(_), Some(_)) => crate::lines::decided(st, d, option).await?,
        (Some("agentop"), Some(_), Some(_)) => crate::agent_ops::decided(st, d, option).await?,
        (Some("watch"), Some(_), Some(_)) => crate::watchers::decided(st, d, option).await?,
        (Some("workflow"), Some(run), Some(step)) => {
            if !crate::workflows::decide(st, run, step, option == Some("Go ahead")).await? {
                return Err(bad_request("that step is not waiting any more"));
            }
        }
        (Some("question"), Some(session), Some(call)) => {
            if d.kind == "provide" && d.form.is_empty() {
                return Err(bad_request("this asks for a secret: answer it in the conversation"));
            }
            if !crate::sessions::answer_question(st, session, call, values.clone(), false).await? {
                return Err(bad_request("the conversation is not running"));
            }
        }
        (Some("grant"), Some(id), _) => {
            let allow = option == Some("Allow");
            crate::grants::answer_request(st, id, allow).await?;
            // The session that asked hears the answer.
            if let Some(session) = d.context["session"].as_str() {
                let text =
                    format!("Your grant request was {} (decision #{}: {}).", if allow { "allowed" } else { "denied" }, d.id, d.title);
                if let Err(e) = crate::sessions::send_input(st, session, &api::SendMessage { text, ..Default::default() }).await {
                    warn!(decision = d.id, "telling the session: {e:#}");
                }
            }
        }
        (Some("force"), Some(_), _) => {
            crate::collections::answer_force(st, d, option).await?;
        }
        (Some("app" | "package"), Some(_), Some(_)) => {
            crate::packages::answer(st, reference, option, values).await?;
        }
        (Some("update"), Some(version), _) => {
            crate::updates::answer(st, version, option).await?;
        }
        (Some("task"), Some(_), Some(_)) => match option {
            Some(TASK_START) => {
                let session = start_task(st, d).await?;
                task_answer_message(st, d, format!("Start session: task card #{} {:?}. session:{session}", d.id, d.title)).await;
            }
            Some(TASK_HERE) => do_task_here(st, d).await?,
            Some(o) if matches!(o, TASK_TO_WORK | TASK_TO_NEW_WORK) || o.starts_with(TASK_TO_WORK_PREFIX) => {
                // The name is data, never part of an action identifier. Old
                // clients/cards without a name still use the card's title.
                let title = if o == TASK_TO_NEW_WORK {
                    values.get("work_title").map(|v| v.as_str().ok_or_else(|| bad_request("work_title must be text"))).transpose()?
                } else {
                    None
                };
                let id = crate::work::keep_todo(st, d, o == TASK_TO_WORK, o.strip_prefix(TASK_TO_WORK_PREFIX), title).await?;
                let work = crate::work::get(st, &id, &Caller::root()).await?;
                task_answer_message(
                    st,
                    d,
                    format!("Save for later: task card #{} {:?} (to-do on {:?}).", d.id, d.title, work.fields.title),
                )
                .await;
            }
            Some("Not now") => {
                task_answer_message(st, d, format!("Not now: task card #{} {:?}.", d.id, d.title)).await;
            }
            _ => {}
        },
        (Some("worktree"), Some(_), Some(_)) => crate::starts::decided(st, d, option).await?,
        (Some("publish"), _, _) => {
            crate::commons::answer(st, d, option == Some("Publish")).await?;
        }
        (Some("session"), Some(session), _) => {
            // An agent asked without stopping: its answer, as a message.
            let mut text = format!("Your question was answered (decision #{}: {}).", d.id, d.title);
            if let Some(o) = option {
                text.push_str(&format!("\nAnswer: {o}"));
            }
            for (k, v) in values {
                text.push_str(&format!("\n{k}: {}", v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string())));
            }
            if !note.trim().is_empty() {
                text.push_str(&format!("\nNote: {}", note.trim()));
            }
            if let Err(e) = crate::sessions::send_input(st, session, &api::SendMessage { text, ..Default::default() }).await {
                // The answer still belongs on the card if its agent has
                // since been archived. All other delivery failures keep
                // the decision open, as before.
                if matches!(e.downcast_ref::<crate::UserError>(), Some(crate::UserError::BadRequest(m)) if m == crate::sessions::ARCHIVED_INPUT_MESSAGE)
                {
                    warn!(decision = d.id, %session, "telling the archived session: {e:#}");
                } else {
                    return Err(e);
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// What waits on `reference` was answered elsewhere (in its session, by
/// a link, or it gave up): its open decision follows.
pub async fn settle_ref(st: &HeadState, reference: &str, state: &str, answer: Value, via: &str) {
    let open: Vec<i64> = sqlx::query_scalar("SELECT id FROM decisions WHERE ref = ? AND state IN ('open', 'snoozed')")
        .bind(reference)
        .fetch_all(&st.store.pool)
        .await
        .unwrap_or_default();
    for id in open {
        if let Err(e) = record(st, id, state, &answer, "", via).await {
            warn!(decision = id, "settling: {e:#}");
        }
    }
}

/// Opens and settles decisions for what a session's events ask and
/// answer: tool calls waiting for approval, and the assistant's questions.
pub async fn on_events(st: &HeadState, session_id: &str, events: &[SessionEvent]) {
    use session_event::Kind;
    let relevant = events.iter().any(|e| matches!(e.kind, Some(Kind::Approval(_) | Kind::Question(_))));
    if !relevant {
        return;
    }
    let Ok(Some(session)) = st.store.session(session_id).await else { return };
    for ev in events {
        match &ev.kind {
            Some(Kind::Approval(a)) => {
                let reference = format!("approval:{session_id}:{}", a.call_id);
                if a.state == "requested" {
                    let d = approval_decision(&session.title, session_id, a, ev.ts_ms);
                    if let Err(e) = open(st, &d, &session.realm, &reference).await {
                        warn!(session = %session_id, "opening an approval decision: {e:#}");
                    }
                } else {
                    let option = match a.state.as_str() {
                        "allowed" => Some("Allow"),
                        "denied" => Some("Deny"),
                        _ => None,
                    };
                    let state = if option.is_some() { "answered" } else { "expired" };
                    settle_ref(st, &reference, state, json!({"option": option}), "the session").await;
                }
            }
            Some(Kind::Question(q)) => {
                let reference = format!("question:{session_id}:{}", q.call_id);
                if q.state == "asked" {
                    let d = question_decision(&session.title, session_id, q);
                    if let Err(e) = open(st, &d, &session.realm, &reference).await {
                        warn!(session = %session_id, "opening a question decision: {e:#}");
                    }
                } else {
                    let state = if q.state == "answered" { "answered" } else { "withdrawn" };
                    settle_ref(
                        st,
                        &reference,
                        state,
                        json!({"values": serde_json::from_str::<Value>(&q.answer_json).unwrap_or(Value::Null)}),
                        "the conversation",
                    )
                    .await;
                }
            }
            _ => {}
        }
    }
}

fn approval_decision(title: &str, session_id: &str, a: &c6_proto::Approval, at: i64) -> api::DecisionIn {
    let mut document = format!("**{}** wants to run **{}**", title, a.tool);
    if !a.policy.is_empty() {
        document.push_str(&format!(" (policy: {})", a.policy));
    }
    document.push_str(".\n\n");
    if !a.message.is_empty() {
        document.push_str(&format!("{}\n\n", a.message));
    }
    document.push_str(&format!("```\n{}\n```", a.input.chars().take(4000).collect::<String>()));
    api::DecisionIn {
        kind: "approve".into(),
        title: format!("Allow {}?", a.tool),
        document,
        context: json!({"session": session_id, "call_id": a.call_id, "tool": a.tool}),
        source: format!("session:{session_id}"),
        priority: "high".into(),
        options: vec![
            api::DecisionOption { label: "Allow".into(), does: "The call runs.".into() },
            api::DecisionOption { label: "Deny".into(), does: "The agent is told you said no.".into() },
        ],
        deadline: Some(if at > 0 { at } else { now_ms() } + APPROVAL_WAIT_MS),
        default_answer: Some("Deny".into()),
        ..Default::default()
    }
}

fn question_decision(title: &str, session_id: &str, q: &c6_proto::Question) -> api::DecisionIn {
    let fields: Vec<Value> = serde_json::from_str(&q.fields_json).unwrap_or_default();
    let secret = fields.iter().any(|f| f["type"] == "secret");
    // A secret is never kept in a decision: it is answered in the conversation.
    let form: Vec<api::FormField> = if secret {
        Vec::new()
    } else {
        fields
            .iter()
            .map(|f| {
                let kind = f["type"].as_str().unwrap_or("text");
                let choices: Vec<String> = match kind {
                    "boolean" => vec!["yes".into(), "no".into()],
                    _ => f["choices"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|c| c["value"].as_str().or_else(|| c.as_str()).map(str::to_owned))
                        .collect(),
                };
                api::FormField {
                    name: f["name"].as_str().unwrap_or("").to_owned(),
                    label: f["label"].as_str().unwrap_or("").to_owned(),
                    kind: match kind {
                        "longtext" => "long".into(),
                        _ if !choices.is_empty() => "choice".into(),
                        _ => "text".into(),
                    },
                    choices,
                    required: f["required"].as_bool().unwrap_or(false),
                }
            })
            .collect()
    };
    api::DecisionIn {
        kind: if secret { "provide".into() } else { "question".into() },
        title: if q.title.is_empty() { format!("A question from {title}") } else { q.title.clone() },
        document: if secret {
            format!("**{title}** asks for something secret. Answer it in the conversation; secrets are never kept here.")
        } else {
            format!("Asked in **{title}**.")
        },
        context: json!({"session": session_id, "call_id": q.call_id}),
        source: format!("session:{session_id}"),
        priority: "high".into(),
        form,
        ..Default::default()
    }
}

/// Opens decisions for what already waits without one (after an upgrade,
/// or a head that was down): tool calls waiting for approval, and workflow
/// steps waiting at an approve step.
pub async fn reconcile(st: &HeadState) -> anyhow::Result<()> {
    let waiting: Vec<(String,)> = sqlx::query_as("SELECT id FROM sessions WHERE awaiting > 0").fetch_all(&st.store.pool).await?;
    for (session_id,) in waiting {
        let events = st.store.events_after(&session_id, 0, i64::MAX).await?;
        let mut pending: Vec<SessionEvent> = Vec::new();
        for e in events {
            if let Some(session_event::Kind::Approval(a)) = &e.kind {
                pending.retain(|p| !matches!(&p.kind, Some(session_event::Kind::Approval(x)) if x.call_id == a.call_id));
                if a.state == "requested" {
                    pending.push(e);
                }
            }
        }
        on_events(st, &session_id, &pending).await;
    }
    for (run, step, title, message, workflow, realm) in crate::workflows::all_waiting(st).await? {
        let reference = format!("workflow:{run}:{step}");
        if let Err(e) = open(st, &workflow_decision(&run, &step, &title, &message, &workflow), &realm, &reference).await {
            warn!(run = %run, "opening a workflow decision: {e:#}");
        }
    }
    Ok(())
}

/// The decision for a workflow's approve step.
pub fn workflow_decision(run: &str, step: &str, title: &str, message: &str, workflow: &str) -> api::DecisionIn {
    api::DecisionIn {
        kind: "approve".into(),
        title: if title.is_empty() { format!("Go ahead with {workflow}?") } else { title.to_owned() },
        document: format!("Workflow **{workflow}** waits for your go-ahead at step `{step}`.\n\n{message}"),
        context: json!({"workflow": workflow, "run": run, "step": step}),
        source: format!("workflow:{run}"),
        priority: "high".into(),
        options: vec![
            api::DecisionOption { label: "Go ahead".into(), does: "The workflow continues.".into() },
            api::DecisionOption { label: "Stop".into(), does: "The run ends here.".into() },
        ],
        ..Default::default()
    }
}

/// Takes the default answer of decisions past their deadline, every half
/// minute.
pub fn spawn_sweeper(st: Arc<HeadState>) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = st.shutdown.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(30)) => {}
            }
            sweep(&st).await;
        }
    });
}

/// Decisions past their deadline take their default answer (else "no"),
/// and what waits on them gets it.
pub async fn sweep(st: &HeadState) {
    let due: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM decisions WHERE state IN ('open', 'snoozed') AND deadline IS NOT NULL AND deadline <= ?")
            .bind(now_ms())
            .fetch_all(&st.store.pool)
            .await
            .unwrap_or_default();
    for id in due {
        let Ok(Some(d)) = get(st, id).await else { continue };
        let reference: String =
            sqlx::query_scalar("SELECT ref FROM decisions WHERE id = ?").bind(id).fetch_one(&st.store.pool).await.unwrap_or_default();
        let option = d.default_answer.clone();
        if let Some(o) = &option
            && let Err(e) = act(st, &d, &reference, Some(o), &serde_json::Map::new(), "").await
        {
            warn!(decision = id, "taking the default answer: {e:#}");
        }
        let _ = record(st, id, "expired", &json!({"option": option}), "", "its deadline").await;
    }
    if let Err(e) = crate::agent_ops::sweep_placement_notices(st).await {
        warn!("delivering placement decision notices: {e:#}");
    }
    // A snoozed one whose time came since the last sweep waits on you again
    // (a little overlap: a ping too many is harmless, one missed isn't).
    let woke: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM decisions WHERE state = 'snoozed' AND snooze_until > ? AND snooze_until <= ?")
        .bind(now_ms() - 35_000)
        .bind(now_ms())
        .fetch_one(&st.store.pool)
        .await
        .unwrap_or(0);
    if woke > 0 {
        st.attention.changed();
    }
}

/// Starts a session to help you settle a decision: on the worker its
/// context names, else the first one online; in its realm, with its prompt.
pub async fn start_session(st: &HeadState, id: i64) -> anyhow::Result<api::Session> {
    let d = get(st, id).await?.ok_or_else(|| not_found("no such decision"))?;
    let workers = st.store.workers().await?;
    let online: Vec<_> = workers
        .iter()
        .filter(|w| {
            w.revoked_at.is_none()
                && w.role != "memex"
                && w.role != "head"
                && w.id.parse().ok().is_some_and(|id| st.registry.get(id).is_some())
        })
        .collect();
    let wanted = d.context["worker"].as_str().unwrap_or("");
    let worker = online
        .iter()
        .find(|w| !wanted.is_empty() && (w.name == wanted || w.id == wanted))
        .or_else(|| online.first())
        .ok_or_else(|| bad_request("no worker is online to work on it"))?;
    let template = crate::prompts::get(st, "todo.session", &d.realm).await;
    let (id_text, context) = (d.id.to_string(), serde_json::to_string_pretty(&d.context).unwrap_or_default());
    let prompt = c6_api::prompts::fill(
        &template,
        &[("id", &id_text), ("kind", &d.kind), ("title", &d.title), ("detail", &d.document), ("context", &context)],
    );
    let req: api::CreateSession = serde_json::from_value(json!({
        "worker_id": worker.id, "cwd": "", "connection_id": "", "model": "", "realm": d.realm,
        "prompt": prompt, "title": format!("Decision: {}", crate::util_clip(&d.title, 60)), "labels": ["decision"],
    }))?;
    let session = crate::sessions::create(st, req).await?;
    let mut sessions = d.sessions.clone();
    sessions.push(session.id.clone());
    sqlx::query("UPDATE decisions SET sessions = ?, updated_at = ? WHERE id = ?")
        .bind(serde_json::to_string(&sessions)?)
        .bind(now_ms())
        .bind(id)
        .execute(&st.store.pool)
        .await?;
    st.registry.bump();
    Ok(session)
}

/// An agent's calls, in its session's realm: raise something for later
/// (`todo`), settle what it was started for (`todo_resolve`), or ask and
/// carry on (`decision`: the answer comes back as a message).
pub async fn from_session(st: &HeadState, session_id: &str, what: &str, params: &Value) -> anyhow::Result<Value> {
    let realm = crate::realms::of_session(st, session_id).await?.unwrap_or_else(|| crate::realms::HOME.to_owned());
    match what {
        "todo" | "decision" => {
            let mut d: api::DecisionIn = serde_json::from_value(params.clone()).map_err(|e| bad_request(format!("{e}")))?;
            d.source = format!("session:{session_id}");
            if let Some(m) = params["deadline_minutes"].as_i64().filter(|m| *m > 0) {
                d.deadline = Some(now_ms() + m * 60_000);
            }
            let mut ctx = if d.context.is_object() { d.context.clone() } else { json!({}) };
            ctx["session"] = json!(session_id);
            d.context = ctx;
            if what == "decision" && !d.options.is_empty() && d.kind == "question" {
                d.kind = "choose".into();
            }
            let reference = if what == "decision" { format!("session:{session_id}:{}", uuid::Uuid::now_v7()) } else { String::new() };
            let decision = open(st, &d, &realm, &reference).await?;
            Ok(json!({"id": decision.id, "count": decision.count}))
        }
        "todo_resolve" => {
            let id = params["id"].as_i64().ok_or_else(|| bad_request("id is required"))?;
            let d = get(st, id).await?.filter(|d| d.realm == realm).ok_or_else(|| not_found("no such decision"))?;
            if d.waiting {
                return Err(bad_request("something waits on this decision; the user answers it"));
            }
            let note = params["resolution"].as_str().unwrap_or("").trim().to_owned();
            record(st, id, "answered", &json!({"option": Value::Null}), &note, &format!("session:{session_id}")).await?;
            Ok(json!({"id": id, "state": "answered"}))
        }
        other => Err(bad_request(format!("a worker may not call session.{other}"))),
    }
}

/// Read evidence from the existing conversation and decisions; the agent
/// must still interpret the user's words or selected option in context.
pub(crate) async fn push_approval(st: &HeadState, session: &crate::store::SessionRow, p: &Value) -> anyhow::Result<Value> {
    const RECENT_MESSAGES: usize = 12;
    const OLDER_EXACT_MESSAGES: usize = 4;
    const MESSAGE_CHARS: usize = 2500;
    let field = |name: &str, max: usize| {
        p[name]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= max && !s.chars().any(|c| c.is_whitespace() || c.is_control() || c == '`'))
            .ok_or_else(|| bad_request(format!("{name} must be a single nonempty value")))
    };
    let repository = field("repository", 512)?;
    let branch = field("branch", 255)?;
    let sha = field("sha", 64)?;
    if branch == "refs/heads/" {
        return Err(bad_request("use a destination branch name"));
    }
    if !matches!(sha.len(), 40 | 64) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad_request("use the full commit SHA (40 or 64 hexadecimal characters)"));
    }
    let sha = sha.to_ascii_lowercase();
    let root: Option<String> = sqlx::query_scalar(
        "WITH RECURSIVE ancestors(id, parent_id) AS (
           SELECT id, parent_id FROM sessions WHERE id = ?1 AND realm = ?2
           UNION SELECT s.id, s.parent_id FROM sessions s JOIN ancestors a ON s.id = a.parent_id WHERE s.realm = ?2
         ) SELECT id FROM ancestors WHERE parent_id IS NULL",
    )
    .bind(&session.id)
    .bind(&session.realm)
    .fetch_optional(&st.store.pool)
    .await?;

    let mut messages = Vec::new();
    let mut decisions = Vec::new();
    let mut root_context_bounded = false;
    if let Some(root) = &root {
        let mut older_exact = 0;
        for e in st.store.effective_events(root).await?.into_iter().rev() {
            if let Some(session_event::Kind::User(u)) = e.kind
                && u.human_origin
                && u.api_origin.is_none()
                && u.from_session_id.is_empty()
                && u.delegated_by.is_empty()
                && u.command.is_empty()
                && u.blocked.is_empty()
                && u.task_notice.is_none()
            {
                let exact_branch_sha = exact_branch(&u.text, branch) && exact_token(&u.text.to_ascii_lowercase(), &sha);
                let recent = messages.len() < RECENT_MESSAGES;
                root_context_bounded |= !recent;
                if !recent && !exact_branch_sha {
                    continue;
                }
                let mut chars = u.text.chars();
                let text: String = chars.by_ref().take(MESSAGE_CHARS).collect();
                messages.push(json!({"seq": e.seq, "at": e.ts_ms, "text": text, "recent": recent,
                    "exact_branch_sha": exact_branch_sha, "truncated": chars.next().is_some()}));
                if !recent {
                    older_exact += 1;
                    if older_exact == OLDER_EXACT_MESSAGES {
                        break;
                    }
                }
            }
        }
        // `source` and context on generic HTTP-created cards are caller
        // supplied. The reference is assigned only by the session route.
        let rows = sqlx::query(
            "WITH RECURSIVE tree(id) AS (
               SELECT ?1 UNION SELECT s.id FROM sessions s JOIN tree t ON s.parent_id = t.id WHERE s.realm = ?2
             )
             SELECT d.*, t.id AS source_session, json_extract(d.answer, '$._browser_note') AS browser_note FROM decisions d JOIN tree t
               ON d.source = 'session:' || t.id AND instr(d.ref, 'session:' || t.id || ':') = 1
             WHERE d.realm = ?2 AND d.state = 'answered' AND json_type(d.answer, '$._browser_note') = 'text'
               AND (instr(lower(d.title), ?3) > 0 OR instr(lower(d.document), ?3) > 0)
             ORDER BY d.answered_at DESC, d.id DESC",
        )
        .bind(root)
        .bind(&session.realm)
        .bind(&sha)
        .fetch_all(&st.store.pool)
        .await?;
        for row in rows {
            let d = decision_of(&row);
            if (exact_branch(&d.title, branch) || exact_branch(&d.document, branch))
                && (exact_token(&d.title.to_ascii_lowercase(), &sha) || exact_token(&d.document.to_ascii_lowercase(), &sha))
            {
                decisions.push(json!({"session": row.get::<String, _>("source_session"), "id": d.id, "at": d.answered_at,
                    "title": d.title, "document": d.document, "options": d.options,
                    "option": d.answer.as_ref().and_then(|a| a["option"].as_str()), "answer_text": row.get::<Option<String>, _>("browser_note")}));
            }
        }
    }
    Ok(json!({"root": root, "repository": repository, "branch": branch, "sha": sha, "root_user_messages": messages,
            "root_context_bounded": root_context_bounded, "user_answered_decisions": decisions}))
}

fn exact_token(text: &str, token: &str) -> bool {
    let boundary = |c: char| !c.is_alphanumeric() && !matches!(c, '_' | '-' | '/' | '.');
    text.match_indices(token).any(|(start, _)| {
        let after = &text[start + token.len()..];
        let after = after.strip_prefix('.').filter(|s| s.chars().next().is_none_or(char::is_whitespace)).unwrap_or(after);
        text[..start].chars().next_back().is_none_or(boundary) && after.chars().next().is_none_or(boundary)
    })
}

fn exact_branch(text: &str, branch: &str) -> bool {
    let short = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    exact_token(text, short) || exact_token(text, &format!("refs/heads/{short}"))
}

/// A task card's answers (docs/task-cards.md §4).
pub const TASK_START: &str = "Start it";
pub const TASK_HERE: &str = "Do it here";
pub const TASK_TO_WORK: &str = "Add to this work";
pub const TASK_TO_NEW_WORK: &str = "Add as new work";
pub const TASK_TO_WORK_PREFIX: &str = "Add to work:";

/// An agent proposes a task for a separate session, or withdraws one
/// (docs/task-cards.md): a card in its session and in Decisions.
pub async fn task_card(st: &HeadState, session_id: &str, what: &str, params: &Value) -> anyhow::Result<Value> {
    let realm = crate::realms::of_session(st, session_id).await?.unwrap_or_else(|| crate::realms::HOME.to_owned());
    let prefix = format!("task:{session_id}:");
    if what == "task_withdraw" {
        let id = params["id"].as_i64().ok_or_else(|| bad_request("id is required"))?;
        let reference: Option<String> =
            sqlx::query_scalar("SELECT ref FROM decisions WHERE id = ?").bind(id).fetch_optional(&st.store.pool).await?;
        let reference =
            reference.filter(|r| r.starts_with(&prefix)).ok_or_else(|| not_found("no open task card of this session by that id"))?;
        let d = get(st, id).await?.ok_or_else(|| not_found("no such task card"))?;
        if d.state == "answered" {
            let option = d.answer.as_ref().and_then(|a| a["option"].as_str()).unwrap_or("(no option)");
            return Ok(json!({"id": id, "message": format!("task card #{id} already closed: {option}, nothing to do")}));
        }
        if !matches!(d.state.as_str(), "open" | "snoozed") {
            return Err(bad_request(format!("Task card #{id} was already {}.", d.state)));
        }
        let why = params["why"].as_str().unwrap_or("").trim().to_owned();
        settle_ref(st, &reference, "withdrawn", json!({"why": why}), &format!("session:{session_id}")).await;
        return Ok(json!({"id": id}));
    }
    let s = |k: &str| params[k].as_str().unwrap_or("").trim().to_owned();
    let (title, why, prompt) = (s("title"), s("why"), s("prompt"));
    if title.is_empty() || prompt.is_empty() {
        return Err(bad_request("a task card has a title and a prompt"));
    }
    // The same title, still open in this session: the same card.
    let same: Option<(i64, i64)> = sqlx::query_as(
        "SELECT id, count FROM decisions WHERE ref LIKE ? AND title = ? AND state IN ('open', 'snoozed') ORDER BY id LIMIT 1",
    )
    .bind(format!("{prefix}%"))
    .bind(&title)
    .fetch_optional(&st.store.pool)
    .await?;
    if let Some((id, count)) = same {
        sqlx::query("UPDATE decisions SET count = count + 1, updated_at = ? WHERE id = ?")
            .bind(now_ms())
            .bind(id)
            .execute(&st.store.pool)
            .await?;
        return Ok(json!({"id": id, "count": count + 1}));
    }
    let row = st.store.session(session_id).await?.ok_or_else(|| not_found("no such session"))?;
    // Where it worked: its folder, or the repository its worktree came from.
    let started = st.store.events_after(session_id, 0, 1).await?.into_iter().find_map(|e| match e.kind {
        Some(session_event::Kind::Started(s)) => Some(s),
        _ => None,
    });
    let in_worktree = started.as_ref().is_some_and(|s| !s.worktree_branch.is_empty());
    let folder = match started.as_ref() {
        Some(s) if in_worktree && !s.repo_root.is_empty() => s.repo_root.clone(),
        Some(s) => s.cwd.clone(),
        None => row.cwd.clone(),
    };
    let worktree = params["worktree"].as_bool().unwrap_or(in_worktree);
    let labels: Vec<String> = params["labels"].as_array().into_iter().flatten().filter_map(|l| l.as_str().map(str::to_owned)).collect();
    let d = api::DecisionIn {
        kind: "task".into(),
        title,
        document: why,
        context: json!({"session": session_id, "prompt": prompt, "worker": row.worker_id, "cwd": folder, "ssh": row.ssh_target,
            "worktree": worktree, "labels": labels}),
        source: format!("session:{session_id}"),
        priority: "low".into(),
        group: "Suggested tasks".into(),
        options: vec![
            api::DecisionOption { label: TASK_START.into(), does: "A new session does it, with the prompt below.".into() },
            api::DecisionOption {
                label: TASK_HERE.into(),
                does: "The session that proposed it does it, after what it's doing now.".into(),
            },
            api::DecisionOption {
                label: TASK_TO_WORK.into(),
                does: "A to-do in the session's work, to pick up later (new work if the session belongs to none).".into(),
            },
            api::DecisionOption { label: TASK_TO_NEW_WORK.into(), does: "A new piece of work holding this to-do.".into() },
            api::DecisionOption { label: "Not now".into(), does: "The card goes away.".into() },
        ],
        ..Default::default()
    };
    let decision = open(st, &d, &realm, &format!("{prefix}{}", uuid::Uuid::now_v7())).await?;
    Ok(json!({"id": decision.id, "count": decision.count}))
}

/// How many task cards or to-dos start together at most
/// (docs/batch-starts.md §4).
pub const MAX_BATCH: usize = 10;

/// Open task cards `ids`, checked to be startable together: 2 to
/// [`MAX_BATCH`], each visible to `caller`, all in the same place (realm,
/// worker, folder, SSH target).
async fn batch_cards(st: &HeadState, ids: &[i64], caller: &Caller) -> anyhow::Result<Vec<api::Decision>> {
    let mut seen = std::collections::HashSet::new();
    if ids.len() < 2 || ids.len() > MAX_BATCH || !ids.iter().all(|i| seen.insert(*i)) {
        return Err(bad_request(format!("choose 2 to {MAX_BATCH} different task cards")));
    }
    let mut cards = Vec::new();
    for &id in ids {
        let d = get(st, id).await?.filter(|d| caller.sees(&d.realm)).ok_or_else(|| not_found(format!("no task card #{id}")))?;
        let reference: String = sqlx::query_scalar("SELECT ref FROM decisions WHERE id = ?").bind(id).fetch_one(&st.store.pool).await?;
        if d.kind != "task" || !reference.starts_with("task:") {
            return Err(bad_request(format!("#{id} is not a task card")));
        }
        if !matches!(d.state.as_str(), "open" | "snoozed") {
            return Err(bad_request(format!("task card #{id} is already {}", d.state)));
        }
        cards.push(d);
    }
    let place = |d: &api::Decision| {
        let c = &d.context;
        (
            d.realm.clone(),
            c["worker"].as_str().unwrap_or("").to_owned(),
            c["cwd"].as_str().unwrap_or("").to_owned(),
            c["ssh"].as_str().unwrap_or("").to_owned(),
        )
    };
    if cards.iter().any(|d| place(d) != place(&cards[0])) {
        return Err(bad_request("these task cards would run in different places: start together only those in the same folder"));
    }
    Ok(cards)
}

/// Starts several task cards together (docs/batch-starts.md §3): `how`
/// "start" in one new session (by `session.task_batch`), or "here" in the
/// session that proposed them all. Each card is answered once, and each
/// proposing session hears once about its cards. Nothing is answered if
/// the start fails. Returns the new session's id, for "start".
pub async fn task_batch(st: &HeadState, ids: &[i64], how: &str, caller: &Caller, via: &str) -> anyhow::Result<Option<String>> {
    if ids.len() < 2 || ids.len() > MAX_BATCH {
        return Err(bad_request(format!("choose 2 to {MAX_BATCH} different task cards")));
    }
    // A stable order avoids deadlocks between overlapping batches; dedup
    // before locking, leaving batch_cards to reject repeated selections.
    let mut lock_ids = ids.to_vec();
    lock_ids.sort_unstable();
    lock_ids.dedup();
    let mut _guards = Vec::with_capacity(lock_ids.len());
    for id in lock_ids {
        _guards.push(crate::card_chat::lock(st, id).await);
    }
    let cards = batch_cards(st, ids, caller).await?;
    let list = |d: &api::Decision| format!("#{} {:?}", d.id, d.title);
    let proposers: Vec<String> = {
        let mut v: Vec<String> = Vec::new();
        for d in &cards {
            let s = d.context["session"].as_str().unwrap_or("").to_owned();
            if !s.is_empty() && !v.contains(&s) {
                v.push(s);
            }
        }
        v
    };
    match how {
        "start" => {
            let tasks = cards
                .iter()
                .enumerate()
                .map(|(i, d)| {
                    format!("{}. {} (task card #{})\n{}", i + 1, d.title, d.id, d.context["prompt"].as_str().unwrap_or("").trim())
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            let template = crate::prompts::get(st, "session.task_batch", &cards[0].realm).await;
            let prompt = api::prompts::fill(&template, &[("tasks", &tasks)]);
            let title = format!("{} + {} more", cards[0].title, cards.len() - 1);
            let worktree = cards.iter().any(|d| d.context["worktree"].as_bool().unwrap_or(false));
            let session = start_task_with(st, &cards[0], &prompt, &title, &proposers, worktree).await?;
            let answer = json!({"option": TASK_START, "values": {}});
            for d in &cards {
                if d.id != cards[0].id {
                    let mut sessions = d.sessions.clone();
                    sessions.push(session.clone());
                    sqlx::query("UPDATE decisions SET sessions = ? WHERE id = ?")
                        .bind(serde_json::to_string(&sessions)?)
                        .bind(d.id)
                        .execute(&st.store.pool)
                        .await?;
                }
                record(st, d.id, "answered", &answer, "", via).await?;
            }
            for p in &proposers {
                let mine: Vec<String> = cards.iter().filter(|d| d.context["session"].as_str() == Some(p)).map(list).collect();
                let text = format!("Start session: task cards {} (together). session:{session}", mine.join(", "));
                if let Err(e) = crate::sessions::card_answer(st, p, text).await {
                    warn!(%p, "telling the session about its task cards: {e:#}");
                }
            }
            info!(cards = ?ids, %session, "task cards started together");
            Ok(Some(session))
        }
        "here" => {
            let [session] = proposers.as_slice() else {
                return Err(bad_request("Do them here needs task cards all from one session"));
            };
            let tasks = cards
                .iter()
                .map(|d| format!("Task card #{}: {}\n{}", d.id, d.title, d.context["prompt"].as_str().unwrap_or("").trim()))
                .collect::<Vec<_>>()
                .join("\n\n");
            let text = format!(
                "Do these tasks you proposed here, in this session, in this order ({}).\n\n\
                 These task cards are already closed as Do it here; nothing more is needed from you to close or withdraw them.\n\n{tasks}",
                cards.iter().map(list).collect::<Vec<_>>().join(", ")
            );
            crate::sessions::task_card_input(st, session, text, "").await?;
            let answer = json!({"option": TASK_HERE, "values": {}});
            for d in &cards {
                record(st, d.id, "answered", &answer, "", via).await?;
            }
            Ok(None)
        }
        other => Err(bad_request(format!("{other:?}: start or here"))),
    }
}

/// The button sends your answer as a message; a closed proposer cannot
/// prevent the card's action from succeeding.
async fn task_answer_message(st: &HeadState, d: &api::Decision, text: String) {
    if let Some(session) = d.context["session"].as_str()
        && let Err(e) = crate::sessions::card_answer(st, session, text).await
    {
        warn!(decision = d.id, %session, "telling the session about its task card: {e:#}");
    }
}

/// "Do it here": the card's task, as a message to the session that
/// proposed it (queued behind its current turn).
async fn do_task_here(st: &HeadState, d: &api::Decision) -> anyhow::Result<()> {
    let session = d.context["session"].as_str().ok_or_else(|| bad_request("the card names no session"))?;
    let text = format!(
        "Do the task you proposed here, in this session (task card #{}: {}).\n\n\
         This task card is already closed as Do it here; nothing more is needed from you to close or withdraw it.\n\n{}",
        d.id,
        d.title,
        d.context["prompt"].as_str().unwrap_or("").trim()
    );
    crate::sessions::task_card_input(st, session, text, "").await?;
    info!(decision = d.id, %session, "task card done in its session");
    Ok(())
}

/// "Start it": a session that does the card's task, where its session worked.
/// A task card's labels a new session can take. An agent may copy automatic
/// ones (`folder:`, `worker:`…) from its own session, and the session sets those itself.
fn card_labels(labels: &Value) -> Vec<String> {
    labels
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l.as_str())
        .filter(|l| c6_api::labels::check_user_label(l).is_ok())
        .map(str::to_owned)
        .collect()
}

async fn start_task(st: &HeadState, d: &api::Decision) -> anyhow::Result<String> {
    let c = &d.context;
    let prompt = c["prompt"].as_str().unwrap_or("").to_owned();
    start_task_with(st, d, &prompt, &d.title, &[], c["worktree"].as_bool().unwrap_or(false)).await
}

/// Starts a session where card `d`'s session worked, on `prompt`, titled
/// `title`, labelled also `from` each of `also` (other proposing sessions).
async fn start_task_with(
    st: &HeadState,
    d: &api::Decision,
    prompt: &str,
    title: &str,
    also: &[String],
    worktree: bool,
) -> anyhow::Result<String> {
    let c = &d.context;
    let s = |k: &str| c[k].as_str().unwrap_or("").to_owned();
    let workers = st.store.workers().await?;
    let online = |w: &&crate::store::WorkerRow| {
        w.revoked_at.is_none() && w.role == "worker" && w.id.parse().ok().is_some_and(|id| st.registry.get(id).is_some())
    };
    let worker = workers
        .iter()
        .filter(online)
        .find(|w| w.id == s("worker"))
        .or_else(|| workers.iter().find(online))
        .ok_or_else(|| bad_request("no worker is online to start it"))?;
    let mut labels = card_labels(&c["labels"]);
    labels.extend(["task-card".to_owned(), format!("from:{}", s("session"))]);
    for other in also {
        let l = format!("from:{other}");
        if !labels.contains(&l) {
            labels.push(l);
        }
    }
    let mut req: api::CreateSession = serde_json::from_value(json!({
        "worker_id": worker.id, "cwd": s("cwd"), "connection_id": "", "model": "", "realm": d.realm,
        "ssh": if s("ssh").is_empty() { Value::Null } else { json!(s("ssh")) },
        "worktree": worktree,
        "prompt": prompt, "title": title, "labels": labels,
    }))?;
    // A card raised in some work's session starts as that work does: back
    // in its worktree, or with its template (docs/dev-starts.md §4).
    let mut work = crate::work::holding(st, &format!("session:{}", s("session"))).await?.into_iter().next();
    let mut planned = false;
    if let Some(w) = &work {
        let q = api::starts::StartQuery { work: w.clone(), text: title.to_owned(), ..Default::default() };
        match crate::starts::plan(st, &Caller::root(), &q).await {
            Ok(p) if (p.reuse || !p.template.is_empty()) && !p.offline && p.worker_id.is_some() => {
                req.worker_id = p.worker_id.unwrap_or(req.worker_id);
                req.cwd = p.cwd;
                req.ssh = None;
                req.worktree = p.worktree;
                req.worktree_options = p.worktree.then_some(p.options);
                req.connection_id = p.connection_id;
                req.model = p.model;
                req.effort = Some(p.effort).filter(|e| !e.is_empty());
                req.labels.extend(p.labels);
                planned = true;
            }
            Ok(_) => {}
            Err(e) => warn!(decision = d.id, "planning its start: {e:#}"),
        }
    }
    let session = crate::sessions::create_from_task_card(st, req).await?;
    // It joins that work only when it starts as the work does.
    if !planned {
        work = None;
    }
    if let Some(w) = &work {
        crate::work::on_new_session(st, &session, Some(w), &[], prompt, &[]).await;
        crate::starts::record_place(st, &session.id).await;
    }
    let mut sessions = d.sessions.clone();
    sessions.push(session.id.clone());
    sqlx::query("UPDATE decisions SET sessions = ?, updated_at = ? WHERE id = ?")
        .bind(serde_json::to_string(&sessions)?)
        .bind(now_ms())
        .bind(d.id)
        .execute(&st.store.pool)
        .await?;
    info!(decision = d.id, session = %session.id, "task card started");
    Ok(session.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn question_head() -> (tempfile::TempDir, crate::Head) {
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
        sqlx::query(
            "INSERT INTO sessions (id, worker_id, title, cwd, connection_id, model, status, created_at, updated_at, realm) \
             VALUES ('session', ?, 'Asking agent', '', 'c', 'm', 'idle', 0, 0, ?)",
        )
        .bind(c6_core::WorkerId::new().to_string())
        .bind(crate::realms::HOME)
        .execute(&head.state.store.pool)
        .await
        .unwrap();
        (dir, head)
    }

    #[tokio::test]
    async fn push_approval_requires_a_matching_user_answer_in_the_session_tree() {
        let (_dir, head) = question_head().await;
        let st = &head.state;
        let root = st.store.session("session").await.unwrap().unwrap();
        let worker = root.worker_id.parse::<c6_core::WorkerId>().unwrap();
        for (id, parent, realm) in [
            ("child", Some("session"), crate::realms::HOME),
            ("grandchild", Some("child"), crate::realms::HOME),
            ("integrator", Some("session"), crate::realms::HOME),
            ("unrelated", None, crate::realms::HOME),
            ("other-realm", Some("session"), "test-other"),
        ] {
            sqlx::query(
                "INSERT INTO sessions (id, parent_id, realm, worker_id, title, cwd, connection_id, model, status, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, '', 'c', 'm', 'idle', 0, 0)",
            )
            .bind(id)
            .bind(parent)
            .bind(realm)
            .bind(&root.worker_id)
            .bind(id)
            .execute(&st.store.pool)
            .await
            .unwrap();
        }
        let repo = "https://example.org/acme/widget.git";
        let branch = "integration";
        let sha = "a".repeat(40);
        let input = |session: &str, branch: &str, sha: &str| json!({"session_id": session, "push_approval": {"repository": repo, "branch": branch, "sha": sha}});
        let rpc = |p| crate::fabric::handle(st, worker, "session.decision", p);
        let check = |session: &str| rpc(input(session, branch, &sha));
        let approval = api::DecisionAnswer { option: Some("Go ahead".into()), note: "Only this commit".into(), ..Default::default() };
        let request = json!({"title": "Approve this push?", "document": format!("Push `{sha}` to `{branch}` in `{repo}`?"),
            "options": [{"label": "Go ahead"}, {"label": "Wait"}]});
        st.store.set_archived(&root.id, true).await.unwrap();
        let token_card = from_session(st, "session", "decision", &request).await.unwrap()["id"].as_i64().unwrap();
        let token = Caller { api_token_name: Some("carbon6".into()), ..Caller::in_realm(crate::realms::HOME) };
        answer_as(st, token_card, &approval, "carbon6", Some(&token)).await.unwrap();
        assert_eq!(check("grandchild").await.unwrap()["user_answered_decisions"], json!([]));

        let text = format!("I approve pushing {sha} to {branch} in {repo}.");
        let event = |seq, text: &str, human_origin, from_session_id: &str| SessionEvent {
            seq,
            ts_ms: seq as i64,
            kind: Some(session_event::Kind::User(c6_proto::UserMessage {
                text: text.into(),
                human_origin,
                from_session_id: from_session_id.into(),
                ..Default::default()
            })),
        };
        let approve = "Push the branch so I can start CI.";
        let withdraw = "Stop, do not push.";
        crate::store::tests::insert_events(
            &st.store,
            "session",
            &[
                event(1, &text, false, ""),
                event(2, approve, true, ""),
                event(3, &text, true, "child"),
                event(4, &text, true, ""),
                event(5, withdraw, true, ""),
            ],
        )
        .await;
        let expected_chat = json!([
            {"seq": 5, "at": 5, "text": withdraw, "recent": true, "exact_branch_sha": false, "truncated": false},
            {"seq": 4, "at": 4, "text": text, "recent": true, "exact_branch_sha": true, "truncated": false},
            {"seq": 2, "at": 2, "text": approve, "recent": true, "exact_branch_sha": false, "truncated": false}
        ]);
        let direct = check("grandchild").await.unwrap();
        assert_eq!(direct["root_user_messages"], expected_chat);
        assert_eq!(direct["user_answered_decisions"], json!([]));

        // An ordinary decision asked in a sibling, answered on the Decisions page.
        let id = from_session(st, "integrator", "decision", &request).await.unwrap()["id"].as_i64().unwrap();
        let url = format!("http://127.0.0.1:{}/api/v1/decisions/{id}/answer", head.ui_addrs[0].port());
        let response = reqwest::Client::new().post(url).header("x-c6-realm", crate::realms::HOME).json(&approval).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        edit(st, id, &api::DecisionEdit { note: Some("Editable card note".into()), ..Default::default() }).await.unwrap();
        let result = check("grandchild").await.unwrap();
        assert_eq!(result["root"], "session");
        assert_eq!(result["root_user_messages"], expected_chat);
        let decisions = result["user_answered_decisions"].as_array().unwrap();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0]["session"], "integrator");
        assert_eq!(decisions[0]["id"], id);
        assert_eq!(decisions[0]["option"], "Go ahead");
        assert_eq!(decisions[0]["answer_text"], "Only this commit");
        for result in [check("unrelated").await.unwrap(), check("other-realm").await.unwrap()] {
            assert_eq!(result["root_user_messages"], json!([]));
            assert_eq!(result["user_answered_decisions"], json!([]));
        }
        for result in
            [rpc(input("child", "other-branch", &sha)).await.unwrap(), rpc(input("child", branch, &"b".repeat(40))).await.unwrap()]
        {
            let chat = result["root_user_messages"].as_array().unwrap();
            assert_eq!(chat.len(), 3);
            assert!(chat.iter().all(|m| m["exact_branch_sha"] == false));
            assert_eq!(result["user_answered_decisions"], json!([]));
        }
        let later: Vec<_> = (6..=20).map(|seq| event(seq, "A separate message.", true, "")).collect();
        crate::store::tests::insert_events(&st.store, "session", &later).await;
        let bounded = check("grandchild").await.unwrap();
        assert_eq!(bounded["root_context_bounded"], true);
        let chat = bounded["root_user_messages"].as_array().unwrap();
        assert_eq!(chat.len(), 13);
        assert_eq!(chat[12]["seq"], 4);
        assert_eq!(chat[12]["recent"], false);
        assert_eq!(chat[12]["exact_branch_sha"], true);
        assert!(rpc(input("child", branch, "abcdef")).await.is_err());
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn archived_question_answers_are_recorded_but_other_delivery_failures_stay_open() {
        let (_dir, head) = question_head().await;
        let st = &head.state;
        let http = reqwest::Client::new();
        let api = format!("http://127.0.0.1:{}/api/v1", head.ui_addrs[0].port());
        let card = from_session(
            st,
            "session",
            "decision",
            &json!({"title": "Which region?", "options": [{"label": "Keep"}],
                "form": [{"name": "region", "label": "Region", "required": true}]}),
        )
        .await
        .unwrap();
        let id = card["id"].as_i64().unwrap();
        assert!(st.store.set_archived("session", true).await.unwrap());
        let response = http
            .post(format!("{api}/decisions/{id}/answer"))
            .json(&json!({"option": "Keep", "values": {"region": "us-east"}, "note": "Leave staging here"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let answered: api::Decision = response.json().await.unwrap();
        assert_eq!(answered.state, "answered");
        assert_eq!(answered.answer, Some(json!({"option": "Keep", "values": {"region": "us-east"}})));
        assert_eq!(answered.note, "Leave staging here");
        assert_eq!(answered.answered_via, "carbon6");
        assert!(answered.answered_at.is_some());
        assert_eq!(get(st, id).await.unwrap().unwrap(), answered);
        assert_eq!(st.store.session("session").await.unwrap().unwrap().archived, 1);
        let commands: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM commands WHERE session_id = 'session'").fetch_one(&st.store.pool).await.unwrap();
        assert_eq!(commands, 0, "recording an answer must not enqueue input or unarchive its session");

        // A different bad request and a missing session must still fail,
        // rather than turning all question-delivery errors into warnings.
        st.store.set_archived("session", false).await.unwrap();
        sqlx::query("UPDATE sessions SET observed = 1 WHERE id = 'session'").execute(&st.store.pool).await.unwrap();
        for (session, status) in [("session", reqwest::StatusCode::BAD_REQUEST), ("missing", reqwest::StatusCode::NOT_FOUND)] {
            let card = from_session(st, session, "decision", &json!({"title": format!("Question from {session}")})).await.unwrap();
            let id = card["id"].as_i64().unwrap();
            let response = http.post(format!("{api}/decisions/{id}/answer")).json(&json!({"note": "An answer"})).send().await.unwrap();
            assert_eq!(response.status(), status);
            let pending = get(st, id).await.unwrap().unwrap();
            assert_eq!(pending.state, "open");
            assert!(pending.answer.is_none() && pending.answered_at.is_none());
        }
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn an_archived_task_refuses_do_it_here_but_can_still_be_put_away() {
        let (_dir, head) = question_head().await;
        let st = &head.state;
        let card = task_card(st, "session", "task_propose", &json!({"title": "Clean up", "prompt": "Remove dead code"})).await.unwrap();
        let id = card["id"].as_i64().unwrap();
        st.store.set_archived("session", true).await.unwrap();
        let http = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{}/api/v1/decisions/{id}/answer", head.ui_addrs[0].port());
        let response = http.post(&url).json(&json!({"option": TASK_HERE})).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        let error: api::ApiError = response.json().await.unwrap();
        assert_eq!(error.error, crate::sessions::ARCHIVED_INPUT_MESSAGE);
        assert_eq!(get(st, id).await.unwrap().unwrap().state, "open");
        let response = http.post(&url).json(&json!({"option": "Not now"})).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let answered: api::Decision = response.json().await.unwrap();
        assert_eq!(answered.state, "answered");
        assert_eq!(answered.answer.unwrap()["option"], "Not now");
        assert!(st.store.queued_inputs("session").await.unwrap().is_empty());
        head.shutdown().await.unwrap();
    }

    #[test]
    fn a_card_drops_automatic_labels_its_agent_copied() {
        let labels = json!(["vpn", "folder:~/projects/mainland-vpn", "worker:zmbp", "client:acme", 7]);
        assert_eq!(card_labels(&labels), ["vpn", "client:acme"]);
        assert!(card_labels(&Value::Null).is_empty());
    }
}
