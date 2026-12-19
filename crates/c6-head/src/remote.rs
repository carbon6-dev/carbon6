//! Remote subagents (docs/remote-subagents.md): sessions the head starts
//! from a template for another session's `Task` call, perhaps on another
//! worker. The head holds the link: it sends the subagent its parent's
//! messages, and the parent how each of the subagent's turns ended.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;

use c6_api as api;
use c6_core::WorkerId;
use c6_proto::{DelegationEnded, SessionCommand, SessionEvent, TurnEndReason, session_command, session_event};
use prost::Message;
use serde_json::{Value, json};
use tracing::warn;
use uuid::Uuid;

use crate::store::{NewCommand, SessionRow};
use crate::{HeadState, bad_request};

/// `session.subagent_<what>` from the worker of `parent`, its parent.
pub async fn for_session(st: &HeadState, parent: &SessionRow, what: &str, params: &Value) -> anyhow::Result<Value> {
    let s = |k: &str| params[k].as_str().unwrap_or_default().trim().to_owned();
    match what {
        "start" => {
            let (template, on, prompt, description, call_id) = (s("template"), s("on"), s("prompt"), s("description"), s("call_id"));
            if call_id.is_empty() || prompt.is_empty() {
                return Err(bad_request("call_id and prompt are required"));
            }
            let req = crate::templates::SubagentStart {
                template: &template,
                on: &on,
                prompt: &prompt,
                description: if description.is_empty() { &template } else { &description },
                call_id: &call_id,
                depth: params["depth"].as_u64().unwrap_or(0) as u32,
            };
            let (session, remote) = crate::templates::start_subagent(st, parent, &req).await?;
            Ok(json!({"child_session_id": session.id, "remote": remote, "connection_id": session.connection_id, "model": session.model,
                      "effort": session.effort.unwrap_or_default()}))
        }
        "continue" => {
            let to = s("to");
            let child = st.store.session(&to).await?.filter(|child| {
                child.parent_id.as_deref() == Some(parent.id.as_str())
                    && child.parent_call_id.is_some()
                    && child.worker_id == parent.worker_id
                    && child.incognito == parent.incognito
                    && child.remote_template.is_empty()
                    && child.status != "failed"
            });
            let child = child.ok_or_else(|| bad_request(format!("no local subagent {to:?} was started by this session")))?;
            if child.incognito {
                // Private children have no durable archive to clear.
                return Ok(json!({"unarchived": false, "note": null}));
            }
            let unarchived = crate::sessions::unarchive_to_continue(st, parent, &child).await?;
            Ok(json!({"unarchived": unarchived, "note": unarchived.then_some(crate::sessions::UNARCHIVED_CONTINUE_NOTE)}))
        }
        "message" => {
            let child = own_child(st, parent, &s("to")).await?;
            if child.observed || child.status == "failed" {
                return Err(bad_request("that subagent cannot accept messages"));
            }
            let (call_id, text) = (s("call_id"), s("message"));
            if text.is_empty() {
                return Err(bad_request("message is required"));
            }
            if child.archived != 0
                && let Some(why) = crate::usage::blocked(st, &child.all_labels(), &child.realm).await?
            {
                return Err(bad_request(format!("not sent: {why}")));
            }
            let req = api::SendMessage { text, ..Default::default() };
            let id = format!("continue-{}", Uuid::now_v7());
            // Every input owns a durable report obligation, including a
            // steer. The running snapshot can already be stale, and the
            // background task that owned the previous turn may have ended.
            // An ordinary steer has no waiter. A background SendMessage
            // owns its own report even when it joins an existing turn.
            let running = child.status == "running";
            if !running && child.status != "starting" {
                let limits = crate::sessions::subagent_limits(st, Some(&parent.realm)).await?;
                crate::templates::check_slots(st, parent, limits.max_running).await?;
            }
            let background = params["background"].as_str().is_some_and(|task| !task.trim().is_empty());
            let report_call = message_report_call(running, background, &call_id);
            if child.incognito {
                private_message(st, parent, &child, &id, report_call, &call_id, req.text)?;
                return Ok(json!({"running": running, "report_waiter": !report_call.is_empty(), "unarchived": false, "note": null}));
            }
            let unarchived = crate::sessions::unarchive_to_continue(st, parent, &child).await?;
            st.store.add_remote_delegation(&id, &child.id, &parent.id, report_call).await?;
            let input = c6_proto::UserInput { delegated_by: call_id.clone(), ..Default::default() };
            if let Err(e) = crate::sessions::send_input_with(st, &child.id, &req, id.clone(), input, false).await {
                st.store.delegation_reported(&id).await?;
                return Err(e);
            }
            Ok(json!({"running": running, "report_waiter": !report_call.is_empty(), "unarchived": unarchived,
                "note": unarchived.then_some(crate::sessions::UNARCHIVED_CONTINUE_NOTE)}))
        }
        "quiescent" => {
            let child = own_child(st, parent, &s("to")).await?;
            let timeout = quiescence_timeout(st, parent).await?;
            let check = confirm_quiescent(st, parent, &child, params["seal_contexts"] == true, timeout);
            tokio::time::timeout(timeout, check).await.map_err(|_| bad_request("child quiescence check timed out"))?
        }
        "interrupt" => {
            let child = own_child(st, parent, &s("to")).await?;
            if params["task_stop"] == true {
                let call = params["call_id"].as_str();
                let initial = call.is_some() && call == child.parent_call_id.as_deref();
                let args = json!({"session_id": child.id, "ownership_epoch": child.ownership_epoch, "call_id": call, "initial": initial});
                return st
                    .registry
                    .call(child.worker_id.parse()?, "session.stop_delegation", args, std::time::Duration::from_secs(10))
                    .await
                    .map_err(|e| bad_request(format!("stopping delegation: {e}")));
            }
            if params["wait_for_idle"] == true {
                let timeout = quiescence_timeout(st, parent).await?;
                // Subscribe before sending so even an immediate TurnEnded wakes us.
                let mut live = st.hub.subscribe(&child.id);
                let sent = crate::sessions::interrupt(st, &child.id).await?;
                if sent {
                    tokio::time::timeout(timeout, async {
                        while own_child(st, parent, &child.id).await?.status == "running" {
                            live.recv().await?;
                        }
                        Ok::<_, anyhow::Error>(())
                    })
                    .await
                    .map_err(|_| bad_request("timed out waiting for remote child to stop"))??;
                }
                return Ok(json!({"sent": sent}));
            }
            Ok(json!({"sent": crate::sessions::interrupt(st, &child.id).await?}))
        }
        "state" => {
            let child = own_child(st, parent, &s("to")).await?;
            let waiting = child.status == "idle" && has_counted_background(st, &child.id).await?;
            if params["recover"] == true && !child.incognito && matches!(child.status.as_str(), "idle" | "failed") {
                let call = s("call_id");
                // Never satisfy a new input with the previous turn's text.
                // The outbox and the retirement of its obligations commit together.
                flush_pending_turn(st, &child.id).await?;
                let state: Option<String> = sqlx::query_scalar("SELECT state FROM remote_delegations WHERE child_id = ? AND parent_id = ? AND call_id = ? ORDER BY created_at DESC, rowid DESC LIMIT 1")
                    .bind(&child.id).bind(&parent.id).bind(&call).fetch_optional(st.store.pool()).await?;
                if state.as_deref() == Some("reported") {
                    let data: Option<Vec<u8>> = sqlx::query_scalar("SELECT data FROM commands WHERE session_id = ? AND substr(id, 1, length(?)) = ? AND substr(id, -length(?)) = ? ORDER BY created_at DESC LIMIT 1")
                        .bind(&parent.id).bind(format!("subagent:{}:", child.id)).bind(format!("subagent:{}:", child.id))
                        .bind(format!(":{call}")).bind(format!(":{call}")).fetch_optional(st.store.pool()).await?;
                    if let Some(data) = data
                        && let Some(session_command::Kind::DelegationEnded(e)) = c6_proto::decode_stored_command(&data)?.kind
                        && e.call_id == call
                        && e.child_session_id == child.id
                    {
                        return Ok(json!({"ended":true,"reason":e.reason,"report":e.report,"digest":e.digest}));
                    }
                    return Ok(json!({"ended":true}));
                }
                if child.status == "failed" {
                    return Ok(json!({"ended":true}));
                }
            }
            // `running` describes the foreground turn, not whether the child
            // has more work. Keep the endpoint for older workers.
            let status = if waiting { "waiting" } else { child.status.as_str() };
            let background: Vec<String> = if child.incognito {
                st.private_delegations.0.lock().unwrap().get(&child.id).map(|c| c.background.iter().cloned().collect()).unwrap_or_default()
            } else {
                sqlx::query_scalar("SELECT task_id FROM running_tasks WHERE session_id = ?")
                    .bind(&child.id)
                    .fetch_all(st.store.pool())
                    .await?
            };
            let slot = matches!(child.status.as_str(), "starting" | "running") && turn_driver(st, &child).await? == s("call_id");
            Ok(
                json!({"running": child.status == "running", "status": status, "end_reason": child.end_reason, "background": background, "slot": slot}),
            )
        }
        "peek" => {
            let child = own_child(st, parent, &s("to")).await?;
            let status = state_of(st, &child).await?;
            Ok(json!({"text": digest(st, &child.id, status).await?}))
        }
        _ => Err(bad_request(format!("unknown method session.subagent_{what}"))),
    }
}

pub(crate) async fn turn_driver(st: &HeadState, child: &SessionRow) -> anyhow::Result<String> {
    let events = if child.incognito {
        st.store.events_after(&child.id, 0, i64::MAX).await?
    } else {
        st.store.since_last_turn(&child.id, child.last_seq as u64).await?
    };
    let start = events.iter().rposition(|e| matches!(e.kind, Some(session_event::Kind::TurnEnded(_)))).map_or(0, |i| i + 1);
    Ok(events[start..]
        .iter()
        .find_map(|e| match &e.kind {
            Some(session_event::Kind::User(u)) if !u.delegated_by.is_empty() => Some(u.delegated_by.clone()),
            _ => None,
        })
        .or_else(|| child.parent_call_id.clone())
        .unwrap_or_default())
}

pub(crate) const LOCAL_WAIT_PREFIX: &str = "subagent:local-wait:delegation:";

async fn quiescence_timeout(st: &HeadState, parent: &SessionRow) -> anyhow::Result<std::time::Duration> {
    let limits = crate::sessions::subagent_limits(st, Some(&parent.realm)).await?;
    Ok(std::time::Duration::from_secs(limits.remote_quiescence_timeout_seconds.clamp(1, 55).into()))
}

async fn check_child_record(st: &HeadState, child: &SessionRow) -> anyhow::Result<()> {
    anyhow::ensure!(!child.incognito, "private child has no durable stop record");
    anyhow::ensure!(child.status == "idle" && !child.end_reason.is_empty(), "child is {} or has no terminal turn", child.status);
    anyhow::ensure!(
        st.store.session_routable(&child.id, child.worker_id.parse()?, child.ownership_epoch).await?,
        "child ownership is changing"
    );
    let (tasks, commands, waits): (bool, bool, bool) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM running_tasks WHERE session_id = ?1),
                EXISTS(SELECT 1 FROM commands WHERE session_id = ?1 AND state IN ('pending', 'held')),
                EXISTS(SELECT 1 FROM remote_delegations WHERE (child_id = ?1 OR parent_id = ?1) AND state = 'waiting')",
    )
    .bind(&child.id)
    .fetch_one(st.store.pool())
    .await?;
    anyhow::ensure!(!tasks, "child has running background tasks");
    anyhow::ensure!(!commands, "child has pending or held commands");
    anyhow::ensure!(!waits, "child has open delegation waits");
    Ok(())
}

async fn confirm_quiescent(
    st: &HeadState,
    parent: &SessionRow,
    child: &SessionRow,
    seal: bool,
    timeout: std::time::Duration,
) -> anyhow::Result<Value> {
    check_child_record(st, child).await?;
    let params = json!({"session_id": child.id, "ownership_epoch": child.ownership_epoch, "seal_contexts": seal});
    let reply = st
        .registry
        .call(child.worker_id.parse()?, "session.quiescent", params, timeout)
        .await
        .map_err(|e| bad_request(format!("child worker {}: {e}", child.worker_id)))?;
    if reply["status"] == "confirmed" {
        // The worker may have walked several more machines. Don't accept a
        // stale confirmation after a new turn, new command or ownership change.
        let current = own_child(st, parent, &child.id).await?;
        anyhow::ensure!(
            current.worker_id == child.worker_id && current.ownership_epoch == child.ownership_epoch && current.last_seq == child.last_seq,
            "child changed during quiescence check"
        );
        check_child_record(st, &current).await?;
    }
    Ok(reply)
}

/// One of `parent`'s remote subagents, by session id.
async fn own_child(st: &HeadState, parent: &SessionRow, to: &str) -> anyhow::Result<SessionRow> {
    match st.store.session(to).await? {
        Some(c)
            if c.incognito == parent.incognito
                && c.realm == parent.realm
                && c.parent_id.as_deref() == Some(parent.id.as_str())
                && !c.remote_template.is_empty() =>
        {
            Ok(c)
        }
        _ => Err(bad_request(format!("no remote subagent {to:?} was started by this session"))),
    }
}

/// A subagent's state as its digest names it.
async fn state_of(st: &HeadState, s: &SessionRow) -> anyhow::Result<&'static str> {
    if s.status == "running" {
        return Ok("running");
    }
    if s.status == "idle" && has_counted_background(st, &s.id).await? {
        return Ok("waiting");
    }
    Ok(match s.end_reason.as_str() {
        "" => "not started",
        "completed" => "completed",
        "interrupted" => "interrupted",
        "worker_restarted" => "lost",
        _ => "failed",
    })
}

async fn has_counted_background(st: &HeadState, session_id: &str) -> anyhow::Result<bool> {
    if st.store.is_incognito(session_id) {
        return Ok(st.private_delegations.0.lock().unwrap().get(session_id).is_some_and(|child| !child.background.is_empty()));
    }
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM running_tasks WHERE session_id = ? AND counted = 1)")
        .bind(session_id)
        .fetch_one(st.store.pool())
        .await?)
}

/// Incognito excludes durable delivery, so these obligations live only as
/// long as the child. They never go through commands or remote_delegations.
#[derive(Default)]
pub(crate) struct PrivateDelegations(Mutex<HashMap<String, PrivateChild>>);

#[derive(Default)]
struct PrivateChild {
    create_id: String,
    pending: HashMap<String, String>,
    taken: HashSet<String>,
    background: HashSet<String>,
    seq: u64,
    ended: Option<(TurnEndReason, String)>,
    running: bool,
}

pub(crate) fn private_register_and_send(
    st: &HeadState,
    child: &SessionRow,
    create_id: &str,
    input_id: &str,
    worker: WorkerId,
    commands: Vec<SessionCommand>,
    trusted: bool,
) -> anyhow::Result<()> {
    anyhow::ensure!(child.incognito, "only incognito sessions can use live private dispatch");
    let mut live = st.private_delegations.0.lock().unwrap();
    if !child.remote_template.is_empty() {
        let (Some(parent_id), Some(call_id)) = (&child.parent_id, &child.parent_call_id) else {
            return Err(bad_request("private remote subagents require a parent call"));
        };
        if !st.store.incognito.get(parent_id).is_some_and(|row| row.incognito && row.realm == child.realm) {
            return Err(crate::forbidden("a private remote subagent requires a live incognito parent in its realm"));
        }
        live.insert(
            child.id.clone(),
            PrivateChild {
                create_id: create_id.into(),
                pending: HashMap::from([(input_id.into(), call_id.clone())]),
                ..Default::default()
            },
        );
    }
    st.store.incognito.insert_with_trust(child.clone(), trusted);
    if !st.registry.send_incognito(worker, commands) {
        live.remove(&child.id);
        st.store.incognito.erase_tree(&child.id);
        crate::sessions::stop_incognito_worker(st, worker, &child.id, child.ownership_epoch as u64);
        return Err(crate::conflict("incognito sessions require a connected worker that supports incognito"));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn private_pending(st: &HeadState, child: &str) -> bool {
    st.private_delegations.0.lock().unwrap().get(child).is_some_and(|entry| !entry.pending.is_empty())
}

fn private_message(
    st: &HeadState,
    parent: &SessionRow,
    child: &SessionRow,
    id: &str,
    report_call: &str,
    delegated_by: &str,
    text: String,
) -> anyhow::Result<()> {
    let mut live = st.private_delegations.0.lock().unwrap();
    let entry = live
        .get_mut(&child.id)
        .filter(|_| st.store.is_incognito(&child.id) && st.store.is_incognito(&parent.id))
        .ok_or_else(|| bad_request("that incognito delegation is no longer live"))?;
    if entry.pending.len() >= 64 {
        return Err(bad_request("that incognito subagent has too many pending inputs"));
    }
    let command = SessionCommand {
        command_id: id.into(),
        session_id: child.id.clone(),
        ownership_epoch: child.ownership_epoch as u64,
        kind: Some(session_command::Kind::Input(c6_proto::UserInput { text, delegated_by: delegated_by.into(), ..Default::default() })),
    };
    if !st.registry.send_incognito(child.worker_id.parse()?, vec![command]) {
        return Err(crate::conflict("the incognito subagent's worker is not available"));
    }
    entry.pending.insert(id.into(), report_call.into());
    st.store.incognito.touch(&child.id, c6_core::now_ms());
    Ok(())
}

fn private_report(st: &HeadState, child: &SessionRow, calls: impl IntoIterator<Item = String>, reason: TurnEndReason, report: &str) {
    let Some(parent) = child.parent_id.as_deref().and_then(|id| st.store.incognito.get(id)) else { return };
    if !child.incognito || !parent.incognito || parent.realm != child.realm {
        return;
    }
    let Ok(worker) = parent.worker_id.parse() else { return };
    let commands: Vec<_> = calls
        .into_iter()
        .collect::<HashSet<_>>()
        .into_iter()
        .map(|call_id| SessionCommand {
            command_id: format!("subagent:private:{}", Uuid::now_v7()),
            session_id: parent.id.clone(),
            ownership_epoch: parent.ownership_epoch as u64,
            kind: Some(session_command::Kind::DelegationEnded(DelegationEnded {
                wake: call_id.is_empty(),
                call_id,
                child_session_id: child.id.clone(),
                reason: reason as i32,
                report: report.into(),
                digest: if reason == TurnEndReason::Completed { String::new() } else { report.into() },
                task_notice: Some(c6_worker::task_report_notice(&child.title, &child.id, reason, report)),
                ..Default::default()
            })),
        })
        .collect();
    if !commands.is_empty() {
        st.registry.send_incognito(worker, commands);
    }
}

pub(crate) fn private_events(st: &HeadState, id: &str, events: &[SessionEvent]) {
    let Some(child) = st.store.incognito.get(id) else { return };
    let mut live = st.private_delegations.0.lock().unwrap();
    let Some(entry) = live.get_mut(id) else { return };
    let history = st.store.incognito.events(id, 0, usize::MAX).unwrap_or_default();
    for event in events {
        if event.seq <= entry.seq {
            continue;
        }
        entry.seq = event.seq;
        use session_event::Kind;
        let should_flush = match &event.kind {
            Some(Kind::User(u)) if entry.pending.contains_key(&u.command_id) => {
                if u.blocked.is_empty() {
                    entry.taken.insert(u.command_id.clone());
                } else if let Some(call) = entry.pending.remove(&u.command_id) {
                    private_report(st, &child, [call], TurnEndReason::Error, "The incognito subagent could not take its input.");
                }
                false
            }
            Some(Kind::TurnStarted(_)) => {
                entry.running = true;
                false
            }
            Some(Kind::TurnEnded(turn)) => {
                entry.running = false;
                let start =
                    history.iter().rev().find(|e| e.seq < event.seq && matches!(e.kind, Some(Kind::TurnEnded(_)))).map_or(0, |e| e.seq);
                let log: Vec<_> = history.iter().filter(|e| e.seq > start && e.seq <= event.seq).cloned().collect();
                let continued: Vec<_> = entry.taken.iter().filter(|id| id.starts_with("continue-")).cloned().collect();
                if !continued.is_empty() {
                    let mut calls = Vec::new();
                    for id in continued {
                        entry.taken.remove(&id);
                        if let Some(call) = entry.pending.remove(&id) {
                            calls.push(call);
                        }
                    }
                    private_report(
                        st,
                        &child,
                        calls,
                        TurnEndReason::try_from(turn.reason).unwrap_or_default(),
                        &c6_worker::final_assistant_report(&log),
                    );
                }
                if log.iter().any(|e| matches!(&e.kind, Some(Kind::User(u)) if u.command == "task-notification")) && entry.taken.is_empty()
                {
                    private_report(
                        st,
                        &child,
                        [String::new()],
                        TurnEndReason::try_from(turn.reason).unwrap_or_default(),
                        &c6_worker::final_assistant_report(&log),
                    );
                }
                entry.ended = Some((
                    TurnEndReason::try_from(turn.reason).unwrap_or(TurnEndReason::Unspecified),
                    c6_worker::final_assistant_report(&log),
                ));
                true
            }
            Some(Kind::BackgroundTask(task)) if task.state == "started" && (task.notify || task.kind == "claude_code") => {
                entry.background.insert(task.task_id.clone());
                false
            }
            Some(Kind::BackgroundTask(task)) if task.state != "started" => entry.background.remove(&task.task_id),
            _ => false,
        };
        if should_flush
            && !entry.running
            && entry.background.is_empty()
            && !entry.taken.is_empty()
            && let Some((reason, report)) = entry.ended.take()
        {
            let calls = entry.taken.drain().filter_map(|command| entry.pending.remove(&command)).collect::<Vec<_>>();
            private_report(st, &child, calls, reason, &report);
        }
    }
}

/// A rejected Create removes the entire child. Other rejected inputs only
/// settle their own wait. Diagnostics are generic to avoid logging content.
pub(crate) fn private_rejected(st: &HeadState, id: &str, command: &str) -> bool {
    let Some(child) = st.store.incognito.get(id) else { return false };
    let mut live = st.private_delegations.0.lock().unwrap();
    let Some(entry) = live.get_mut(id) else { return false };
    if entry.create_id == command {
        return true;
    }
    if let Some(call) = entry.pending.remove(command) {
        entry.taken.remove(command);
        private_report(st, &child, [call], TurnEndReason::Error, "The incognito subagent's worker rejected its input.");
    }
    false
}

pub(crate) fn private_erase_tree(st: &HeadState, id: &str) -> Vec<SessionRow> {
    let mut live = st.private_delegations.0.lock().unwrap();
    let removed = st.store.incognito.erase_tree(id);
    for child in &removed {
        if let Some(entry) = live.remove(&child.id) {
            private_report(
                st,
                child,
                entry.pending.into_values(),
                TurnEndReason::WorkerRestarted,
                "The incognito subagent is no longer live.",
            );
        }
    }
    removed
}

/// What a subagent did, from the head's copy of its log.
async fn digest(st: &HeadState, child_id: &str, status: &str) -> anyhow::Result<String> {
    let events = st.store.events_after(child_id, 0, i64::MAX).await?;
    let mut states = HashMap::new();
    for id in c6_worker::spawned_children(&events) {
        if let Some(s) = st.store.session(&id).await? {
            states.insert(id, state_of(st, &s).await?.to_owned());
        }
    }
    Ok(c6_worker::digest_text(&events, child_id, status, "", &states))
}

/// A turn of `session_id` ended (at `end_seq`). For a remote subagent, its
/// parent hears how: the calls that waited on the inputs the turn took get
/// its outcome; a turn no call waited on (you messaged the subagent) comes
/// to the parent as a notice.
pub async fn turn_ended(st: &HeadState, session_id: &str, end_seq: u64, reason: i32) {
    if st.store.is_incognito(session_id) {
        return;
    }
    if let Err(e) = relay(st, session_id, end_seq, reason).await {
        warn!(session = %session_id, "relaying a remote subagent's turn to its parent: {e:#}");
        delivery_failed(st, session_id, &end_seq.to_string(), &e).await;
    }
}

async fn delivery_failed(st: &HeadState, session_id: &str, report: &str, error: &anyhow::Error) {
    if let Some(child) = st.store.session(session_id).await.ok().flatten() {
        let id = format!("subagent:delivery-failed:{session_id}:{report}");
        let text = format!(
            "Subagent report delivery failed: report from {session_id} to parent {} remains pending.",
            child.parent_id.as_deref().unwrap_or("unknown")
        );
        let failure = async {
            let data = SessionCommand {
                command_id: id.clone(),
                session_id: session_id.into(),
                ownership_epoch: 0,
                kind: Some(session_command::Kind::Input(c6_proto::UserInput { text: text.clone(), ..Default::default() })),
            }
            .encode_to_vec();
            st.store
                .subagent_report_failed(
                    &NewCommand { id: &id, session_id, worker_id: child.worker_id.parse()?, data, text: Some(&text) },
                    &format!("{error:#}"),
                )
                .await?;
            crate::sessions::publish_queue(st, session_id).await;
            anyhow::Ok(())
        }
        .await;
        if let Err(error) = failure {
            warn!(session = %session_id, "recording report delivery failure: {error:#}");
        }
    }
    st.notifier.send(crate::notify::Note {
        event: "failed",
        title: "Subagent report delivery failed".into(),
        message: format!(
            "Report from subagent {session_id} could not reach its parent: {error:#}. Its delivery obligation is retained for retry."
        ),
        priority: "high",
        session_id: Some(session_id.to_owned()),
        ..Default::default()
    });
}

async fn clear_delivery_failure(st: &HeadState, child: &str, report: &str) {
    let id = format!("subagent:delivery-failed:{child}:{report}");
    match sqlx::query("UPDATE commands SET state = 'done' WHERE id = ? AND state = 'rejected'").bind(id).execute(st.store.pool()).await {
        Ok(done) if done.rows_affected() > 0 => crate::sessions::publish_queue(st, child).await,
        Ok(_) => {}
        Err(e) => warn!(session = %child, "clearing an earlier report delivery failure: {e:#}"),
    }
}

/// Also used inside ingest's transaction: even an automatic turn with no
/// parent call owns a report, durably, before the relay hook runs.
pub(crate) fn turn_report_id(child: &str, seq: u64) -> String {
    format!("subagent:turn:{child}:{seq}")
}

fn turn_report_seq(child: &str, id: &str) -> Option<u64> {
    let (prefix, seq) = id.strip_prefix("subagent:turn:")?.rsplit_once(':')?;
    (prefix == child).then_some(())?;
    seq.parse::<u64>().ok().filter(|&seq| seq != 0)
}

/// A background-only completion has no TurnEnded of its own. Revisit the
/// latest deferred turn unless the child is working on a new turn.
pub(crate) async fn background_ended(st: &HeadState, session_id: &str) {
    if st.store.is_incognito(session_id) {
        return;
    }
    revisit_pending_turn(st, session_id).await;
}

/// A terminal notice can be uploaded separately from its task event, even
/// when the worker journaled both together. It can resolve the gap without
/// starting a turn when it is explicitly waiting for the next message.
pub(crate) async fn revisit_pending_turn(st: &HeadState, session_id: &str) {
    if let Err(e) = flush_pending_turn(st, session_id).await {
        warn!(session = %session_id, "checking a remote subagent's deferred report: {e:#}");
    }
}

async fn flush_pending_turn(st: &HeadState, child: &str) -> anyhow::Result<()> {
    let Some(session) = st.store.session(child).await? else { return Ok(()) };
    if session.incognito || session.parent_id.is_none() || session.remote_template.is_empty() || session.status == "running" {
        return Ok(());
    }
    let pending = st.store.waiting_delegations(child).await?;
    if let Some(seq) = pending.iter().filter_map(|(id, _)| turn_report_seq(child, id)).max() {
        let events = st.store.events_after(child, seq - 1, 1).await?;
        if let Some(event) = events.first().filter(|event| event.seq == seq)
            && let Some(session_event::Kind::TurnEnded(t)) = &event.kind
        {
            turn_ended(st, child, seq, t.reason).await;
        }
    } else if !pending.is_empty() {
        // Older logs can have an input obligation but no per-turn marker.
        let mut taken = false;
        for event in st.store.events_after(child, 0, i64::MAX).await? {
            match event.kind {
                Some(session_event::Kind::User(u)) if pending.iter().any(|(id, _)| id == &u.command_id) => taken = true,
                Some(session_event::Kind::TurnEnded(t)) if taken => {
                    turn_ended(st, child, event.seq, t.reason).await;
                    taken = false;
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Ingest commits the child's events before running its hooks. If the
/// head stopped between those operations, replay outstanding obligations
/// from that durable log rather than waiting for another child turn.
pub async fn recover(st: &HeadState) -> anyhow::Result<()> {
    let children: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT child_id FROM remote_delegations WHERE state = 'waiting'").fetch_all(st.store.pool()).await?;
    for child in children {
        flush_pending_turn(st, &child).await?;
        // Rejections are committed before their hook too.
        let rejected_inputs: Vec<(String, String)> = sqlx::query_as("SELECT d.command_id, coalesce(c.error, 'input rejected') FROM remote_delegations d JOIN commands c ON c.id = d.command_id WHERE d.child_id = ? AND d.state = 'waiting' AND c.state = 'rejected'")
            .bind(&child).fetch_all(st.store.pool()).await?;
        for (id, error) in rejected_inputs {
            rejected(st, &child, &id, &error).await;
        }
    }
    Ok(())
}

/// Returns false if delivery lost a race with ingest or another reporter.
async fn relay_snapshot(st: &HeadState, child_id: &str, end_seq: u64, reason: i32) -> anyhow::Result<bool> {
    let Some(child) = st.store.session(child_id).await? else { return Ok(true) };
    let Some(parent_id) = child.parent_id.as_deref().filter(|_| !child.remote_template.is_empty()) else { return Ok(true) };
    if child.incognito || st.store.is_incognito(parent_id) {
        return Ok(true);
    }
    let pending = st.store.waiting_delegations(child_id).await?;
    // Split off SendMessage inputs before the background barrier. A batch
    // may contain multiple turns: use each marker's own text, not the tail.
    if pending.iter().any(|(id, _)| id.starts_with("continue-")) {
        for (marker, _) in &pending {
            let Some(seq) = turn_report_seq(child_id, marker) else { continue };
            let log = st.store.since_last_turn(child_id, seq).await?;
            let mut inputs = Vec::new();
            let mut reports = Vec::new();
            for (id, call) in &pending {
                if !id.starts_with("continue-")
                    || !log
                        .iter()
                        .any(|e| matches!(&e.kind, Some(session_event::Kind::User(u)) if u.command_id == *id && u.blocked.is_empty()))
                {
                    continue;
                }
                let reason = log
                    .iter()
                    .rev()
                    .find_map(|e| match &e.kind {
                        Some(session_event::Kind::TurnEnded(t)) => TurnEndReason::try_from(t.reason).ok(),
                        _ => None,
                    })
                    .unwrap_or(TurnEndReason::Error);
                let report = c6_worker::final_assistant_report(&log);
                let digest = if report.trim().is_empty() { "Subagent ended without a report.".to_owned() } else { String::new() };
                inputs.push(id.clone());
                let suffix = if call.is_empty() { "notice" } else { call.as_str() };
                reports.push((
                    format!("subagent:{child_id}:{seq}:{suffix}"),
                    DelegationEnded {
                        child_session_id: child_id.to_owned(),
                        call_id: call.clone(),
                        reason: reason as i32,
                        task_notice: Some(c6_worker::task_report_notice(&child.title, child_id, reason, &report)),
                        report,
                        digest,
                        wake: call.is_empty(),
                        ..Default::default()
                    },
                ));
            }
            if !reports.is_empty() {
                inputs.push(marker.clone());
                if !send_turn_reports(st, &child, parent_id, &inputs, reports).await? {
                    return Ok(false);
                }
                clear_delivery_failure(st, child_id, &seq.to_string()).await;
                return Ok(false);
            }
        }
    }
    if child.status == "running" || has_counted_background(st, child_id).await? {
        // Keep the turn marker and the inputs it took. An ended foreground
        // turn is not the end of a child with outstanding background work.
        return Ok(true);
    }
    let mut earlier: Vec<_> = pending.iter().filter_map(|(id, _)| turn_report_seq(child_id, id)).collect();
    if earlier.iter().any(|&seq| seq > end_seq) {
        // Ingest commits an entire batch before running its hooks. Only the
        // newest end should flush this group if several landed together.
        return Ok(true);
    }
    earlier.retain(|&seq| seq < end_seq);
    earlier.sort_unstable();
    let mut events = Vec::new();
    for seq in earlier.iter().copied().chain(std::iter::once(end_seq)) {
        events.extend(st.store.since_last_turn(child_id, seq).await?);
    }
    let mut tail = st.store.events_after(child_id, end_seq, i64::MAX).await?;
    // The transaction rechecks the snapshot sequence before enqueueing.
    tail.retain(|e| e.seq <= child.last_seq as u64);
    let (follow_up, missing) = pending_background_turn(&events, &tail);
    if follow_up {
        return Ok(true);
    }
    if !missing.is_empty() {
        let mut log = st.store.events_after(child_id, 0, i64::MAX).await?;
        log.retain(|e| e.seq <= child.last_seq as u64);
        if missing.iter().any(|task| !completion_notice_suppressed(task, &log)) {
            return Ok(true);
        }
    }
    let mut taken = Vec::new();
    let mut said = Vec::new();
    let mut delegated = false;
    let mut automatic = false;
    let mut wake = false;
    let mut report = c6_worker::final_assistant_report(&events);
    for e in &events {
        match &e.kind {
            Some(session_event::Kind::User(u)) if u.blocked.is_empty() => {
                taken.push(u.command_id.clone());
                delegated |= !u.delegated_by.is_empty();
                automatic |= u.command == "task-notification";
                // Yours (not its parent's, nor its own tasks' notices).
                if u.delegated_by.is_empty() && u.command != "task-notification" {
                    wake |= u.wake;
                    said.push(c6_worker::report_input(
                        child_id,
                        &u.command,
                        &u.text,
                        &u.from_session_id,
                        &u.from_title,
                        u.api_origin.as_ref(),
                        u.human_origin,
                    ));
                }
            }
            _ => {}
        }
    }
    taken.push(turn_report_id(child_id, end_seq));
    taken.extend(earlier.iter().map(|seq| turn_report_id(child_id, *seq)));
    let settled: Vec<(String, String)> = pending.into_iter().filter(|(cmd, _)| taken.contains(cmd)).collect();
    if settled.is_empty() {
        return Ok(true);
    }
    let mut reason = TurnEndReason::try_from(reason).unwrap_or(TurnEndReason::Unspecified);
    // If the last background task finished without another foreground turn,
    // don't tell the parent only what the child said before that task ended.
    let mut task_outcomes = Vec::new();
    for e in tail {
        if let Some(session_event::Kind::BackgroundTask(t)) = e.kind
            && t.state != "started"
            && (t.notify || t.kind == "claude_code")
        {
            if reason == TurnEndReason::Completed {
                reason = match t.state.as_str() {
                    "lost" => TurnEndReason::WorkerRestarted,
                    "stopped" | "stopped_by_user" => TurnEndReason::Interrupted,
                    "failed" => TurnEndReason::Error,
                    _ if t.exit_code != 0 => TurnEndReason::Error,
                    _ => reason,
                };
            }
            task_outcomes.push(format!("{} ({}): {}", t.description, t.task_id, t.state));
        }
    }
    let task_outcomes = (!task_outcomes.is_empty()).then(|| format!("Background work ended:\n{}", task_outcomes.join("\n")));
    if reason == TurnEndReason::Completed
        && let Some(tasks) = &task_outcomes
    {
        report = if report.is_empty() { tasks.clone() } else { format!("{report}\n\n{tasks}") };
    }
    let digest = if reason == TurnEndReason::Completed && !report.trim().is_empty() {
        String::new()
    } else {
        let mut progress = digest(st, child_id, c6_worker::status_of(reason, &report)).await?;
        if let Some(tasks) = task_outcomes {
            if !report.is_empty() {
                report.push_str("\n\n");
            }
            report.push_str(&tasks);
            progress.push_str(&format!("\n{tasks}"));
        }
        progress
    };
    let ended = |call_id: &str, said: Vec<String>, wake: bool| DelegationEnded {
        call_id: call_id.to_owned(),
        child_session_id: child_id.to_owned(),
        reason: reason as i32,
        report: report.clone(),
        digest: digest.clone(),
        said,
        wake,
        task_notice: Some(c6_worker::task_report_notice(&child.title, child_id, reason, &report)),
    };
    let (mut inputs, calls) = group_obligations(settled);
    let mut reports = Vec::new();
    if calls.is_empty() {
        let id = format!("subagent:{child_id}:{end_seq}:notice");
        let wake = wake || delegated || automatic || said.is_empty();
        reports.push((id, ended("", said, wake)));
    }
    for (call_id, call_inputs) in calls {
        let id = format!("subagent:{child_id}:{end_seq}:{call_id}");
        inputs.extend(call_inputs);
        reports.push((id, ended(&call_id, Vec::new(), false)));
    }
    if !send_turn_reports(st, &child, parent_id, &inputs, reports).await? {
        return Ok(false);
    }
    clear_delivery_failure(st, child_id, &end_seq.to_string()).await;
    for seq in earlier {
        clear_delivery_failure(st, child_id, &seq.to_string()).await;
    }
    Ok(true)
}

pub(crate) fn is_completion_notice(id: &str) -> bool {
    id.starts_with("subagent:liveness:lost:")
        || id
            .strip_prefix("task:")
            .and_then(|id| id.rsplit_once(':'))
            .is_some_and(|(_, state)| matches!(state, "finished" | "failed" | "lost" | "stopped_by_user"))
}

/// The terminal task record and its notice can replicate separately. Keep
/// the preceding turn's obligation until the waking notice's turn ends.
fn pending_background_turn<'a>(turns: &'a [SessionEvent], tail: &'a [SessionEvent]) -> (bool, Vec<&'a c6_proto::BackgroundTask>) {
    use session_event::Kind;
    let mut pending = HashSet::new();
    let mut recorded = HashSet::new();
    let mut taken = HashSet::new();
    for event in turns.iter().chain(tail) {
        match &event.kind {
            Some(Kind::NoticeQueued(n)) if is_completion_notice(&n.command_id) => {
                recorded.insert(n.command_id.as_str());
                if !taken.contains(n.command_id.as_str()) && (n.wake || n.reason.starts_with("collecting reports")) {
                    pending.insert(n.command_id.as_str());
                } else {
                    pending.remove(n.command_id.as_str());
                }
            }
            Some(Kind::User(u)) if u.blocked.is_empty() && is_completion_notice(&u.command_id) => {
                taken.insert(u.command_id.as_str());
                recorded.insert(u.command_id.as_str());
                pending.remove(u.command_id.as_str());
            }
            _ => {}
        }
    }
    let follow_up = !pending.is_empty()
        || tail.iter().any(|e| matches!(&e.kind, Some(Kind::User(u)) if u.blocked.is_empty() && is_completion_notice(&u.command_id)));
    let missing = tail
        .iter()
        .filter_map(|e| {
            let Some(Kind::BackgroundTask(t)) = &e.kind else { return None };
            let id = format!("task:{}:{}", t.task_id, t.state);
            ((t.notify || (t.kind == "claude_code" && t.state == "lost")) && is_completion_notice(&id) && !recorded.contains(id.as_str()))
                .then_some(t)
        })
        .collect();
    (follow_up, missing)
}

/// The worker does not queue a completion for a withdrawn task or a loss
/// already represented by a structured report for the same background call.
fn completion_notice_suppressed(task: &c6_proto::BackgroundTask, log: &[SessionEvent]) -> bool {
    use session_event::Kind;
    if log.iter().any(|e| matches!(e.kind, Some(Kind::Rewound(_)))) {
        let kept: HashSet<_> = c6_agent::effective_events(log).into_iter().map(|e| e.seq).collect();
        if log.iter().any(|e| {
            !kept.contains(&e.seq) && matches!(&e.kind, Some(Kind::BackgroundTask(t)) if t.state == "started" && t.task_id == task.task_id)
        }) {
            return true;
        }
    }
    if task.kind != "agent" {
        return false;
    }
    log.iter().any(|e| {
        let Some(Kind::SubagentSpawned(s)) = &e.kind else { return false };
        if s.background_task_id != task.task_id || s.call_id.is_empty() {
            return false;
        }
        let prefix = format!("liveness:lost:{}:", s.child_session_id);
        log.iter()
            .filter_map(|e| match &e.kind {
                Some(Kind::SubagentReported(r))
                    if r.child_session_id == s.child_session_id && r.call_id == s.call_id && r.status == "lost" =>
                {
                    r.command_id.strip_prefix(&prefix)?.split(':').next()
                }
                _ => None,
            })
            .any(|incident| {
                let id = format!("subagent:{prefix}{incident}");
                log.iter().any(|e| matches!(&e.kind, Some(Kind::NoticeQueued(n)) if n.command_id == id))
            })
    })
}

/// Claim the whole group before inserting any of its reports. Stable command
/// IDs dedupe retries of the same end, not competing ends or the call-less
/// fallback another relay could select after one of the calls was settled.
async fn send_turn_reports(
    st: &HeadState,
    child: &SessionRow,
    parent_id: &str,
    inputs: &[String],
    reports: Vec<(String, DelegationEnded)>,
) -> anyhow::Result<bool> {
    let mut tx = st.store.pool().begin_with("BEGIN IMMEDIATE").await?;
    let current: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ? AND last_seq = ? AND ownership_epoch = ? AND status = ? AND parent_id = ?)",
    )
    .bind(&child.id)
    .bind(child.last_seq)
    .bind(child.ownership_epoch)
    .bind(&child.status)
    .bind(parent_id)
    .fetch_one(&mut *tx)
    .await?;
    if !current {
        tx.rollback().await?;
        return Ok(false);
    }
    for input in inputs {
        let claimed =
            sqlx::query("UPDATE remote_delegations SET state = 'reported' WHERE command_id = ? AND child_id = ? AND state = 'waiting'")
                .bind(input)
                .bind(&child.id)
                .execute(&mut *tx)
                .await?;
        if claimed.rows_affected() == 0 {
            tx.rollback().await?;
            return Ok(false);
        }
    }
    let worker: String = sqlx::query_scalar("SELECT worker_id FROM sessions WHERE id = ?")
        .bind(parent_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| anyhow::anyhow!("parent session {parent_id} is missing"))?;
    let worker_id: WorkerId = worker.parse()?;
    for (report_index, (id, ended)) in reports.into_iter().enumerate() {
        let mut covered = Vec::new();
        for input in inputs {
            let call: Option<String> = sqlx::query_scalar("SELECT call_id FROM remote_delegations WHERE command_id=? AND child_id=?")
                .bind(input)
                .bind(&child.id)
                .fetch_optional(&mut *tx)
                .await?;
            if call.as_deref() == Some(ended.call_id.as_str()) || (report_index == 0 && call.as_deref() == Some("")) {
                covered.push(input.clone());
            }
        }
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM commands WHERE id = ?)").bind(&id).fetch_one(&mut *tx).await?;
        if !exists {
            let cmd = SessionCommand {
                command_id: id.clone(),
                session_id: parent_id.to_owned(),
                ownership_epoch: 0,
                kind: Some(session_command::Kind::DelegationEnded(ended)),
            };
            crate::store::insert_command(
                &mut tx,
                &NewCommand { id: &id, session_id: parent_id, worker_id, data: cmd.encode_to_vec(), text: None },
                false,
            )
            .await?;
            crate::obligations::outbox::register(&mut tx, &id, &covered, c6_core::now_ms()).await?;
        }
    }
    tx.commit().await?;
    st.registry.deliver(worker_id);
    Ok(true)
}

async fn relay(st: &HeadState, child_id: &str, end_seq: u64, reason: i32) -> anyhow::Result<()> {
    while !relay_snapshot(st, child_id, end_seq, reason).await? {}
    Ok(())
}

fn message_report_call(running: bool, background: bool, call_id: &str) -> &str {
    if running && !background { "" } else { call_id }
}

fn group_obligations(pending: Vec<(String, String)>) -> (Vec<String>, BTreeMap<String, Vec<String>>) {
    let mut steers = Vec::new();
    let mut calls = BTreeMap::<String, Vec<String>>::new();
    for (cmd, call) in pending {
        if call.is_empty() {
            steers.push(cmd);
        } else {
            calls.entry(call).or_default().push(cmd);
        }
    }
    (steers, calls)
}

/// A command for a remote subagent was rejected: calls waiting on it (or,
/// when the subagent failed to start, on any of its inputs) hear that.
pub async fn rejected(st: &HeadState, session_id: &str, command_id: &str, why: &str) {
    if st.store.is_incognito(session_id) {
        return;
    }
    let result: anyhow::Result<()> = async {
        let Some(child) = st.store.session(session_id).await? else { return Ok(()) };
        let Some(parent_id) = child.parent_id.clone().filter(|_| !child.remote_template.is_empty()) else { return Ok(()) };
        let failed = child.status == "failed";
        for (cmd, call_id) in st.store.waiting_delegations(session_id).await? {
            if failed || cmd == command_id {
                let digest = format!(
                    "<subagent id=\"{session_id}\" status=\"failed\" turns=\"0\" tool_calls=\"0\" elapsed=\"0s\">\nErrors: 1 (last: {why})\n</subagent>"
                );
                let ended = DelegationEnded {
                    wake: call_id.is_empty(),
                    call_id,
                    child_session_id: session_id.to_owned(),
                    reason: TurnEndReason::Error as i32,
                    digest,
                    task_notice: Some(c6_worker::task_report_notice(&child.title, session_id, TurnEndReason::Error, why)),
                    ..Default::default()
                };
                let id = format!("subagent:rejected:{cmd}");
                send(st, &parent_id, &id, &[cmd], ended).await?;
            }
        }
        Ok(())
    }
    .await;
    if let Err(e) = result {
        warn!(session = %session_id, "telling a remote subagent's parent of a rejected command: {e:#}");
        delivery_failed(st, session_id, &format!("rejected:{command_id}"), &e).await;
    } else {
        clear_delivery_failure(st, session_id, &format!("rejected:{command_id}")).await;
    }
}

/// Queue a recovery warning as a distinct report, not a completion of an
/// earlier invocation. The child may still finish after the owner retries.
pub(crate) async fn recovery_notice(
    st: &HeadState,
    child: &SessionRow,
    parent: &str,
    status: &c6_api::SessionRecovery,
) -> anyhow::Result<()> {
    if child.incognito || st.store.is_incognito(parent) {
        return Ok(());
    }
    let prompt = if status.automatic { "session.subagent_recovery_waiting" } else { "session.subagent_recovery_stuck" };
    let text = crate::prompts::get(st, prompt, &child.realm).await.replace("{{child}}", &child.id).replace("{{reason}}", &status.reason);
    send(
        st,
        parent,
        &format!("recovery:{}:{}", child.id, status.incident),
        &[],
        DelegationEnded {
            child_session_id: child.id.clone(),
            // As with liveness observations, a resource wait is not a failed
            // relaunch or a delegation outcome. Keep the real call pending.
            reason: if status.automatic { TurnEndReason::Completed } else { TurnEndReason::Error } as i32,
            task_notice: Some(if status.automatic {
                c6_proto::TaskNotice {
                    kind: "recovery".into(),
                    title: child.title.clone(),
                    session_id: child.id.clone(),
                    status: "waiting".into(),
                    markdown: text.clone(),
                    ..Default::default()
                }
            } else {
                c6_worker::task_report_notice(&child.title, &child.id, TurnEndReason::Error, &text)
            }),
            report: if status.automatic { text.clone() } else { String::new() },
            said: if status.automatic { vec!["Recovery notice (no subagent completion):".into()] } else { Vec::new() },
            digest: text,
            wake: true,
            ..Default::default()
        },
    )
    .await
}

/// Lose the dependency as well as notifying the parent. Remote tool waiters
/// take this as an error result; otherwise the parent's durable notice path
/// wakes it (including when a local worker never recorded its own result).
pub(crate) async fn liveness_notice(st: &HeadState, child: &SessionRow, incident: &str, cause: &str) -> anyhow::Result<()> {
    let (Some(parent), Some(original_call)) = (child.parent_id.as_deref(), child.parent_call_id.as_deref()) else {
        return Ok(());
    };
    if child.incognito || st.store.is_incognito(parent) {
        return Ok(());
    }
    let prefix = format!("liveness:lost:{}:{incident}:", child.id);
    // Include only obligations that existed at the observation. In particular,
    // retrying an old report must not settle a newly queued continuation.
    let pending = sqlx::query_as(
        "SELECT command_id, call_id FROM remote_delegations WHERE child_id = ?1 AND state = 'waiting' \
         AND created_at <= COALESCE((SELECT observed_at FROM liveness_incidents WHERE id = ?2), ?3) AND parent_id = ?4",
    )
    .bind(&child.id)
    .bind(incident)
    .bind(c6_core::now_ms())
    .bind(parent)
    .fetch_all(st.store.pool())
    .await?;
    let (mut steers, mut calls) = group_obligations(pending);
    if child.remote_template.is_empty() {
        let events = st.store.events_after(&child.id, 0, i64::MAX).await?;
        let tracked: Vec<String> = sqlx::query_scalar(
            "SELECT command_id FROM remote_delegations WHERE child_id = ? AND parent_id = ? AND command_id LIKE 'subagent:local-wait:%'",
        )
        .bind(&child.id)
        .bind(parent)
        .fetch_all(st.store.pool())
        .await?;
        let tracked: std::collections::HashSet<_> = tracked.into_iter().collect();
        // Include foreground and legacy local waiters as well. Registered
        // background waits are authoritative even before the child's User.
        for call in local_pending_calls(&events, &child.id, child.last_seq as u64, |u| {
            tracked.contains(&format!("subagent:local-wait:{}", u.command_id))
        }) {
            calls.entry(call).or_default();
        }
    }
    if calls.is_empty() {
        // The last command in a multi-waiter report retires all the remaining
        // obligations. Do not send an extra fallback on replay after commit.
        let sent: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM commands WHERE substr(id, 1, length(?)) = ?)")
            .bind(&prefix)
            .bind(&prefix)
            .fetch_one(st.store.pool())
            .await?;
        if sent && steers.is_empty() {
            return Ok(());
        }
        let call = if child.remote_template.is_empty() && child.last_seq <= 1 { original_call.to_owned() } else { String::new() };
        calls.insert(call, Vec::new());
    }
    let progress = digest(st, &child.id, "lost").await?;
    let template = crate::prompts::get(st, "session.liveness_lost", &child.realm).await;
    let text = api::prompts::fill(&template, &[("child", &child.id), ("reason", cause), ("progress", &progress)]);
    let reason = TurnEndReason::WorkerRestarted; // The existing wire classification for “lost”; the prompt carries the actual cause.
    let last_call = calls.keys().next_back().cloned();
    for (call_id, mut inputs) in calls {
        if Some(&call_id) == last_call.as_ref() {
            inputs.append(&mut steers);
        }
        let id = format!("{prefix}{call_id}");
        send(
            st,
            parent,
            &id,
            &inputs,
            DelegationEnded {
                call_id,
                child_session_id: child.id.clone(),
                reason: reason as i32,
                task_notice: Some(c6_worker::task_report_notice(&child.title, &child.id, reason, &text)),
                digest: text.clone(),
                wake: true,
                ..Default::default()
            },
        )
        .await?;
    }
    Ok(())
}

fn local_pending_calls(
    events: &[c6_proto::SessionEvent],
    child: &str,
    through: u64,
    tracked: impl Fn(&c6_proto::UserMessage) -> bool,
) -> std::collections::BTreeSet<String> {
    let prefix = format!("subagent:local:{child}:");
    let reported = events
        .iter()
        .filter(|e| e.seq <= through)
        .filter_map(|e| match &e.kind {
            Some(session_event::Kind::SubagentReported(r)) => r.command_id.strip_prefix(&prefix)?.parse::<u64>().ok(),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    events
        .iter()
        .filter(|e| e.seq > reported && e.seq <= through)
        .filter_map(|e| match &e.kind {
            Some(session_event::Kind::User(u)) if !u.delegated_by.is_empty() && u.blocked.is_empty() && !tracked(u) => {
                Some(u.delegated_by.clone())
            }
            _ => None,
        })
        .collect()
}

/// A wakeable, ordinary notice, not a failed child or a completed dependency.
/// Use a reserved synthetic source (not a real child or the parent itself)
/// so the notice never satisfies a Task group or competes for a tool waiter.
pub(crate) async fn silence_notice(st: &HeadState, parent: &SessionRow, incident: &str, pending: &str) -> anyhow::Result<()> {
    let template = crate::prompts::get(st, "session.liveness_silence", &parent.realm).await;
    let text = api::prompts::fill(&template, &[("pending", pending)]);
    let id = format!("liveness:silence:{}:{incident}", parent.id);
    send(
        st,
        &parent.id,
        &id,
        &[],
        DelegationEnded {
            child_session_id: id.clone(),
            // DelegationEnded has no neutral wire reason. Use a success
            // envelope so the receipt is not counted as a failed relaunch.
            reason: TurnEndReason::Completed as i32,
            task_notice: Some(c6_proto::TaskNotice {
                kind: "liveness".into(),
                title: "Pending subagents".into(),
                status: "waiting".into(),
                markdown: text.clone(),
                ..Default::default()
            }),
            report: text,
            said: vec!["Liveness notice (no subagent completion):".into()],
            wake: true,
            ..Default::default()
        },
    )
    .await
}

/// A process incident is an ordinary guarded wake. Its synthetic source never
/// matches a real child. Commit its durable escalation cursor with this command.
pub(crate) async fn queue_process_notice(
    tx: &mut sqlx::SqliteConnection,
    recipient: &SessionRow,
    id: &str,
    (task, wait): (&str, &str),
    status: &str,
    text: String,
) -> anyhow::Result<WorkerId> {
    queue_task_notice(
        tx,
        recipient,
        id,
        c6_proto::TaskNotice {
            task_id: task.to_owned(),
            kind: "liveness".into(),
            title: "Background process liveness".into(),
            status: status.to_owned(),
            wait_command_id: wait.to_owned(),
            markdown: text,
            ..Default::default()
        },
    )
    .await
}

pub(crate) async fn queue_obligation_notice(
    tx: &mut sqlx::SqliteConnection,
    recipient: &SessionRow,
    id: &str,
    obligation: &str,
    text: String,
) -> anyhow::Result<WorkerId> {
    queue_task_notice(
        tx,
        recipient,
        id,
        c6_proto::TaskNotice {
            task_id: obligation.into(),
            kind: "obligation".into(),
            title: "Accepted work has not started".into(),
            status: "blocked".into(),
            markdown: text,
            ..Default::default()
        },
    )
    .await
}

pub(crate) async fn queue_task_notice(
    tx: &mut sqlx::SqliteConnection,
    recipient: &SessionRow,
    id: &str,
    notice: c6_proto::TaskNotice,
) -> anyhow::Result<WorkerId> {
    if recipient.incognito {
        return Err(crate::forbidden("cannot queue a durable process notice for an incognito session"));
    }
    let worker_id = recipient.worker_id.parse()?;
    let cmd = SessionCommand {
        command_id: id.to_owned(),
        session_id: recipient.id.clone(),
        ownership_epoch: 0,
        kind: Some(session_command::Kind::DelegationEnded(DelegationEnded {
            child_session_id: id.to_owned(),
            reason: TurnEndReason::Completed as i32,
            report: notice.markdown.clone(),
            task_notice: Some(notice),
            wake: true,
            ..Default::default()
        })),
    };
    if !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM commands WHERE id = ?)").bind(id).fetch_one(&mut *tx).await? {
        let command = NewCommand { id, session_id: &recipient.id, worker_id, data: cmd.encode_to_vec(), text: None };
        crate::store::insert_command(tx, &command, false).await?;
    }
    Ok(worker_id)
}

/// Queues `ended` for the parent: delivered when its worker is connected,
/// and again until the parent's log says it got it.
async fn send(st: &HeadState, parent_id: &str, id: &str, inputs: &[String], ended: DelegationEnded) -> anyhow::Result<()> {
    let parent = st.store.session(parent_id).await?.ok_or_else(|| anyhow::anyhow!("parent session {parent_id} is missing"))?;
    if parent.incognito || st.store.is_incognito(&ended.child_session_id) {
        return Err(crate::forbidden("cannot send a durable delegation notice involving an incognito session"));
    }
    let worker_id: WorkerId = parent.worker_id.parse()?;
    let cmd = SessionCommand {
        command_id: id.to_owned(),
        session_id: parent_id.to_owned(),
        ownership_epoch: 0,
        kind: Some(session_command::Kind::DelegationEnded(ended)),
    };
    st.store
        .enqueue_subagent_report(&NewCommand { id, session_id: parent_id, worker_id, data: cmd.encode_to_vec(), text: None }, inputs)
        .await?;
    st.registry.deliver(worker_id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn state_rpc_recovers_only_the_consumed_continuations_report_once() {
        use c6_proto::session_event::Kind;
        let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        st.shutdown.cancel();
        let worker = WorkerId::new();
        sqlx::query("UPDATE sessions SET worker_id=? WHERE id='session'").bind(worker.to_string()).execute(st.store.pool()).await.unwrap();
        let mut child = st.store.session("session").await.unwrap().unwrap();
        child.id = "child".into();
        child.parent_id = Some("session".into());
        child.parent_call_id = Some("initial-call".into());
        child.remote_template = "fixture".into();
        st.store.create_session(&child, &[], false).await.unwrap();
        st.store.add_remote_delegation("continue-first", "child", "session", "first-call").await.unwrap();
        st.store.add_remote_delegation("continue-next", "child", "session", "next-call").await.unwrap();
        let event = |seq, kind| SessionEvent { seq, ts_ms: 1, kind: Some(kind) };
        st.store
            .ingest(
                worker,
                "child",
                &[
                    event(
                        1,
                        Kind::User(c6_proto::UserMessage {
                            command_id: "continue-first".into(),
                            delegated_by: "first-call".into(),
                            ..Default::default()
                        }),
                    ),
                    event(2, Kind::TurnStarted(c6_proto::TurnStarted { turn: 1, ..Default::default() })),
                    event(
                        3,
                        Kind::Assistant(c6_proto::AssistantMessage {
                            blocks: vec![c6_proto::ContentBlock {
                                block: Some(c6_proto::content_block::Block::Text("Only the first answer".into())),
                                ..Default::default()
                            }],
                            ..Default::default()
                        }),
                    ),
                    event(4, Kind::TurnEnded(c6_proto::TurnEnded { reason: TurnEndReason::Completed as i32, ..Default::default() })),
                ],
            )
            .await
            .unwrap();
        let request = |call| json!({"session_id":"session", "to":"child", "call_id":call, "recover":true});
        let first = crate::fabric::handle(st, worker, "session.subagent_state", request("first-call")).await.unwrap();
        assert_eq!(first["ended"], true);
        assert_eq!(first["report"], "Only the first answer");
        assert_eq!(first["reason"], TurnEndReason::Completed as i32);
        assert_eq!(crate::fabric::handle(st, worker, "session.subagent_state", request("first-call")).await.unwrap(), first);
        let next = crate::fabric::handle(st, worker, "session.subagent_state", request("next-call")).await.unwrap();
        assert_ne!(next["ended"], true, "unconsumed continuation cannot inherit the previous turn");
        assert!(crate::fabric::handle(st, WorkerId::new(), "session.subagent_state", request("first-call")).await.is_err());
        let reports: i64 =
            sqlx::query_scalar("SELECT count(*) FROM commands WHERE session_id='session' AND id LIKE 'subagent:child:%:first-call'")
                .fetch_one(st.store.pool())
                .await
                .unwrap();
        assert_eq!(reports, 1, "recovery must not create a duplicate outbox report");
        head.shutdown().await.unwrap();
    }

    #[test]
    fn local_loss_includes_idle_background_waiters_but_not_settled_or_new_inputs() {
        use c6_proto::{SessionEvent, SubagentReported, UserMessage};
        let events = [
            session_event::Kind::User(UserMessage { delegated_by: "settled".into(), ..Default::default() }),
            session_event::Kind::TurnEnded(Default::default()),
            session_event::Kind::SubagentReported(SubagentReported { command_id: "subagent:local:child:2".into(), ..Default::default() }),
            session_event::Kind::User(UserMessage { delegated_by: "waiting-a".into(), ..Default::default() }),
            session_event::Kind::TurnEnded(Default::default()),
            session_event::Kind::User(UserMessage { delegated_by: "waiting-b".into(), ..Default::default() }),
            session_event::Kind::User(UserMessage { delegated_by: "new-input".into(), ..Default::default() }),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, kind)| SessionEvent { seq: i as u64 + 1, kind: Some(kind), ..Default::default() })
        .collect::<Vec<_>>();
        assert_eq!(local_pending_calls(&events, "child", 6, |_| false).into_iter().collect::<Vec<_>>(), ["waiting-a", "waiting-b"]);
    }

    #[test]
    fn deferred_markers_identify_the_child_and_turn() {
        assert_eq!(turn_report_seq("child", &turn_report_id("child", 42)), Some(42));
        assert_eq!(turn_report_seq("other", &turn_report_id("child", 42)), None);
        assert_eq!(turn_report_seq("child", "subagent:turn:child:0"), None);
        assert_eq!(turn_report_seq("child", "subagent:input:child:42"), None);
    }

    #[tokio::test]
    async fn private_local_continuation_avoids_the_durable_relay() {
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
        let worker = WorkerId::new();
        sqlx::query("INSERT INTO sessions (id, worker_id, title, cwd, connection_id, model, status, created_at, updated_at) VALUES ('ordinary', ?, '', '', '', '', 'idle', 0, 0)")
            .bind(worker.to_string())
            .execute(st.store.pool())
            .await
            .unwrap();
        let mut parent = st.store.session("ordinary").await.unwrap().unwrap();
        parent.id = "private-parent".into();
        parent.incognito = true;
        parent.realm = "private-realm".into();
        parent.created_at = c6_core::now_ms();
        parent.updated_at = parent.created_at;
        let mut child = parent.clone();
        child.id = "private-child".into();
        child.parent_id = Some(parent.id.clone());
        child.parent_call_id = Some("call".into());
        st.store.incognito.insert(parent.clone());
        st.store.incognito.insert(child.clone());
        // Exercise the same sweep that may run concurrently on the head: this
        // live fixture must not look idle since the Unix epoch.
        crate::incognito::sweep(st, c6_core::now_ms()).await;
        assert!(st.store.incognito.contains(&parent.id));

        let args = json!({"session_id": parent.id, "to": child.id});
        assert_eq!(for_session(st, &parent, "continue", &args).await.unwrap()["unarchived"], false);
        assert_eq!(crate::fabric::handle(st, worker, "session.subagent_continue", args.clone()).await.unwrap()["unarchived"], false);
        for method in ["session.app_call"] {
            assert!(crate::fabric::handle(st, worker, method, args.clone()).await.unwrap_err().to_string().contains("incognito"));
        }
        let op = json!({"session_id": parent.id, "op": "templates.run"});
        assert!(crate::fabric::handle(st, worker, "session.op", op).await.unwrap_err().to_string().contains("incognito"));
        assert_eq!(crate::realms::of_session(st, &parent.id).await.unwrap().as_deref(), Some("private-realm"));
        assert!(st.store.pending_commands(worker, 0).await.unwrap().is_empty());
        let private_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions WHERE id IN (?, ?)")
            .bind(&parent.id)
            .bind(&child.id)
            .fetch_one(st.store.pool())
            .await
            .unwrap();
        assert_eq!(private_rows, 0);

        let remote_worker = WorkerId::new();
        let (parent_tx, mut parent_rx) = crate::registry::HeadTx::new();
        let (child_tx, mut child_rx) = crate::registry::HeadTx::new();
        let cap = vec![c6_proto::INCOGNITO_CAPABILITY.into()];
        let parent_conn = st.registry.attach(worker, c6_core::now_ms(), parent_tx, cap.clone(), "worker").await;
        let child_conn = st.registry.attach(remote_worker, c6_core::now_ms(), child_tx, cap, "worker").await;
        child.id = "private-remote".into();
        child.remote_template = "fixture".into();
        child.worker_id = remote_worker.to_string();
        let create = SessionCommand { session_id: child.id.clone(), command_id: "private-create".into(), ..Default::default() };
        private_register_and_send(st, &child, "private-create", "first", remote_worker, vec![create], true).unwrap();
        assert!(child_rx.recv().await.is_some());
        let events = [
            SessionEvent {
                seq: 1,
                kind: Some(session_event::Kind::User(c6_proto::UserMessage { command_id: "first".into(), ..Default::default() })),
                ..Default::default()
            },
            SessionEvent {
                seq: 2,
                kind: Some(session_event::Kind::TurnEnded(c6_proto::TurnEnded {
                    reason: TurnEndReason::Completed as i32,
                    ..Default::default()
                })),
                ..Default::default()
            },
        ];
        private_events(st, &child.id, &events);
        let Some(c6_proto::head_msg::Msg::Command(report)) = parent_rx.recv().await.unwrap().unwrap().msg else {
            panic!("expected live report")
        };
        assert_eq!(report.session_id, parent.id);
        let Some(session_command::Kind::DelegationEnded(report)) = report.kind else { panic!("expected delegation report") };
        assert_eq!(report.call_id, "call");
        assert_eq!(report.child_session_id, child.id);
        assert!(!private_pending(st, &child.id));
        assert!(st.store.waiting_delegations(&child.id).await.unwrap().is_empty());
        assert!(st.store.pending_commands(worker, 0).await.unwrap().is_empty());
        drop((child_conn, parent_conn));
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn an_old_relay_snapshot_cannot_enqueue_a_second_report_under_a_different_id() {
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
        let worker = WorkerId::new();
        for id in ["parent", "child"] {
            sqlx::query("INSERT INTO sessions (id, worker_id, title, cwd, connection_id, model, status, created_at, updated_at) VALUES (?, ?, '', '', '', '', 'idle', 0, 0)")
                .bind(id)
                .bind(worker.to_string())
                .execute(st.store.pool())
                .await
                .unwrap();
        }
        sqlx::query("UPDATE sessions SET parent_id = 'parent', last_seq = 8 WHERE id = 'child'").execute(st.store.pool()).await.unwrap();
        crate::obligations::exact::worker_capability(st.store.pool(), worker, true, 0).await.unwrap();
        let inputs = ["input".into(), turn_report_id("child", 8)];
        for id in &inputs {
            st.store.add_remote_delegation(id, "child", "parent", "").await.unwrap();
        }
        let old_snapshot = st.store.session("child").await.unwrap().unwrap();
        sqlx::query("UPDATE sessions SET last_seq = 9 WHERE id = 'child'").execute(st.store.pool()).await.unwrap();
        assert!(
            !send_turn_reports(st, &old_snapshot, "parent", &inputs, vec![("subagent:child:8:notice".into(), DelegationEnded::default())])
                .await
                .unwrap()
        );
        assert_eq!(st.store.waiting_delegations("child").await.unwrap().len(), inputs.len());
        let snapshot = st.store.session("child").await.unwrap().unwrap();
        for (command, sent) in [("subagent:child:9:call", true), ("subagent:child:9:notice", false)] {
            assert_eq!(
                send_turn_reports(
                    st,
                    &snapshot,
                    "parent",
                    &inputs,
                    vec![(command.into(), DelegationEnded { child_session_id: "child".into(), ..Default::default() })]
                )
                .await
                .unwrap(),
                sent
            );
        }
        let commands = st.store.pending_commands(worker, 0).await.unwrap();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].id, "subagent:child:9:call");
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM obligation_report_links").fetch_one(st.store.pool()).await.unwrap(),
            2,
            "the grouped relay records exact links for every covered input"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM obligation_outbox WHERE intent='report'")
                .fetch_one(st.store.pool())
                .await
                .unwrap(),
            1,
            "one dispatcher owns the grouped report"
        );
        head.shutdown().await.unwrap();
    }

    #[test]
    fn one_report_can_retire_multiple_obligations_for_the_same_waiter() {
        let (steers, calls) = group_obligations(
            [("turn-1", ""), ("input-1", "call-a"), ("input-2", "call-b"), ("input-3", "call-a"), ("turn-2", "")]
                .into_iter()
                .map(|(input, call)| (input.into(), call.into()))
                .collect(),
        );
        assert_eq!(steers, ["turn-1", "turn-2"]);
        assert_eq!(calls["call-a"], ["input-1", "input-3"]);
        assert_eq!(calls["call-b"], ["input-2"]);
    }

    #[test]
    fn a_remote_background_steer_has_its_own_report_obligation() {
        let (steers, calls) = group_obligations(
            [
                ("original", message_report_call(false, false, "foreground-call")),
                ("ordinary-steer", message_report_call(true, false, "unwaited-call")),
                ("background-steer", message_report_call(true, true, "background-call")),
                ("background-continuation", message_report_call(false, true, "continuation-call")),
                ("no-call-id", message_report_call(true, true, "")),
            ]
            .into_iter()
            .map(|(input, call)| (input.into(), call.into()))
            .collect(),
        );
        assert_eq!(steers, ["ordinary-steer", "no-call-id"]);
        assert_eq!(calls["foreground-call"], ["original"]);
        assert_eq!(calls["background-call"], ["background-steer"]);
        assert_eq!(calls["continuation-call"], ["background-continuation"]);
    }
}
