//! Remote subagents (docs/remote-subagents.md): a session on one worker
//! starts a template's session on another as its subagent. The head holds
//! the link: the parent's call gets the subagent's report, SendMessage
//! continues it, stopping the parent stops it, your messages to it reach
//! the parent, and a parent whose worker restarted still hears its report.

use std::path::Path;
use std::sync::Arc;

use c6_api::{Event, EventKind, Session, TurnEndReason};
use c6_head::HeadConfig;
use c6_testkit::{MockLlm, Reply, eventually, eventually_or};
use c6_worker::{ConnState, Worker, conn, enroll};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

struct Env {
    head: c6_head::Head,
    api: String,
    http: reqwest::Client,
    mock: MockLlm,
    conn_id: String,
    _head_dir: tempfile::TempDir,
}

impl Env {
    async fn new() -> Self {
        let head_dir = tempfile::tempdir().unwrap();
        let cfg = HeadConfig {
            data_dir: head_dir.path().to_owned(),
            bind: vec!["127.0.0.1".parse().unwrap()],
            ui_port: 0,
            worker_port: 0,
            auth: false,
            ..Default::default()
        };
        let head = c6_head::start(cfg).await.unwrap();
        let api = format!("http://127.0.0.1:{}/api/v1", head.ui_addrs[0].port());
        let http = reqwest::Client::new();
        let mock = MockLlm::start().await;
        let conn: Value = http
            .post(format!("{api}/connections"))
            .json(&json!({"name": "m", "base_url": mock.base_url()}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        Self { head, api, http, mock, conn_id: conn["id"].as_str().unwrap().to_owned(), _head_dir: head_dir }
    }

    /// A worker named `name`, attached.
    async fn worker(&self, name: &str, state: &Path) -> (Arc<Worker>, CancellationToken) {
        let e = c6_head::api::new_enrollment(&self.head.state, Some(name)).await.unwrap();
        enroll::enroll(&e.token).await.unwrap().save(state).unwrap();
        run_worker(state).await
    }

    async fn templates(&self, v: Value) {
        let r = self.http.put(format!("{}/settings/templates", self.api)).json(&v).send().await.unwrap();
        assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    }

    async fn create(&self, worker: &Worker, cwd: &Path, prompt: &str) -> String {
        self.create_with_topology(worker, cwd, prompt, None).await
    }

    async fn create_with_topology(&self, worker: &Worker, cwd: &Path, prompt: &str, topology: Option<&str>) -> String {
        let s: Value = self
            .http
            .post(format!("{}/sessions", self.api))
            .json(&json!({"worker_id": worker.identity.meta.worker_id.0, "cwd": cwd.display().to_string(), "connection_id": self.conn_id,
                "model": "m", "prompt": prompt, "topology": topology}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        s["id"].as_str().unwrap_or_else(|| panic!("{s}")).to_owned()
    }

    async fn events(&self, id: &str) -> Vec<Event> {
        self.http.get(format!("{}/sessions/{id}/events", self.api)).send().await.unwrap().json().await.unwrap()
    }

    async fn children(&self, id: &str) -> Vec<Session> {
        self.http.get(format!("{}/sessions/{id}/children", self.api)).send().await.unwrap().json().await.unwrap()
    }

    async fn message(&self, id: &str, text: &str, wake: bool) {
        let r =
            self.http.post(format!("{}/sessions/{id}/messages", self.api)).json(&json!({"text": text, "wake": wake})).send().await.unwrap();
        assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    }

    /// Waits for `id`'s turn after event `seq` to end, and says how.
    async fn turn_ended_after(&self, id: &str, seq: u64) -> TurnEndReason {
        eventually_or(
            "the turn to end",
            async || {
                self.events(id).await.iter().rev().take_while(|e| e.seq > seq).find_map(|e| match &e.kind {
                    EventKind::TurnEnded { reason, .. } => Some(*reason),
                    _ => None,
                })
            },
            || self.mock.log(),
        )
        .await
    }
}

async fn run_worker(state: &Path) -> (Arc<Worker>, CancellationToken) {
    let w = crate::open_worker(state).await;
    let (tx, mut rx) = watch::channel(ConnState::Connecting);
    let stop = CancellationToken::new();
    tokio::spawn(conn::run(w.clone(), tx, stop.clone()));
    c6_testkit::within("the worker to attach", rx.wait_for(|s| matches!(s, ConnState::Attached { .. }))).await.unwrap();
    (w, stop)
}

/// The output of the call `tool` made, if it has one.
fn result_of(events: &[Event], tool: &str) -> Option<(String, bool)> {
    events.iter().rev().find_map(|e| match &e.kind {
        EventKind::ToolResult { tool: t, output, is_error, .. } if t == tool => Some((output.clone(), *is_error)),
        _ => None,
    })
}

fn last_seq(events: &[Event]) -> u64 {
    events.last().map_or(0, |e| e.seq)
}

// Match a complete serialized user message, not the prompt quoted inside a
// concurrent conversation-naming request or a parent's tool arguments.
fn user_prompt_scope(prompt: &str) -> String {
    let message = json!({"content": prompt, "role": "user"}).to_string();
    message.strip_prefix("{\"content\":\"").expect("serialized Chat user message").to_owned()
}

#[tokio::test]
async fn final_assistant_reports_complete_locally_and_through_the_relay() {
    for remote in [false, true] {
        classified_background_outcome(remote, "report").await;
    }
}

#[tokio::test]
async fn recovered_tool_errors_do_not_fail_a_two_turn_background_run() {
    for remote in [false, true] {
        classified_background_outcome(remote, "recovered").await;
    }
}

#[tokio::test]
async fn model_failures_fail_locally_and_through_the_relay() {
    for remote in [false, true] {
        classified_background_outcome(remote, "failure").await;
    }
}

#[tokio::test]
async fn no_assistant_output_is_visible_but_not_failed_locally_or_remotely() {
    for remote in [false, true] {
        classified_background_outcome(remote, "empty").await;
    }
}

async fn classified_background_outcome(remote: bool, case: &str) {
    use c6_proto::session_event::Kind;
    const REPORT: &str = "Implemented and committed locally. Commit: 0123456789abcdef";
    let env = Env::new().await;
    let (sa, sb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (alpha, stop_a) = env.worker("alpha", sa.path()).await;
    let (beta, stop_b) = env.worker("beta", sb.path()).await;
    let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    env.templates(json!([{
        "name": "outcome-worker", "workers": ["beta"], "cwd": there.path().canonicalize().unwrap(),
        "connection": "m", "model": "m", "agents": true, "prompt": "{{input}}"
    }]))
    .await;
    let mut task = json!({"description": "classify outcome", "prompt": "Plan widget work."});
    if remote {
        task["template"] = json!("outcome-worker");
    }
    env.mock.push(Reply::ToolCalls(vec![("task".into(), task.to_string())]));
    env.mock.push(Reply::Text("The widget work is planned.".into()));
    env.mock.push(Reply::Text("Ready to continue.".into()));
    let id = env.create(&alpha, here.path(), "outcome-parent: delegate widget work").await;
    assert_eq!(env.turn_ended_after(&id, 0).await, TurnEndReason::Completed);
    let child = eventually("the child link", async || env.children(&id).await.into_iter().next()).await;
    let seq = last_seq(&env.events(&id).await);
    let parent_scope = user_prompt_scope("Continue the widget work.");
    let child_scope = user_prompt_scope("Finish the widget work.");
    env.mock.push_about(
        &parent_scope,
        Reply::ToolCalls(vec![(
            "send_message".into(),
            json!({
                "to": child.id, "message": "Finish the widget work.", "run_in_background": true
            })
            .to_string(),
        )]),
    );
    env.mock.push_about(&parent_scope, Reply::Text("Waiting for the result.".into()));
    let reply = match case {
        "recovered" | "failure" => Reply::ToolCalls(vec![("read".into(), json!({"path": "missing-widget-file.txt"}).to_string())]),
        "empty" => Reply::Text(String::new()),
        _ => Reply::Text(REPORT.into()),
    };
    let gate = env.mock.push_gated_about(&child_scope, reply);
    if case == "recovered" {
        env.mock.push_about(&child_scope, Reply::Text(REPORT.into()));
    } else if case == "failure" {
        env.mock.push_about(&child_scope, Reply::Status(400));
    }
    // Force a naming request after scripting the continuation. Quoting the
    // prompts must not consume either actor's replies, regardless of timing.
    let naming = env
        .http
        .post(format!("{}/chat/completions", env.mock.base_url()))
        .json(&json!({"model": "m", "messages": [{"role": "user", "content": format!(
            "{} between a user and an agent:\n\nUser: outcome-parent: delegate widget work\nUser: Continue the widget work.\nUser: Finish the widget work.\nAssistant: quoted history",
            c6_testkit::NAMING
        )}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(naming.status(), reqwest::StatusCode::BAD_REQUEST, "naming must not take a scripted continuation");
    env.message(&id, "Continue the widget work.", false).await;
    assert_eq!(env.turn_ended_after(&id, seq).await, TurnEndReason::Completed);
    env.mock.push_about(&parent_scope, Reply::Text("Received the outcome.".into()));
    gate.notify_one();
    let (task, text) = eventually_or(
        "the terminal background notice",
        async || {
            let events = alpha.journal.events_after(&id, seq, u32::MAX).await.unwrap();
            let task = events.iter().find_map(|e| match &e.kind {
                Some(Kind::BackgroundTask(t)) if t.kind == "agent" && t.state != "started" => Some(t.clone()),
                _ => None,
            })?;
            let command = format!("task:{}:{}", task.task_id, task.state);
            let text = events.iter().find_map(|e| match &e.kind {
                Some(Kind::NoticeQueued(n)) if n.command_id == command => Some(n.text.clone()),
                _ => None,
            })?;
            Some((task, text))
        },
        || env.mock.log(),
    )
    .await;
    assert_eq!(task.exit_code != 0, case == "failure", "{task:?}\n{text}");
    if case == "report" {
        let journal = if remote { &beta.journal } else { &alpha.journal };
        let events = journal.events_after(&child.id, 0, u32::MAX).await.unwrap();
        for prompt in ["Plan widget work.", "Finish the widget work."] {
            let message = events
                .iter()
                .find_map(|e| match &e.kind {
                    Some(Kind::User(u)) if u.text == prompt => Some(u),
                    _ => None,
                })
                .expect("Task and SendMessage retain raw text");
            assert!(message.parent_grant.is_some());
            assert!(!message.human_origin);
        }
    }
    if case == "failure" {
        assert!(text.contains("status=\"failed\""), "{text}");
    } else {
        assert!(!text.contains("status=\"failed\""), "{text}");
        if case == "empty" {
            assert!(text.contains("completed with no output"), "{text}");
        } else {
            assert!(text.contains(REPORT), "{text}");
            assert!(!text.contains("Last message:"), "{text}");
        }
        if case == "recovered" {
            assert!(text.contains("Errors: 1"), "{text}");
        }
    }
    let child_events = eventually("both child turns to replicate", async || {
        let events = env.events(&child.id).await;
        let ends = events.iter().filter(|e| matches!(e.kind, EventKind::TurnEnded { .. })).count();
        (ends == 2).then_some(events)
    })
    .await;
    assert_eq!(child_events.iter().filter(|e| matches!(e.kind, EventKind::TurnStarted { .. })).count(), 2);
    let reason = child_events.iter().rev().find_map(|e| match e.kind {
        EventKind::TurnEnded { reason, .. } => Some(reason),
        _ => None,
    });
    assert_eq!(reason, Some(if case == "failure" { TurnEndReason::Error } else { TurnEndReason::Completed }));
    stop_a.cancel();
    stop_b.cancel();
}

/// Continuing in the background joins the new task to the existing child,
/// including when another child has the same description. A later continuation
/// may address the child by that new task id, not just its original session id.
#[tokio::test]
async fn a_background_continuation_links_its_existing_local_child() {
    background_continuation_identity(false).await;
}

#[tokio::test]
async fn a_background_continuation_links_its_existing_remote_child() {
    background_continuation_identity(true).await;
}

async fn background_continuation_identity(remote: bool) {
    let env = Env::new().await;
    let (sa, sb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (alpha, stop_a) = env.worker("alpha", sa.path()).await;
    let (_beta, stop_b) = env.worker("beta", sb.path()).await;
    let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    env.templates(json!([{"name": "far", "workers": ["beta"], "cwd": there.path().display().to_string(), "connection": "m", "model": "m", "agents": true}]))
        .await;
    let mut task = json!({"description": "same description", "prompt": "identity-child"});
    if remote {
        task["template"] = json!("far");
    }
    env.mock.push(Reply::ToolCalls(vec![("task".into(), task.to_string()), ("task".into(), task.to_string())]));
    env.mock.push(Reply::Text("First child done.".into()));
    env.mock.push(Reply::Text("Second child done.".into()));
    env.mock.push(Reply::Text("Both children done.".into()));
    let id = env.create(&alpha, here.path(), "identity-parent create both existing children").await;
    assert_eq!(env.turn_ended_after(&id, 0).await, TurnEndReason::Completed);
    // A short opening defers naming until a later turn. Let this opening's
    // unscripted naming request finish before adding scoped conversation
    // replies, which also match the opening quoted in a naming request.
    eventually("initial automatic naming finished", async || {
        env.head.state.store.setting(&format!("session_naming:{id}")).await.unwrap().is_none().then_some(())
    })
    .await;
    let originals: Vec<EventKind> =
        env.events(&id).await.into_iter().filter_map(|e| matches!(e.kind, EventKind::SubagentSpawned { .. }).then_some(e.kind)).collect();
    assert_eq!(originals.len(), 2);
    let child_id = match &originals[0] {
        EventKind::SubagentSpawned { child_session_id, description, remote: target, .. } => {
            assert_eq!(description, "same description");
            assert_eq!(target.is_some(), remote);
            child_session_id.clone()
        }
        _ => unreachable!(),
    };
    let sibling_id = match &originals[1] {
        EventKind::SubagentSpawned { child_session_id, description, .. } => {
            assert_eq!(description, "same description");
            assert_ne!(child_session_id, &child_id);
            child_session_id.clone()
        }
        _ => unreachable!(),
    };
    let sibling_events = env.events(&sibling_id).await;
    let mut to = child_id.clone();
    for run in 1..=2 {
        let seq = last_seq(&env.events(&id).await);
        let child_seq = last_seq(&env.events(&child_id).await);
        let message = format!("identity-continuation-{run}");
        env.mock.push_about(
            "identity-parent",
            Reply::ToolCalls(vec![("send_message".into(), json!({"to": to, "message": message, "run_in_background": true}).to_string())]),
        );
        env.mock.push_about("identity-parent", Reply::Text("Waiting for the continuation.".into()));
        let gate = env.mock.push_gated(Reply::Text(format!("Continuation {run} done.")));
        env.message(&id, &format!("continue identity {run}"), false).await;
        assert_eq!(env.turn_ended_after(&id, seq).await, TurnEndReason::Completed);
        let parent = eventually_or(
            "the continuation task's durable identity link",
            async || {
                let events = env.events(&id).await;
                let linked = events.iter().any(|e| e.seq > seq && matches!(e.kind, EventKind::SubagentSpawned { .. }));
                let started = events.iter().any(|e| {
                    e.seq > seq
                        && matches!(&e.kind,
                    EventKind::BackgroundTask { kind, state, .. } if kind == "agent" && state == "started")
                });
                (linked && started).then_some(events)
            },
            || env.mock.log(),
        )
        .await;
        let call_id = parent
            .iter()
            .find_map(|e| match &e.kind {
                EventKind::ToolResult { call_id, tool, is_error, output, .. } if e.seq > seq && tool == "send_message" => {
                    assert!(!is_error && output.starts_with("Sent to "), "{output}");
                    Some(call_id.clone())
                }
                _ => None,
            })
            .unwrap();
        let task_id = parent
            .iter()
            .find_map(|e| match &e.kind {
                EventKind::BackgroundTask { task_id, kind, state, .. } if e.seq > seq && kind == "agent" && state == "started" => {
                    Some(task_id.clone())
                }
                _ => None,
            })
            .unwrap();
        assert_ne!(task_id, to, "each run has a new task identity");
        let mut expected = originals[0].clone();
        if let EventKind::SubagentSpawned { call_id: call, background_task_id, .. } = &mut expected {
            *call = call_id.clone();
            *background_task_id = task_id.clone();
        }
        let links: Vec<_> = parent.iter().filter(|e| matches!(e.kind, EventKind::SubagentSpawned { .. })).collect();
        assert_eq!(links.len(), 2 + run);
        assert_eq!(links[0].kind, originals[0], "the original link is unchanged");
        assert_eq!(links[1].kind, originals[1], "the same-named sibling is unchanged");
        assert_eq!(links.last().unwrap().kind, expected, "only call/task change; child, description, agent, model and remote stay intact");
        let journal = alpha.journal.events_after(&id, 0, u32::MAX).await.unwrap();
        assert!(journal.iter().any(|e| matches!(&e.kind,
            Some(c6_proto::session_event::Kind::SubagentSpawned(sp))
                if sp.child_session_id == child_id && sp.call_id == call_id && sp.background_task_id == task_id)));
        assert_eq!(c6_worker::spawned_children(&journal).len(), 2, "run links do not duplicate children");
        eventually("the same child takes the continuation", async || {
            env.events(&child_id).await.into_iter().find(|e| {
                e.seq > child_seq
                    && matches!(&e.kind,
                EventKind::User { text, delegated_by, .. } if text == &message && delegated_by == &call_id)
            })
        })
        .await;
        assert_eq!(env.events(&sibling_id).await, sibling_events, "names do not route the continuation");
        assert_eq!(env.children(&id).await.len(), 2, "no duplicate session is created");
        let parent_seq = last_seq(&parent);
        env.mock.push_about("identity-parent", Reply::Text("Received the continuation report.".into()));
        gate.notify_one();
        assert_eq!(env.turn_ended_after(&child_id, child_seq).await, TurnEndReason::Completed);
        assert_eq!(env.turn_ended_after(&id, parent_seq).await, TurnEndReason::Completed);
        to = task_id;
    }

    // Matching descriptions never authorize a send, even when both match.
    let seq = last_seq(&env.events(&id).await);
    env.mock.push_about(
        "identity-parent",
        Reply::ToolCalls(vec![(
            "send_message".into(),
            json!({"to": "same description", "message": "Do not route by name.", "run_in_background": true}).to_string(),
        )]),
    );
    env.mock.push_about("identity-parent", Reply::Text("A durable id is required.".into()));
    env.mock.push_about("no subagent", Reply::Text("The message could not be delivered.".into()));
    env.message(&id, "try an ambiguous name", false).await;
    assert_eq!(env.turn_ended_after(&id, seq).await, TurnEndReason::Completed);
    let events = eventually("the invalid recipient notice", async || {
        let events = env.events(&id).await;
        events
            .iter()
            .any(|e| {
                e.seq > seq
                    && matches!(&e.kind,
            EventKind::NoticeQueued { text, .. } if text.contains("no subagent"))
            })
            .then_some(events)
    })
    .await;
    let (out, error) = result_of(&events, "send_message").unwrap();
    assert!(!error && out.starts_with("Sent to "), "{out}");
    assert!(!events.iter().any(|e| e.seq > seq && matches!(e.kind, EventKind::SubagentSpawned { .. })));

    stop_a.cancel();
    stop_b.cancel();
}

/// A failed background task no longer owns reports. A genuinely running
/// resumed child must still report the turn that takes its parent's steer.
#[tokio::test]
async fn a_failed_background_subagent_steered_after_failure_wakes_its_parent() {
    failed_background_resume(true).await;
}

#[tokio::test]
async fn a_failed_local_background_subagent_steered_into_its_next_turn_wakes_its_parent() {
    failed_background_resume(false).await;
}

async fn failed_background_resume(remote: bool) {
    let env = Env::new().await;
    let (sa, sb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (alpha, stop_a) = env.worker("alpha", sa.path()).await;
    let (_beta, stop_b) = env.worker("beta", sb.path()).await;
    let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    env.templates(json!([{"name": "far", "workers": ["beta"], "cwd": there.path().display().to_string(), "connection": "m", "model": "m", "agents": true}]))
        .await;
    let mut task = json!({"description": "failure probe", "prompt": "remote-failure-probe", "run_in_background": true});
    if remote {
        task["template"] = json!("far");
    }
    env.mock.push(Reply::ToolCalls(vec![("task".into(), task.to_string())]));
    env.mock.push_about("start failure probe", Reply::Text("Waiting for the failure probe.".into()));
    let failure = env.mock.push_gated(Reply::Broken("Partial report before the provider failed.".into()));
    // The transport retries a truncated response. Make its retry a
    // permanent provider error, rather than letting it consume a parent reply.
    env.mock.push(Reply::Error(400, "permanent provider failure".into()));
    let id = env.create(&alpha, here.path(), "start failure probe in background").await;
    assert_eq!(env.turn_ended_after(&id, 0).await, TurnEndReason::Completed);
    // Finish naming this opening before adding later scoped replies. With
    // only three words naming waits for the next turn, whose quoted inputs
    // can include the resume marker and consume its scripted conversation reply.
    eventually_or(
        "initial automatic naming finished",
        async || env.head.state.store.setting(&format!("session_naming:{id}")).await.unwrap().is_none().then_some(()),
        || env.mock.log(),
    )
    .await;
    let initial_end = last_seq(&env.events(&id).await);
    env.mock.push_about("start failure probe", Reply::Text("Acknowledged the failed background task.".into()));
    failure.notify_one();
    let (child_id, failed_notice) = eventually_or(
        "the failed background task reported",
        async || {
            let events = env.events(&id).await;
            let failed = events.iter().any(|e| {
                matches!(&e.kind,
            EventKind::BackgroundTask { state, exit_code, .. } if state == "finished" && *exit_code != 0)
            });
            let child = env.children(&id).await.into_iter().next()?;
            let notice = events.iter().find(|e| {
                e.seq > initial_end
                    && matches!(&e.kind,
                EventKind::User { command, .. } if command == "task-notification")
            })?;
            failed.then_some((child.id, notice.seq))
        },
        || env.mock.log(),
    )
    .await;
    // A User receipt precedes TurnStarted: turn_finished could still see
    // the initial turn's end and let the resume join the acknowledgement.
    assert_eq!(
        env.turn_ended_after(&id, failed_notice).await,
        TurnEndReason::Completed,
        "model trace:\n{}\nparent events:\n{:#?}",
        env.mock.log(),
        env.events(&id).await,
    );
    assert_eq!(env.turn_ended_after(&child_id, 0).await, TurnEndReason::Error);
    // Resume independently of the ended background task, as the queued
    // shell notices did in the incident. The parent's steer arrives after
    // the final model call starts, and is consumed at its next model step.
    let prelude = env.mock.push_gated(Reply::Text("Prelude, not the requested final report.".into()));
    env.message(&child_id, "prelude-probe", false).await;
    eventually("the child's final response streaming", async || {
        let running = env.head.state.store.session(&child_id).await.unwrap()?.status == "running";
        (running && env.mock.requests().iter().any(|r| r["messages"].to_string().contains("prelude-probe"))).then_some(())
    })
    .await;
    let seq = last_seq(&env.events(&id).await);
    env.mock.push_about(
        "resume failure probe",
        Reply::ToolCalls(vec![(
            "send_message".into(),
            json!({"to": child_id, "message": "finish after failure", "run_in_background": true}).to_string(),
        )]),
    );
    env.mock.push_about("resume failure probe", Reply::Text("The steer was sent.".into()));
    let gate = env.mock.push_gated(Reply::Text("Recovered final report.".into()));
    env.message(&id, "resume failure probe", false).await;
    // SendMessage returns immediately; its background sender then links the
    // report obligation to the existing child without starting another run.
    let parent_events = eventually("the steering parent idle", async || {
        let events = env.events(&id).await;
        let sent = result_of(&events, "send_message").is_some();
        let linked = events.iter().any(|e| {
            matches!(&e.kind,
            EventKind::SubagentSpawned { child_session_id, background_task_id, .. }
                if e.seq > seq && child_session_id == &child_id && !background_task_id.is_empty())
        });
        (sent && linked && events.iter().any(|e| e.seq > seq && matches!(e.kind, EventKind::TurnEnded { .. })) && turn_finished(&events))
            .then_some(events)
    })
    .await;
    let (sent, error) = result_of(&parent_events, "send_message").unwrap();
    assert!(!error && sent.starts_with("Sent to "), "{sent}\n{}", env.mock.log());
    assert_eq!(
        parent_events.iter().filter(|e| matches!(e.kind, EventKind::SubagentSpawned { .. })).count(),
        2,
        "steering links its background report obligation to the existing child"
    );
    if remote {
        assert_eq!(
            env.head.state.store.waiting_delegations(&child_id).await.unwrap().len(),
            1,
            "a steer owns a durable report obligation even after its background task failed"
        );
    }
    let parent_end = last_seq(&parent_events);
    env.mock.push_about("resume failure probe", Reply::Text("I received the recovered report.".into()));
    prelude.notify_one();
    gate.notify_one();
    let notice = eventually_or(
        "the final report to wake the parent",
        async || {
            env.events(&id).await.into_iter().find_map(|e| match e.kind {
                EventKind::User { text, command, .. }
                    if e.seq > parent_end && command == "task-notification" && text.contains("Recovered final report.") =>
                {
                    Some((e.seq, text))
                }
                _ => None,
            })
        },
        || env.mock.log(),
    )
    .await;
    let reason = env.turn_ended_after(&id, notice.0).await;
    assert_eq!(
        reason,
        TurnEndReason::Completed,
        "model trace:\n{}\nparent events:\n{:#?}\nchild events:\n{:#?}",
        env.mock.log(),
        env.events(&id).await,
        env.events(&child_id).await,
    );
    assert!(env.head.state.store.waiting_delegations(&child_id).await.unwrap().is_empty());
    stop_a.cancel();
    stop_b.cancel();
}

fn turn_finished(events: &[Event]) -> bool {
    events
        .iter()
        .rev()
        .find_map(|e| match e.kind {
            EventKind::TurnStarted { .. } => Some(false),
            EventKind::TurnEnded { .. } => Some(true),
            _ => None,
        })
        .unwrap_or(false)
}

/// A topology lead's authorized template runs as a session of its own on the worker
/// it names, in its folder, with its prompt before the task; the parent's
/// call gets its report, and SendMessage continues it through the head.
/// One agents may not start is refused, and not offered.
#[tokio::test]
async fn a_topology_lead_runs_an_external_template_on_another_worker() {
    let env = Env::new().await;
    let (sa, sb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (alpha, stop_a) = env.worker("alpha", sa.path()).await;
    let (beta, stop_b) = env.worker("beta", sb.path()).await;
    let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let there_path = there.path().canonicalize().unwrap().display().to_string();
    env.templates(json!([
        {"name": "over-there", "description": "Work in the other project", "workers": ["beta"], "cwd": there_path,
         "connection": "m", "model": "m", "agents": true, "prompt": "Be brief.\n\n{{input}}"},
        {"name": "private", "workers": ["beta"], "cwd": there_path, "connection": "m", "model": "m", "prompt": "x"}
    ]))
    .await;
    let topology: c6_api::topology::Topology = env
        .http
        .post(format!("{}/topologies?realm=home", env.api))
        .header("x-c6-realm", "home")
        .json(
            &json!({"id": "", "name": "Widget checks", "kind": "review", "autonomous": false, "playbook": "Review the labels.", "roles": [
                {"name": "lead", "count": 1, "prompt": "Lead the review.", "capabilities": {"read_only": true}},
                {"name": "reviewer", "count": 1, "prompt": "Check the labels.", "capabilities": {"read_only": true}}
            ]}),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    // The parent asks for the template; the subagent runs on beta.
    env.mock.push(Reply::ToolCalls(vec![(
        "task".into(),
        json!({"description": "look there", "prompt": "Where are you?", "template": "over-there"}).to_string(),
    )]));
    env.mock.push(Reply::ToolCalls(vec![("bash".into(), r#"{"command":"pwd"}"#.into())]));
    env.mock.push(Reply::Text("I am in the other project.".into()));
    env.mock.push(Reply::Text("Done.".into()));
    let id = env.create_with_topology(&alpha, here.path(), "go", Some(&topology.id)).await;
    assert_eq!(env.turn_ended_after(&id, 0).await, TurnEndReason::Completed);

    // Task offered the template agents may start, not the other.
    let first = &env.mock.requests()[0];
    let task = first["tools"].as_array().unwrap().iter().find(|t| t["function"]["name"] == "task").unwrap();
    assert_eq!(task["function"]["parameters"]["properties"]["template"]["enum"], json!(["over-there"]));
    assert!(
        task["function"]["description"]
            .as_str()
            .unwrap()
            .contains(&format!("- over-there (runs on beta:{there_path}, m · m): Work in the other project"))
    );

    let events = env.events(&id).await;
    let (call_id, child_id, remote) = events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::SubagentSpawned { call_id, child_session_id, remote, .. } => {
                Some((call_id.clone(), child_session_id.clone(), remote.clone()))
            }
            _ => None,
        })
        .unwrap();
    let remote = remote.expect("a remote subagent");
    assert_eq!((remote.template.as_str(), remote.worker_name.as_str()), ("over-there", "beta"));
    let (out, is_error) = result_of(&events, "task").unwrap();
    assert!(!is_error && out.contains("I am in the other project.") && out.contains(&format!("[subagent session {child_id}]")), "{out}");

    // The child: on beta, in the template's folder, linked to the call.
    let child = env.children(&id).await.into_iter().find(|c| c.id == child_id).unwrap();
    assert_eq!(child.worker_id, beta.identity.meta.worker_id.0);
    assert_eq!(child.parent_call_id.as_deref(), Some(call_id.as_str()));
    assert!(child.labels.contains(&"template:over-there".to_owned()) && child.labels.contains(&format!("started-by:{id}")));
    let child_events = env.events(&child_id).await;
    let started_tools = |events: &[Event]| {
        events
            .iter()
            .find_map(|e| match &e.kind {
                EventKind::Started { tools, .. } => Some(tools.clone()),
                _ => None,
            })
            .unwrap()
    };
    assert!(!started_tools(&events).iter().any(|t| t == "write"), "the lead is read-only");
    assert!(started_tools(&child_events).iter().any(|t| t == "write"), "the external child uses its own tool permissions");
    let child_started = env.head.state.store.events_after(&child_id, 0, 1).await.unwrap().pop().unwrap();
    let Some(c6_proto::session_event::Kind::Started(child_started)) = child_started.kind else {
        panic!("expected the child's Started event")
    };
    assert!(child_started.topology_role.is_empty() && child_started.topology_assignment.is_none());
    let first_message = child_events.iter().find_map(|e| match &e.kind {
        EventKind::User { text, .. } => Some(text.clone()),
        _ => None,
    });
    assert_eq!(first_message.as_deref(), Some("Be brief.\n\nWhere are you?"));
    let (pwd, _) = result_of(&child_events, "bash").unwrap();
    assert!(pwd.contains(&there_path), "{pwd}");
    // The report reached the parent's log: nothing left to deliver.
    let alpha_id = alpha.identity.meta.worker_id;
    eventually("the report command done", async || {
        env.head.state.store.pending_commands(alpha_id, 0).await.unwrap().is_empty().then_some(())
    })
    .await;

    // SendMessage continues it, with its conversation, on beta.
    let seq = last_seq(&env.events(&id).await);
    let scope = user_prompt_scope("ask it again");
    env.mock
        .push_about(&scope, Reply::ToolCalls(vec![("send_message".into(), json!({"to": child_id, "message": "Once more."}).to_string())]));
    let child_gate = env.mock.push_gated_about(&user_prompt_scope("Once more."), Reply::Text("Still in the other project.".into()));
    env.mock.push_about(&scope, Reply::Text("Message queued.".into()));
    env.message(&id, "ask it again", false).await;
    assert_eq!(env.turn_ended_after(&id, seq).await, TurnEndReason::Completed);
    let parent = env.events(&id).await;
    let (out, error) = result_of(&parent, "send_message").unwrap();
    assert!(!error);
    let task = out
        .strip_prefix(&format!("Sent to {child_id}; its reply/report arrives as a notice (task "))
        .and_then(|rest| rest.strip_suffix(")."))
        .expect("SendMessage returned a task id while the child is gated");
    let seq = last_seq(&parent);
    let scope = user_prompt_scope("wait for the continuation");
    env.mock.push_about(
        &scope,
        Reply::ToolCalls(vec![("wait_for".into(), json!({"task": task, "until": "finished", "timeout": 900}).to_string())]),
    );
    env.message(&id, "wait for the continuation", false).await;
    assert_eq!(env.turn_ended_after(&id, seq).await, TurnEndReason::Completed);
    let parent = env.events(&id).await;
    let call = parent
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolResult { call_id, tool, output, is_error: false, .. }
                if tool == "wait_for" && output.contains(c6_tools::subscriptions::WAIT_ACCEPTED) =>
            {
                Some(call_id)
            }
            _ => None,
        })
        .expect("wait_for accepted the task id returned by SendMessage");
    let receipt = format!("subscription:{call}");
    env.mock.push_about(&format!("{task} reached finished"), Reply::Text("Received the remote report.".into()));
    child_gate.notify_one();
    assert_eq!(env.turn_ended_after(&id, last_seq(&parent)).await, TurnEndReason::Completed);
    let events = eventually("the head to acknowledge the subscribed report", async || {
        env.head.state.store.pending_commands(alpha_id, 0).await.unwrap().is_empty().then_some(())?;
        Some(env.events(&id).await)
    })
    .await;
    let delivered: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::User { command_id, text, .. } if text.contains("Still in the other project.") => Some(command_id),
            _ => None,
        })
        .collect();
    assert_eq!(delivered, [&receipt], "the wait notice replaces the ordinary report");
    assert!(!events.iter().any(|e| matches!(&e.kind, EventKind::NoticeQueued { command_id, text, .. }
        if command_id != &receipt && text.contains("Still in the other project."))));
    let delegated = env.events(&child_id).await.into_iter().find_map(|e| match e.kind {
        EventKind::User { text, delegated_by, .. } if text == "Once more." => Some(delegated_by),
        _ => None,
    });
    assert!(delegated.is_some_and(|d| !d.is_empty()), "the head says which call sent it");

    // Archive is a root action, including for remote children.
    let r = env.http.patch(format!("{}/sessions/{child_id}", env.api)).json(&json!({"archived": true})).send().await.unwrap();
    assert!(!r.status().is_success());
    let before = env.mock.requests().len();
    let seq = last_seq(&env.events(&id).await);
    let scope = user_prompt_scope("resume our work");
    let gate = env.mock.push_gated_about(
        &scope,
        Reply::ToolCalls(vec![("send_message".into(), json!({"to": child_id, "message": "Continue the archived work."}).to_string())]),
    );
    env.mock.push_about(&user_prompt_scope("Continue the archived work."), Reply::Text("The remote work was resumed.".into()));
    env.mock.push_about(&scope, Reply::Text("Queued it again.".into()));
    env.mock.push_about("The remote work was resumed.", Reply::Text("Ok again.".into()));
    env.message(&id, "resume our work", false).await;
    eventually("the gated parent request", || async {
        env.mock.requests()[before..].iter().any(|r| r["messages"].to_string().contains(&scope)).then_some(())
    })
    .await;
    env.http.patch(format!("{}/sessions/{id}", env.api)).json(&json!({"archived": true})).send().await.unwrap().error_for_status().unwrap();
    for sid in [&id, &child_id] {
        assert_ne!(env.head.state.store.session(sid).await.unwrap().unwrap().archived, 0);
    }
    gate.notify_one();
    assert_eq!(env.turn_ended_after(&id, seq).await, TurnEndReason::Completed);
    let parent_events = eventually("the restored child's delivered report", async || {
        let events = env.events(&id).await;
        events
            .iter()
            .any(|e| {
                e.seq > seq
                    && matches!(&e.kind,
            EventKind::User { text, .. } if text.contains("The remote work was resumed."))
            })
            .then_some(events)
    })
    .await;
    let report_seq = parent_events
        .iter()
        .find(|e| matches!(&e.kind, EventKind::User { text, .. } if text.contains("The remote work was resumed.")))
        .unwrap()
        .seq;
    assert_eq!(env.turn_ended_after(&id, report_seq).await, TurnEndReason::Completed);
    let child_events = env.events(&child_id).await;
    let (out, is_error) = result_of(&parent_events, "send_message").unwrap();
    assert!(!is_error && out.starts_with("Sent to "), "{out}");
    for sid in [&id, &child_id] {
        assert_eq!(env.head.state.store.session(sid).await.unwrap().unwrap().archived, 0);
    }
    assert!(parent_events.iter().chain(&child_events).any(|event| matches!(&event.kind,
        EventKind::Notice { title, message, .. } if title == "unarchived to continue" || message == "unarchived to continue")));

    // A template agents may not start is refused.
    let seq = last_seq(&env.events(&id).await);
    env.mock
        .push(Reply::ToolCalls(vec![("task".into(), json!({"description": "sneak", "prompt": "x", "template": "private"}).to_string())]));
    env.mock.push(Reply::Text("Refused.".into()));
    env.message(&id, "try the private one", false).await;
    env.turn_ended_after(&id, seq).await;
    let (out, is_error) = result_of(&env.events(&id).await, "task").unwrap();
    assert!(is_error && out.contains("not one agents may start") && out.contains("over-there"), "{out}");

    // Specifying a topology role with an otherwise launchable template starts nothing.
    let seq = last_seq(&env.events(&id).await);
    env.mock.push(Reply::ToolCalls(vec![(
        "task".into(),
        json!({"description": "mixed delegation", "prompt": "Check the labels.", "template": "over-there", "role": "reviewer"}).to_string(),
    )]));
    env.mock.push(Reply::Text("Refused the mixed request.".into()));
    env.message(&id, "try both choices", false).await;
    assert_eq!(env.turn_ended_after(&id, seq).await, TurnEndReason::Completed);
    let (out, is_error) = result_of(&env.events(&id).await, "task").unwrap();
    assert!(is_error && out.contains("choose either template or a topology role, not both"), "{out}");
    assert_eq!(env.children(&id).await.len(), 1);
    stop_a.cancel();
    stop_b.cancel();
}

/// Stopping the parent's turn stops the remote subagent's, and the call
/// gets what it did. Your message to the subagent afterwards reaches the
/// parent as a notice (here waking it).
#[tokio::test]
async fn stopping_and_messaging_a_remote_subagent() {
    stopping_and_messaging_remote(false).await;
}

#[tokio::test]
async fn api_message_to_a_remote_subagent_names_its_scoped_token() {
    stopping_and_messaging_remote(true).await;
}

async fn stopping_and_messaging_remote(via_api: bool) {
    let env = Env::new().await;
    let (sa, sb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (alpha, stop_a) = env.worker("alpha", sa.path()).await;
    let (_beta, stop_b) = env.worker("beta", sb.path()).await;
    let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    env.templates(json!([{"name": "far", "workers": ["beta"], "cwd": there.path().display().to_string(), "connection": "m", "model": "m", "agents": true}]))
        .await;

    env.mock.push(Reply::ToolCalls(vec![(
        "task".into(),
        json!({"description": "slow", "prompt": "Take your time.", "template": "far"}).to_string(),
    )]));
    let child_prompt = user_prompt_scope("Take your time.");
    let _gate = env.mock.push_gated_about(&child_prompt, Reply::Text("never finishes".into()));
    let id = env.create(&alpha, here.path(), "go").await;
    let child_id = eventually("the subagent working", async || {
        let c = env.children(&id).await.into_iter().next()?;
        (c.status == c6_api::SessionStatus::Running).then_some(c.id)
    })
    .await;
    // Running is published before the child necessarily reaches the provider.
    // Interrupt only once this turn has taken its gated response.
    eventually("the child to reach the gated model response", async || {
        env.mock.requests().iter().any(|r| r["messages"].to_string().contains(&child_prompt)).then_some(())
    })
    .await;

    let r = env.http.post(format!("{}/sessions/{id}/interrupt", env.api)).send().await.unwrap();
    assert!(r.status().is_success());
    assert_eq!(env.turn_ended_after(&id, 0).await, TurnEndReason::Interrupted);
    assert_eq!(env.turn_ended_after(&child_id, 0).await, TurnEndReason::Interrupted);
    let (out, is_error) = result_of(&env.events(&id).await, "task").unwrap();
    assert!(is_error && out.contains(&format!("<subagent id=\"{child_id}\" status=\"interrupted\" turns=")), "stopped by this call: {out}");

    // You message the subagent and tick wake: the parent hears and acts.
    let seq = last_seq(&env.events(&id).await);
    env.mock.push(Reply::Text("Fixed by hand.".into()));
    env.mock.push(Reply::Text("Noted.".into()));
    let secret = if via_api {
        let token = env.head.state.store.create_api_token("ops-controller", Some("home")).await.unwrap().token.unwrap();
        let r = env
            .http
            .post(format!("{}/sessions/{child_id}/messages", env.api))
            .bearer_auth(&token)
            .json(&json!({"text": "Just fix it.", "wake": true}))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "{}", r.status());
        Some(token)
    } else {
        // Explicit browser sign-in, not an origin-less test request.
        let token = env.head.state.store.create_login_link().await.unwrap();
        let signed_in = env.http.post(format!("{}/auth/link", env.api)).json(&json!({"token": token})).send().await.unwrap();
        let cookie = signed_in.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap();
        let r = env
            .http
            .post(format!("{}/sessions/{child_id}/messages", env.api))
            .header(reqwest::header::COOKIE, cookie)
            .header("x-c6-realm", "home")
            .json(&json!({"text": "Just fix it.", "wake": true}))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "{}", r.status());
        None
    };
    assert_eq!(env.turn_ended_after(&id, seq).await, TurnEndReason::Completed);
    let notice = env.events(&id).await.into_iter().find_map(|e| match e.kind {
        EventKind::User { text, command, .. } if command == "task-notification" => Some(text),
        _ => None,
    });
    let notice = notice.expect("a notice");
    let label = if via_api {
        format!("Sent to subagent {child_id} via the API (token \"ops-controller\"): \"Just fix it.\"")
    } else {
        format!("The user messaged subagent {child_id} directly: \"Just fix it.\"")
    };
    assert!(notice.contains(&label) && notice.contains("Fixed by hand."), "{notice}");
    let logged = env.head.state.store.events_after(&child_id, 0, i64::MAX).await.unwrap();
    let input = logged
        .iter()
        .find_map(|e| match &e.kind {
            Some(c6_proto::session_event::Kind::User(u)) if u.text == "Just fix it." => Some(u),
            _ => None,
        })
        .unwrap();
    assert_eq!(input.human_origin, !via_api);
    assert_eq!(input.api_origin.as_ref().map(|o| o.token_name.as_str()), via_api.then_some("ops-controller"));
    if let Some(secret) = secret {
        assert!(!notice.contains(&secret), "the token secret never enters the report");
    }
    stop_a.cancel();
    stop_b.cancel();
}

/// The parent's worker restarts while its call waits: the call gets a
/// result saying the subagent runs on, and its report, which comes while
/// that worker is away, arrives once it is back, waking the parent.
#[tokio::test]
async fn a_parent_restart_still_gets_the_report() {
    let env = Env::new().await;
    let (sa, sb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (alpha, stop_a) = env.worker("alpha", sa.path()).await;
    let (_beta, stop_b) = env.worker("beta", sb.path()).await;
    let (here, there) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    env.templates(json!([{"name": "far", "workers": ["beta"], "cwd": there.path().display().to_string(), "connection": "m", "model": "m", "agents": true}]))
        .await;

    env.mock
        .push(Reply::ToolCalls(vec![("task".into(), json!({"description": "long", "prompt": "Count.", "template": "far"}).to_string())]));
    let gate = env.mock.push_gated(Reply::Text("Counted to ten.".into()));
    env.mock.push(Reply::Text("Got the count.".into()));
    let id = env.create(&alpha, here.path(), "go").await;
    let child_id = eventually("the subagent working", async || {
        let c = env.children(&id).await.into_iter().next()?;
        (c.status == c6_api::SessionStatus::Running).then_some(c.id)
    })
    .await;

    // alpha goes away; the subagent finishes meanwhile.
    let alpha_id = alpha.identity.meta.worker_id;
    stop_a.cancel();
    drop(alpha);
    eventually("alpha offline", async || {
        let w = env.head.state.registry.get(alpha_id);
        w.is_none().then_some(())
    })
    .await;
    gate.notify_one();
    assert_eq!(env.turn_ended_after(&child_id, 0).await, TurnEndReason::Completed);
    eventually("the report waiting for alpha", async || {
        (!env.head.state.store.pending_commands(alpha_id, 0).await.unwrap().is_empty()).then_some(())
    })
    .await;

    // Back: the waiting call is closed, and the report wakes the parent.
    let (_alpha, stop_a) = run_worker(sa.path()).await;
    let notice = eventually_or(
        "the report as a notice",
        async || {
            env.events(&id).await.into_iter().find_map(|e| match e.kind {
                EventKind::User { text, command, .. } if command == "task-notification" => Some(text),
                _ => None,
            })
        },
        || env.mock.log(),
    )
    .await;
    assert!(notice.contains("Counted to ten."), "{notice}");
    let producer_events = env.head.state.store.events_after(&id, 0, i64::MAX).await.unwrap();
    let report = producer_events
        .iter()
        .find_map(|e| match &e.kind {
            Some(c6_proto::session_event::Kind::User(u)) if u.command == "task-notification" => Some(u),
            _ => None,
        })
        .unwrap();
    let metadata = report.task_notice.as_ref().expect("remote report metadata survived the parent's restart");
    assert_eq!(
        (metadata.kind.as_str(), metadata.title.as_str(), metadata.session_id.as_str(), metadata.status.as_str()),
        ("subagent", "long", child_id.as_str(), "completed")
    );
    assert_eq!(metadata.markdown, "Counted to ten.");
    let queued = producer_events
        .iter()
        .find_map(|e| match &e.kind {
            Some(c6_proto::session_event::Kind::NoticeQueued(n)) => n.task_notice.as_ref(),
            _ => None,
        })
        .unwrap();
    assert_eq!(queued, metadata);
    let events = env.events(&id).await;
    let (out, _) = result_of(&events, "task").unwrap();
    assert!(out.contains(&format!("<subagent id=\"{child_id}\" status=\"running\" on=\"beta\"/>")), "{out}");
    let seq = events.iter().find(|e| matches!(&e.kind, EventKind::User { command, .. } if command == "task-notification")).unwrap().seq;
    assert_eq!(env.turn_ended_after(&id, seq).await, TurnEndReason::Completed);
    eventually("the report command done", async || {
        env.head.state.store.pending_commands(alpha_id, 0).await.unwrap().is_empty().then_some(())
    })
    .await;
    stop_a.cancel();
    stop_b.cancel();
}
