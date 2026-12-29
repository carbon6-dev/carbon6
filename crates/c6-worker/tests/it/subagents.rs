//! Subagents as sessions (docs/subagents.md): the parent's log links to the
//! child, the child runs as its own actor, and an interrupt or a worker
//! restart leaves what it did in its log.

use std::cell::RefCell;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use c6_api::{Event, EventKind, Session, SessionDetail, SessionStatus, TurnEndReason};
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

    async fn enroll(&self, state: &Path) {
        let e = c6_head::api::new_enrollment(&self.head.state, None).await.unwrap();
        enroll::enroll(&e.token).await.unwrap().save(state).unwrap();
    }

    async fn create(&self, worker: &Worker, cwd: &Path, prompt: &str) -> String {
        let s: Value = self
            .http
            .post(format!("{}/sessions", self.api))
            .json(&json!({"worker_id": worker.identity.meta.worker_id.0, "cwd": cwd.display().to_string(), "connection_id": self.conn_id, "model": "m", "prompt": prompt}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        s["id"].as_str().unwrap().to_owned()
    }

    async fn detail(&self, id: &str) -> Option<SessionDetail> {
        self.http.get(format!("{}/sessions/{id}", self.api)).send().await.ok()?.json().await.ok()
    }

    async fn events(&self, id: &str) -> Vec<Event> {
        self.http.get(format!("{}/sessions/{id}/events", self.api)).send().await.unwrap().json().await.unwrap()
    }

    async fn children(&self, id: &str) -> Vec<Session> {
        self.http.get(format!("{}/sessions/{id}/children", self.api)).send().await.unwrap().json().await.unwrap()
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

fn turn_end(events: &[Event]) -> Option<TurnEndReason> {
    events.iter().rev().find_map(|e| match &e.kind {
        EventKind::TurnEnded { reason, .. } => Some(*reason),
        _ => None,
    })
}

/// How the last turn ended, if it ended after `seq`: other events after
/// `seq` (a subagent's progress) don't make an earlier turn's end count.
fn turn_end_after(events: &[Event], seq: u64) -> Option<TurnEndReason> {
    events.iter().rev().take_while(|e| e.seq > seq).find_map(|e| match &e.kind {
        EventKind::TurnEnded { reason, .. } => Some(*reason),
        _ => None,
    })
}

/// Normal subagent publications belong to the root sink, including the old
/// events summarized for independently opened transcript and Outputs feeds.
#[tokio::test]
async fn normal_subagent_publication_replays_to_independent_root_subscribers() {
    use futures::StreamExt;
    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let (worker, stop) = run_worker(state.path()).await;
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("report.html"), "<h1>Subagent report</h1>").unwrap();
    env.mock.push(Reply::ToolCalls(vec![("task".into(), r#"{"description":"Report publisher","prompt":"Publish report.html."}"#.into())]));
    env.mock.push(Reply::ToolCalls(vec![("publish_file".into(), r#"{"path":"report.html","title":"Subagent report"}"#.into())]));
    env.mock.push(Reply::Text("Published the report.".into()));
    env.mock.push(Reply::Text("The report is ready.".into()));
    let root = env.create(&worker, project.path(), "Delegate the report publication").await;
    let root_events = eventually("root turn and its subagent publication to finish", async || {
        let events = env.events(&root).await;
        (turn_end(&events).is_some() && events.iter().any(|e| matches!(e.kind, EventKind::Output { .. }))).then_some(events)
    })
    .await;
    let child = root_events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::SubagentSpawned { child_session_id, .. } => Some(child_session_id.clone()),
            _ => None,
        })
        .unwrap();
    assert!(
        !env.events(&child).await.iter().any(|e| matches!(e.kind, EventKind::Output { .. })),
        "normal child publishes to root, not its own log"
    );
    let published = root_events.iter().find(|e| matches!(e.kind, EventKind::Output { .. })).unwrap().clone();
    let first_end = root_events.last().unwrap().seq;
    env.mock.push(Reply::Text("A later root turn.".into()));
    env.http
        .post(format!("{}/sessions/{root}/messages", env.api))
        .json(&json!({"text":"Continue after the publication"}))
        .send()
        .await
        .unwrap();
    eventually("the later root turn to end", async || turn_end_after(&env.events(&root).await, first_end)).await;
    let address = format!("ws://127.0.0.1:{}/api/v1/sessions/{root}/stream?after=0&tail=1", env.head.ui_addrs[0].port());
    for _ in 0..2 {
        let (mut socket, _) = tokio_tungstenite::connect_async(&address).await.unwrap();
        let (mut from, mut seen) = (None, Vec::new());
        loop {
            let msg = c6_testkit::within("the root replay", socket.next()).await.unwrap().unwrap();
            let tokio_tungstenite::tungstenite::Message::Text(text) = msg else { continue };
            match serde_json::from_str::<c6_api::StreamMsg>(&text).unwrap() {
                c6_api::StreamMsg::Window { from: first } => from = Some(first),
                c6_api::StreamMsg::Event { event } => seen.push(event),
                c6_api::StreamMsg::Synced => break,
                _ => {}
            }
        }
        assert!(from.unwrap() > published.seq, "publication precedes the tail window");
        assert!(seen.contains(&published), "independent root subscribers receive the identical old Output event in their summaries");
    }
    stop.cancel();
    env.head.shutdown().await.unwrap();
}

/// The parent's log names the child, the child's first message is the
/// task (the subagent note goes to the model only), and stopping the parent
/// stops the child, whose finished tool calls stay in its log.
#[tokio::test]
async fn a_subagent_is_a_session_and_stops_with_its_parent() {
    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let (worker, stop) = run_worker(state.path()).await;
    let project = tempfile::tempdir().unwrap();

    env.mock.push(Reply::ToolCalls(vec![("task".into(), r#"{"description":"dig","prompt":"Look for the needle."}"#.into())]));
    env.mock.push(Reply::ToolCalls(vec![("bash".into(), r#"{"command":"echo found-half"}"#.into())])); // the subagent
    let _gate = env.mock.push_gated(Reply::Text("never finishes".into())); // the subagent, stuck
    let id = env.create(&worker, project.path(), "go").await;

    // The parent's log links to the child while it runs.
    let child = eventually("subagent spawned", async || {
        env.events(&id).await.into_iter().find_map(|e| match e.kind {
            EventKind::SubagentSpawned { call_id, child_session_id, description, .. } => Some((call_id, child_session_id, description)),
            _ => None,
        })
    })
    .await;
    assert_eq!(child.2, "dig");
    let child_id = child.1;
    eventually("the subagent's command ran", async || {
        env.events(&child_id)
            .await
            .iter()
            .any(|e| matches!(&e.kind, EventKind::ToolResult { output, .. } if output.contains("found-half")))
            .then_some(())
    })
    .await;
    let children = env.children(&id).await;
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].id, child_id);
    assert_eq!(children[0].parent_call_id.as_deref(), Some(child.0.as_str()));

    let events = env.events(&child_id).await;
    let (text, prompt, delegated_by) = events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::User { text, prompt, delegated_by, .. } => Some((text.clone(), prompt.clone(), delegated_by.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(text, "Look for the needle.");
    assert!(prompt.starts_with("Look for the needle.") && prompt.contains("subagent"), "{prompt}");
    assert_eq!(delegated_by, child.0);
    // Subagents are not rewound: no checkpoints of their own.
    assert!(!events.iter().any(|e| matches!(e.kind, EventKind::Checkpoint { .. })));

    // Stopping the parent stops the child; both turns end as interrupted.
    let r = env.http.post(format!("{}/sessions/{id}/interrupt", env.api)).send().await.unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    let child_events = eventually("the subagent stopped", async || {
        let ev = env.events(&child_id).await;
        (turn_end(&ev) == Some(TurnEndReason::Interrupted)).then_some(ev)
    })
    .await;
    assert!(child_events.iter().any(|e| matches!(&e.kind, EventKind::ToolResult { output, .. } if output.contains("found-half"))));
    eventually("the interrupted child releases its tree slot", async || {
        (worker.sessions.task_state(&child_id, &child.0)["slot"] == false).then_some(())
    })
    .await;
    let parent = eventually("the parent stopped", async || {
        let ev = env.events(&id).await;
        (turn_end(&ev) == Some(TurnEndReason::Interrupted)).then_some(ev)
    })
    .await;
    let task_result = parent
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolResult { tool, output, is_error, .. } if tool == "task" => Some((output.clone(), *is_error)),
            _ => None,
        })
        .unwrap();
    assert!(task_result.1, "{task_result:?}");
    // What the parent gets: the subagent's id and what it did so far.
    let out = &task_result.0;
    assert!(out.contains(&format!("<subagent id=\"{child_id}\" status=\"interrupted\"")), "{out}");
    assert!(out.contains("tool_calls=\"1\"") && out.contains("turns=\"1\""), "{out}");
    assert!(out.contains("send it a message"), "the partial prompt follows: {out}");
    let d = env.detail(&child_id).await.unwrap();
    assert_eq!(d.session.status, SessionStatus::Idle);
    assert_eq!(d.session.end_reason, Some(TurnEndReason::Interrupted));
    stop.cancel();
}

/// A worker that restarts while a subagent runs closes both turns; the
/// child's log, as far as it got, is on the head like the worker's.
#[tokio::test]
async fn a_worker_restart_keeps_the_subagents_log() {
    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let first = crate::open_worker(state.path()).await;
    let worker_id = first.identity.meta.worker_id;
    let (tx, mut rx) = watch::channel(ConnState::Connecting);
    let stop_first = CancellationToken::new();
    let first_conn = tokio::spawn(conn::run(first.clone(), tx, stop_first.clone()));
    c6_testkit::within("the worker to attach", rx.wait_for(|s| matches!(s, ConnState::Attached { .. }))).await.unwrap();
    let project = tempfile::tempdir().unwrap();

    env.mock.push(Reply::ToolCalls(vec![("task".into(), r#"{"description":"dig","prompt":"Dig."}"#.into())]));
    env.mock.push(Reply::ToolCalls(vec![("bash".into(), r#"{"command":"echo partial"}"#.into())]));
    let _gate = env.mock.push_gated(Reply::Text("never finishes".into()));
    let id = env.create(&first, project.path(), "go").await;
    let last_poll = RefCell::default();
    let diagnostics = || {
        let last_poll = last_poll.borrow();
        let (parent, child): &(_, Option<(String, SessionStatus, Vec<Event>)>) = &last_poll;
        let child = child.as_ref().map_or_else(
            || "no child visible to the head".to_owned(),
            |(id, status, events)| format!("child {id} ({status:?}) transcript: {events:#?}"),
        );
        format!("parent {id} transcript: {parent:#?}\n{child}\nmock model exchanges:\n{}", env.mock.log())
    };
    let child_id = eventually_or(
        "subagent working before the worker restart",
        async || {
            let (parent, children) = tokio::join!(env.events(&id), env.children(&id));
            let child = if let Some(c) = children.into_iter().next() {
                let events = env.events(&c.id).await;
                Some((c.id, c.status, events))
            } else {
                None
            };
            *last_poll.borrow_mut() = (parent, child);
            let last_poll = last_poll.borrow();
            let (parent, child) = &*last_poll;
            if turn_end(parent) == Some(TurnEndReason::Error) {
                return Some(Err("parent turn ended in error"));
            }
            let (child_id, _, events) = child.as_ref()?;
            if turn_end(events) == Some(TurnEndReason::Error) {
                return Some(Err("child turn ended in error"));
            }
            events.iter().find_map(|e| match &e.kind {
                EventKind::ToolResult { tool, output, is_error, .. } if tool == "bash" => {
                    Some(if !is_error && output.contains("partial") {
                        Ok(child_id.clone())
                    } else {
                        Err("child bash did not return the expected partial output")
                    })
                }
                _ => None,
            })
        },
        &diagnostics,
    )
    .await
    .unwrap_or_else(|why| panic!("before the worker restart: {why}\n{}", diagnostics()));

    wait_for_gated_bash_result(&env).await;
    // The child resumes first; its durable report then wakes the parent.
    env.mock.push(Reply::Text("Finished digging.".into()));
    env.mock.push(Reply::Text("Carried on.".into()));
    stop_first.cancel();
    c6_testkit::within("the worker connection to stop", first_conn).await.unwrap().unwrap();
    eventually("the head to see the worker offline", async || env.head.state.registry.get(worker_id).is_none().then_some(())).await;
    drop(first);
    let (second, stop_second) = run_worker(state.path()).await;
    // Both turns are closed as cut short, and the head has each log as the
    // worker does (the parent then goes on by itself, docs/restarts.md §4,
    // so they agree once it settles).
    for sid in [&id, &child_id] {
        eventually("turn closed, and head and worker agreeing", async || {
            let ev = env.events(sid).await;
            let closed = ev.iter().any(|e| matches!(e.kind, EventKind::TurnEnded { reason: TurnEndReason::WorkerRestarted, .. }));
            let idle = env.detail(sid).await?.session.status == SessionStatus::Idle;
            (closed && idle).then_some(())
        })
        .await;
        // Receipts are deliberately hidden from the transcript API. Wait
        // for replication, then compare the full durable logs, not a
        // visible-event count taken before the receipt reached the head.
        eventually("head and worker logs agree including report receipts", async || {
            let (_, journal) = second.journal.load_session(sid).await.unwrap().unwrap();
            let head = env.head.state.store.events_after(sid, 0, i64::MAX).await.unwrap();
            (head == journal).then_some(())
        })
        .await;
    }
    let ev = env.events(&child_id).await;
    assert!(ev.iter().any(|e| matches!(&e.kind, EventKind::ToolResult { output, .. } if output.contains("partial"))));
    // The parent's call identifies the surviving child, not a lost task.
    let parent = env.events(&id).await;
    let out = parent
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolResult { tool, output, .. } if tool == "task" => Some(output.clone()),
            _ => None,
        })
        .unwrap();
    assert!(out.contains(&format!("<subagent id=\"{child_id}\" status=\"running\"")), "{out}");
    eventually("the foreground report to wake the parent", async || {
        env.events(&id)
            .await
            .iter()
            .any(|e| matches!(&e.kind, EventKind::User {text, ..} if text.contains("Finished digging.")))
            .then_some(())
    })
    .await;
    stop_second.cancel();
}

/// A subagent that edited files, then failed: its digest names the files it
/// changed (its own successful edits only) and its last error.
#[tokio::test]
async fn a_failed_subagent_reports_its_changes() {
    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let (worker, stop) = run_worker(state.path()).await;
    let project = tempfile::tempdir().unwrap();
    let file = project.path().join("notes.txt");

    env.mock.push(Reply::ToolCalls(vec![("task".into(), r#"{"description":"write","prompt":"Write notes."}"#.into())]));
    env.mock.push(Reply::ToolCalls(vec![("write".into(), json!({"path": file.display().to_string(), "content": "hi"}).to_string())]));
    env.mock.push(Reply::Status(400)); // the subagent's model refuses (not retried)
    env.mock.push(Reply::Text("The subagent failed; noted.".into())); // the parent
    let id = env.create(&worker, project.path(), "go").await;
    let parent = eventually("parent done", async || {
        let ev = env.events(&id).await;
        (turn_end(&ev) == Some(TurnEndReason::Completed)).then_some(ev)
    })
    .await;
    let out = parent
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolResult { tool, output, .. } if tool == "task" => Some(output.clone()),
            _ => None,
        })
        .unwrap();
    assert!(out.contains("status=\"failed\""), "{out}");
    assert!(out.contains(&format!("Changed: {}", file.display())), "{out}");
    assert!(out.contains("Errors: "), "{out}");
    let child = &env.children(&id).await[0];
    assert_eq!(child.end_reason, Some(TurnEndReason::Error));
    stop.cancel();
}

/// A background subagent reports the resumed turn through the original task.
#[tokio::test]
async fn a_restarted_background_subagent_is_reported_with_its_work() {
    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let first = crate::open_worker(state.path()).await;
    let worker_id = first.identity.meta.worker_id;
    let (tx, mut rx) = watch::channel(ConnState::Connecting);
    let stop_first = CancellationToken::new();
    let first_conn = tokio::spawn(conn::run(first.clone(), tx, stop_first.clone()));
    c6_testkit::within("the worker to attach", rx.wait_for(|s| matches!(s, ConnState::Attached { .. }))).await.unwrap();
    let project = tempfile::tempdir().unwrap();

    env.mock.push(Reply::ToolCalls(vec![("task".into(), r#"{"description":"dig","prompt":"Dig.","run_in_background":true}"#.into())]));
    // The parent and child can ask in either order. Route their continuations
    // by tool result, and match the child's expanded prompt, not the task arguments.
    env.mock.push_about(r#""tool_call_id":"call_0_task""#, Reply::Text("Started it.".into()));
    let _gate = env.mock.push_gated_about(r#""tool_call_id":"call_0_bash""#, Reply::Text("never finishes".into()));
    env.mock.push_about(r#"Dig.\n\n---\n"#, Reply::ToolCalls(vec![("bash".into(), r#"{"command":"echo partial"}"#.into())]));
    let id = env.create(&first, project.path(), "go").await;
    let child_id = eventually_or(
        "subagent working",
        async || {
            let c = env.children(&id).await.into_iter().next()?;
            let ev = env.events(&c.id).await;
            ev.iter().any(|e| matches!(&e.kind, EventKind::ToolResult { output, .. } if output.contains("partial"))).then_some(c.id)
        },
        || env.mock.log(),
    )
    .await;
    eventually_or(
        "the parent is idle",
        async || env.detail(&id).await.filter(|d| d.session.status == SessionStatus::Idle),
        || env.mock.log(),
    )
    .await;

    wait_for_gated_bash_result(&env).await;
    stop_first.cancel();
    c6_testkit::within("the worker connection to stop", first_conn).await.unwrap().unwrap();
    eventually("the head to see the worker offline", async || env.head.state.registry.get(worker_id).is_none().then_some(())).await;
    drop(first);
    env.mock.push(Reply::Text("Finished digging.".into()));
    env.mock.push(Reply::Text("Result received.".into()));
    let (_second, stop_second) = run_worker(state.path()).await;
    let notice = eventually("the parent is told", async || {
        env.events(&id).await.into_iter().find_map(|e| match e.kind {
            EventKind::User { command, text, .. } if command == "task-notification" && text.contains("Finished digging.") => Some(text),
            _ => None,
        })
    })
    .await;
    assert!(notice.contains(&child_id) && !notice.contains("lost"), "{notice}");
    assert!(!notice.contains("output is gone"), "{notice}");
    stop_second.cancel();
}

// The old actor must have consumed the gated reply before the replacement
// can request the same tool result, or the resumed turn can hit the gate.
async fn wait_for_gated_bash_result(env: &Env) {
    eventually("the original child to reach the gated model request", async || {
        env.mock.requests().iter().any(|r| request_text(r).contains(r#""tool_call_id":"call_0_bash""#)).then_some(())
    })
    .await;
}

fn user_messages(events: &[Event]) -> Vec<(String, String, String)> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::User { text, command, delegated_by, .. } => Some((text.clone(), command.clone(), delegated_by.clone())),
            _ => None,
        })
        .collect()
}

/// The text of every message in a model request.
fn request_text(req: &Value) -> String {
    req["messages"].to_string()
}

/// Starts a session whose subagent runs a command and is then stopped with
/// its parent; returns (parent, subagent).
async fn interrupted_subagent(env: &Env, worker: &Worker, project: &Path) -> (String, String) {
    env.mock.push(Reply::ToolCalls(vec![("task".into(), r#"{"description":"dig","prompt":"Look for the needle."}"#.into())]));
    env.mock.push(Reply::ToolCalls(vec![("bash".into(), r#"{"command":"echo found-half"}"#.into())]));
    let _gate = env.mock.push_gated(Reply::Text("never finishes".into()));
    let id = env.create(worker, project, "go").await;
    let child_id = eventually("subagent working", async || {
        let c = env.children(&id).await.into_iter().next()?;
        let ev = env.events(&c.id).await;
        ev.iter().any(|e| matches!(&e.kind, EventKind::ToolResult { output, .. } if output.contains("found-half"))).then_some(c.id)
    })
    .await;
    env.http.post(format!("{}/sessions/{id}/interrupt", env.api)).send().await.unwrap();
    for sid in [&id, &child_id] {
        eventually("stopped", async || (turn_end(&env.events(sid).await) == Some(TurnEndReason::Interrupted)).then_some(())).await;
    }
    eventually("idle", async || env.detail(&id).await.filter(|d| d.session.status == SessionStatus::Idle && d.queued.is_empty())).await;
    (id, child_id)
}

/// The parent continues a stopped subagent with SendMessage: same session,
/// its earlier work in the conversation, the report back as the result.
#[tokio::test]
async fn the_parent_continues_a_stopped_subagent() {
    continues_stopped_subagent(false).await;
}

#[tokio::test]
async fn local_send_message_restores_an_archived_tree() {
    continues_stopped_subagent(true).await;
}

async fn continues_stopped_subagent(archive: bool) {
    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let (worker, stop) = run_worker(state.path()).await;
    let project = tempfile::tempdir().unwrap();
    let (id, child_id) = interrupted_subagent(&env, &worker, project.path()).await;

    let scope = r#"continue it","role":"user"}"#;
    let continuation = Reply::ToolCalls(vec![("send_message".into(), json!({"to": child_id, "message": "Carry on."}).to_string())]);
    let gate = if archive {
        Some(env.mock.push_gated_about(scope, continuation))
    } else {
        env.mock.push(continuation);
        None
    };
    let child_gate = env.mock.push_gated_about(r#"Carry on.","role":"user"}"#, Reply::Text("The needle is in the haystack.".into()));
    env.mock.push_about(scope, Reply::Text("Queued it.".into()));
    env.mock.push_about("The needle is in the haystack.", Reply::Text("Found it.".into()));
    let before = env.mock.requests().len();
    env.http
        .post(format!("{}/sessions/{id}/messages", env.api))
        .json(&json!({"text": "continue it"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    if let Some(gate) = gate {
        // Let the parent begin its turn before archiving; ordinary new user
        // input into the archived root itself must still be refused.
        eventually("the gated parent request", || async {
            env.mock.requests()[before..].iter().any(|r| request_text(r).contains(scope)).then_some(())
        })
        .await;
        env.http
            .patch(format!("{}/sessions/{id}", env.api))
            .json(&json!({"archived": true}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        for sid in [&id, &child_id] {
            assert!(env.detail(sid).await.unwrap().session.archived);
        }
        gate.notify_one();
    }
    let parent = eventually("the parent to finish while the child is gated", async || {
        let ev = env.events(&id).await;
        let sent = ev.iter().find(|e| matches!(&e.kind, EventKind::ToolResult { tool, .. } if tool == "send_message"))?;
        ev.iter().any(|e| e.seq > sent.seq && matches!(e.kind, EventKind::TurnEnded { .. })).then_some(ev)
    })
    .await;
    let (call_id, out) = parent
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolResult { call_id, tool, output, .. } if tool == "send_message" => Some((call_id.clone(), output.clone())),
            _ => None,
        })
        .unwrap();
    let task = out
        .strip_prefix(&format!("Sent to {child_id}; its reply/report arrives as a notice (task "))
        .and_then(|rest| rest.strip_suffix(")."))
        .expect("SendMessage returned a task id before the child was released");
    let command = format!("task:{task}:finished");
    child_gate.notify_one();
    let parent = eventually("the parent's continuation report", async || {
        let events = env.events(&id).await;
        events
            .iter()
            .any(|e| {
                matches!(&e.kind,
            EventKind::User { command_id, text, .. } if command_id == &command && text.contains("The needle is in the haystack."))
            })
            .then_some(events)
    })
    .await;
    assert_eq!(parent.iter().filter(|e| matches!(&e.kind, EventKind::User { command_id, .. } if command_id == &command)).count(), 1);
    for expected in ["started", "finished"] {
        assert!(parent.iter().any(|e| matches!(&e.kind, EventKind::BackgroundTask { task_id, description, state, .. }
            if task_id == task && state == expected && description == "dig")));
    }
    assert_eq!(env.children(&id).await.len(), 1, "the same subagent");
    let child = env.events(&child_id).await;
    let msgs = user_messages(&child);
    assert_eq!(msgs.last().unwrap(), &("Carry on.".to_owned(), String::new(), call_id));
    for sid in [&id, &child_id] {
        assert!(!env.detail(sid).await.unwrap().session.archived);
    }
    assert_eq!(
        parent.iter().chain(&child).any(|event| matches!(&event.kind,
            EventKind::Notice { title, message, .. } if title == "unarchived to continue" || message == "unarchived to continue")),
        archive,
    );
    // The subagent saw what it had done before.
    let reqs = env.mock.requests();
    let child_req = reqs[before..].iter().find(|r| request_text(r).contains(r#"Carry on.","role":"user"}"#)).unwrap();
    assert!(request_text(child_req).contains("found-half"));
    stop.cancel();
}

#[tokio::test]
async fn seventy_continuations_do_not_wait_for_a_perpetual_shell() {
    use c6_proto::session_event::Kind;
    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let (worker, stop) = run_worker(state.path()).await;
    env.http
        .put(format!("{}/settings/subagent-limits", env.api))
        // Exercise all 70 admissions without paying the production notice
        // collection window on every round. Keep real, nonzero batching.
        // Keep the shell counted and its completion notice enabled. Its
        // deliberate silence must not trigger an unscripted model turn.
        .json(&json!({
            "max_depth": 2, "max_running": 1, "notice_quiet_seconds": 1, "notice_max_wait_seconds": 1,
            "background_progress": {"stall_seconds": 0, "checkin_minutes": [], "checkin_repeat_minutes": 0}
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    env.mock.push(Reply::ToolCalls(vec![(
        "task".into(),
        json!({"description":"integrator","prompt":"Start a build.","run_in_background":true}).to_string(),
    )]));
    env.mock.push_about("lead-control", Reply::Text("Ready for updates.".into()));
    env.mock.push_about(
        "Start a build.",
        Reply::ToolCalls(vec![(
            "bash".into(),
            json!({"command":"mkfifo build-gate && cat build-gate", "run_in_background":true}).to_string(),
        )]),
    );
    env.mock.push_about("Start a build.", Reply::Text("Build running.".into()));
    let id = env.create(&worker, project.path(), "lead-control").await;
    let (child, task) = eventually("integrator and parent both between turns", async || {
        let events = worker.journal.events_after(&id, 0, u32::MAX).await.unwrap();
        events.iter().find(|e| matches!(e.kind, Some(Kind::TurnEnded(_))))?;
        let sp = events.iter().find_map(|e| match &e.kind {
            Some(Kind::SubagentSpawned(s)) => Some(s),
            _ => None,
        })?;
        let state = worker.sessions.task_state(&sp.child_session_id, &sp.background_task_id);
        (state["status"] == "waiting" && state["slot"] == false && state["background"][0]["kind"] == "shell")
            .then(|| (sp.child_session_id.clone(), sp.background_task_id.clone()))
    })
    .await;
    for i in 0..70 {
        let after = worker.journal.events_after(&id, 0, u32::MAX).await.unwrap().last().unwrap().seq;
        // Shown if the run is cut off: where it stopped, and the child's state.
        println!("round {i} after seq {after}: child {}", worker.sessions.task_state(&child, &task));
        let message = format!("build-question-{i:02}");
        let answer = format!("build-answer-{i:02}");
        env.mock
            .push_about("lead-control", Reply::ToolCalls(vec![("send_message".into(), json!({"to":task,"message":message}).to_string())]));
        env.mock.push_about("lead-control", Reply::Text("Sent.".into()));
        env.mock.push_about("lead-control", Reply::Text("Noted.".into()));
        let gate = env.mock.push_gated_about(&message, Reply::Text(answer.clone()));
        env.http
            .post(format!("{}/sessions/{id}/messages", env.api))
            .json(&json!({"text":format!("lead-control {i}")}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let waiter = eventually(&format!("continuation {i} issued and parent idle"), async || {
            let events = worker.journal.events_after(&id, after, u32::MAX).await.unwrap();
            assert!(!events.iter().any(|e| matches!(e.kind, Some(Kind::Error(_)))), "{}", env.mock.log());
            events.iter().find(|e| matches!(&e.kind, Some(Kind::TurnEnded(t)) if t.reason == c6_proto::TurnEndReason::Completed as i32))?;
            let bg = events.iter().find_map(|e| match &e.kind {
                Some(Kind::SubagentSpawned(s)) => Some(&s.background_task_id),
                _ => None,
            })?;
            (worker.sessions.task_state(&child, bg)["status"] == "running").then(|| bg.clone())
        })
        .await;
        assert_eq!(worker.sessions.subagent_slots_in_use(&id), 1);
        println!("round {i}: continuation {waiter} running");
        gate.notify_one();
        eventually(&format!("continuation {i} finished with its own text while the shell still runs"), async || {
            let events = worker.journal.events_after(&id, after, u32::MAX).await.unwrap();
            assert!(!events.iter().any(|e| matches!(e.kind, Some(Kind::Error(_)))), "{}", env.mock.log());
            let notice = events.iter().find(
                |e| matches!(&e.kind, Some(Kind::User(u)) if u.command_id == format!("task:{waiter}:finished") && u.text.contains(&answer)),
            )?;
            events
                .iter()
                .any(|e| {
                    e.seq > notice.seq
                        && matches!(&e.kind, Some(Kind::TurnEnded(t)) if t.reason == c6_proto::TurnEndReason::Completed as i32)
                })
                .then_some(())
        })
        .await;
        // The parent may consume the durable report before the detached
        // runner drops its admission permit. Observe both hand-offs rather
        // than racing that final scheduling step under load.
        eventually(&format!("continuation {i} releases its slot while the shell still runs"), async || {
            (worker.sessions.subagent_slots_in_use(&id) == 0 && worker.sessions.task_state(&child, &waiter)["status"] == "waiting")
                .then_some(())
        })
        .await;
        assert_eq!(worker.sessions.subagent_slots_in_use(&id), 0);
        assert_eq!(worker.sessions.task_state(&child, &waiter)["status"], "waiting");
    }
    env.mock.push_about(
        "lead-control",
        Reply::ToolCalls(vec![("task".into(), json!({"description":"fresh","prompt":"Independent work."}).to_string())]),
    );
    env.mock.push_about("Independent work.", Reply::Text("Fresh task ran.".into()));
    env.mock.push_about("lead-control", Reply::Text("Done.".into()));
    env.http
        .post(format!("{}/sessions/{id}/messages", env.api))
        .json(&json!({"text":"lead-control fresh"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    eventually("fresh Task admitted", async || {
        worker.journal.events_after(&id, 0, u32::MAX).await.unwrap().into_iter().find(
            |e| matches!(&e.kind, Some(Kind::ToolResult(t)) if t.tool == "task" && !t.is_error && t.output.contains("Fresh task ran.")),
        )
    })
    .await;
    env.mock.push_about("Start a build.", Reply::Text("The build ended.".into()));
    env.mock.push_about("lead-control", Reply::Text("Received.".into()));
    let path = project.path().join("build-gate");
    c6_testkit::within("release the counted shell", tokio::task::spawn_blocking(move || std::fs::write(path, "done")))
        .await
        .unwrap()
        .unwrap();
    eventually("the shell exits", async || (worker.sessions.task_state(&child, &task)["background"] == json!([])).then_some(())).await;
    stop.cancel();
}

#[tokio::test]
async fn a_background_continuation_reports_before_its_own_background_notice_turn() {
    background_continuation_report(Some("The widget measurements are complete."), false).await;
}

#[tokio::test]
async fn a_background_continuation_can_finish_without_a_report() {
    background_continuation_report(None, false).await;
}

#[tokio::test]
async fn stopping_an_idle_continuation_detaches_without_stopping_its_background_work() {
    background_continuation_report(Some("Still running after detach."), true).await;
}

async fn background_continuation_report(report: Option<&str>, detach: bool) {
    use c6_proto::{TurnEndReason, session_event::Kind};

    const CONTINUE: &str = "Collect the remaining widget measurements.";
    const OPENING: &str = "The measurements are underway.";
    const LEAF_PROMPT: &str = "Measure the widget panel.";
    const LEAF_REPORT: &str = "The panel measures six units.";
    const STATUS_PROMPT: &str = "Give a brief update while the panel is being measured.";
    const STATUS_REPORT: &str = "The panel measurement is still pending.";
    const BARRIER: &str = "Confirm the parent resumed after restart.";
    const BARRIER_ACK: &str = "The parent resumed.";

    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let worker = crate::open_worker(state.path()).await;
    let worker_id = worker.identity.meta.worker_id;
    let (tx, mut rx) = watch::channel(ConnState::Connecting);
    let stop_first = CancellationToken::new();
    let first_conn = tokio::spawn(conn::run(worker.clone(), tx, stop_first.clone()));
    c6_testkit::within("the worker to attach", rx.wait_for(|s| matches!(s, ConnState::Attached { .. }))).await.unwrap();
    let project = tempfile::tempdir().unwrap();

    env.mock.push(Reply::ToolCalls(vec![("task".into(), r#"{"description":"measure widgets","prompt":"Make a plan."}"#.into())]));
    env.mock.push(Reply::Text("The measurements are planned.".into()));
    env.mock.push(Reply::Text("The plan is ready.".into()));
    let id = env.create(&worker, project.path(), "Plan the widget measurements.").await;
    let parent_seq = eventually_or(
        "the initial foreground delegation to finish in the parent journal",
        async || {
            let events = worker.journal.events_after(&id, 0, u32::MAX).await.unwrap();
            events
                .into_iter()
                .find_map(|e| matches!(e.kind, Some(Kind::TurnEnded(t)) if t.reason == TurnEndReason::Completed as i32).then_some(e.seq))
        },
        || env.mock.log(),
    )
    .await;
    let child_id = eventually("the child link to reach the head", async || env.children(&id).await.into_iter().next().map(|s| s.id)).await;
    let child_seq = worker.journal.events_after(&child_id, 0, u32::MAX).await.unwrap().last().unwrap().seq;

    env.mock.push(Reply::ToolCalls(vec![(
        "send_message".into(),
        json!({"to": child_id, "message": CONTINUE, "run_in_background": false}).to_string(),
    )]));
    // The root and the continued child can make their requests in either order.
    env.mock.push_about(r#""tool_call_id":"call_0_send_message""#, Reply::Text("The measurement task was queued.".into()));
    env.mock.push_about(
        CONTINUE,
        Reply::ToolCalls(vec![(
            "task".into(),
            json!({"description": "measure the panel", "prompt": LEAF_PROMPT, "run_in_background": true}).to_string(),
        )]),
    );
    let leaf_gate = env.mock.push_gated_about(&format!(r"{LEAF_PROMPT}\n\n---\n"), Reply::Text(LEAF_REPORT.into()));
    env.mock.push_about_all(&[CONTINUE, r#""tool_call_id":"call_0_task""#], Reply::Text(OPENING.into()));
    let final_gate = env.mock.push_gated_about(&format!(r"Report:\n{LEAF_REPORT}"), Reply::Text(report.unwrap_or_default().into()));
    let parent_task = "measure widgets";
    env.mock.push_about(&format!("Task: {parent_task}"), Reply::Text("I received the measurement outcome.".into()));
    if !detach {
        env.mock.push_about("Plan the widget measurements.", Reply::Text("I received the later background outcome.".into()));
    }

    env.http
        .post(format!("{}/sessions/{id}/messages", env.api))
        .json(&json!({"text": "Continue the measurements in the background."}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let (inner_task, opening_end) = eventually_or(
        "the child to end its opening turn with its own task still running",
        async || {
            let events = worker.journal.events_after(&child_id, child_seq, u32::MAX).await.unwrap();
            let end =
                events.iter().find(|e| matches!(&e.kind, Some(Kind::TurnEnded(t)) if t.reason == TurnEndReason::Completed as i32))?.seq;
            let task = events.into_iter().find_map(|e| match e.kind {
                Some(Kind::BackgroundTask(t)) if t.kind == "agent" && t.state == "started" && t.notify => Some(t.task_id),
                _ => None,
            })?;
            Some((task, end))
        },
        || env.mock.log(),
    )
    .await;
    eventually_or(
        "the parent to return from SendMessage while the child's counted task is still gated",
        async || {
            let events = worker.journal.events_after(&id, parent_seq, u32::MAX).await.unwrap();
            let sent = events.iter().find(|e| {
                matches!(&e.kind, Some(Kind::ToolResult(t))
                if t.tool == "send_message" && !t.is_error && t.output.starts_with("Sent to "))
            })?;
            events.iter().any(|e| e.seq > sent.seq && matches!(e.kind, Some(Kind::TurnEnded(_)))).then_some(())
        },
        || env.mock.log(),
    )
    .await;
    let progress_prefix = format!("subagent:progress:{child_id}:");
    let opening_progress = format!("{progress_prefix}{opening_end}");
    eventually_or(
        "the opening progress to be durable before starting the next turn",
        async || {
            let events = worker.journal.events_after(&id, parent_seq, u32::MAX).await.unwrap();
            events.iter().any(|e| matches!(&e.kind, Some(Kind::NoticeQueued(n)) if n.command_id == opening_progress)).then_some(())
        },
        || env.mock.log(),
    )
    .await;

    let parent_events = worker.journal.events_after(&id, parent_seq, u32::MAX).await.unwrap();
    let waiter = parent_events
        .iter()
        .find_map(|e| match &e.kind {
            Some(Kind::SubagentSpawned(s)) if s.child_session_id == child_id => Some(s.background_task_id.clone()),
            _ => None,
        })
        .unwrap();
    let snapshot = worker.sessions.task_state(&child_id, &waiter);
    assert_eq!(snapshot["slot"], false, "the outstanding report must not reserve a slot");
    assert_eq!(snapshot["status"], "waiting");
    assert_eq!(snapshot["background"][0]["id"], inner_task);
    eventually_or(
        "the consuming turn's own report before the build completes",
        async || {
            let events = worker.journal.events_after(&id, parent_seq, u32::MAX).await.unwrap();
            let done = events.iter().find(
                |e| matches!(&e.kind, Some(Kind::User(u)) if u.command_id == format!("task:{waiter}:finished") && u.text.contains(OPENING)),
            )?;
            events.iter().any(|e| e.seq > done.seq && matches!(&e.kind, Some(Kind::TurnEnded(_)))).then_some(())
        },
        || env.mock.log(),
    )
    .await;
    if detach {
        env.mock.push_about("Inspect and detach", Reply::ToolCalls(vec![("bash_output".into(), "{}".into())]));
        env.mock.push_about("Inspect and detach", Reply::ToolCalls(vec![("kill_shell".into(), json!({"id":waiter}).to_string())]));
        env.mock.push_about("Inspect and detach", Reply::Text("Detached.".into()));
        env.http
            .post(format!("{}/sessions/{id}/messages", env.api))
            .json(&json!({"text":"Inspect and detach"}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let listing = eventually_or(
            "the list and stop of the idle continuation",
            async || {
                let events = worker.journal.events_after(&id, parent_seq, u32::MAX).await.unwrap();
                events.iter().find(|e| matches!(&e.kind, Some(Kind::ToolResult(t)) if t.tool == "kill_shell" && !t.is_error))?;
                events.iter().find_map(|e| match &e.kind {
                    Some(Kind::ToolResult(t)) if t.tool == "bash_output" && !t.is_error => Some(t.output.clone()),
                    _ => None,
                })
            },
            || env.mock.log(),
        )
        .await;
        let rows: serde_json::Value = serde_json::from_str(&listing).unwrap();
        assert_eq!(rows[0]["child"], child_id);
        assert_eq!(rows[0]["id"], waiter);
        assert_eq!(rows[0]["slot"], false);
        assert_eq!(rows[0]["background"][0]["id"], inner_task);
        assert_eq!(worker.sessions.task_state(&child_id, &waiter)["background"][0]["id"], inner_task);
        leaf_gate.notify_one();
        eventually_or(
            "the surviving leaf starts its owner's follow-up",
            async || {
                worker
                    .journal
                    .events_after(&child_id, opening_end, u32::MAX)
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|e| matches!(e.kind, Some(Kind::User(ref u)) if u.command_id == format!("task:{inner_task}:finished")))
            },
            || env.mock.log(),
        )
        .await;
        final_gate.notify_one();
        stop_first.cancel();
        c6_testkit::within("the worker connection to stop", first_conn).await.unwrap().unwrap();
        env.head.shutdown().await.unwrap();
        return;
    }

    // A second foreground turn while the same leaf is gated produces another
    // update, not a completion. Progress identities belong to each turn.
    env.mock.push_about(STATUS_PROMPT, Reply::Text(STATUS_REPORT.into()));
    env.http
        .post(format!("{}/sessions/{child_id}/messages", env.api))
        .json(&json!({"text": STATUS_PROMPT}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let status_end = eventually_or(
        "the child to finish its second turn while the leaf is still gated",
        async || {
            let events = worker.journal.events_after(&child_id, opening_end, u32::MAX).await.unwrap();
            events
                .into_iter()
                .find_map(|e| matches!(e.kind, Some(Kind::TurnEnded(t)) if t.reason == TurnEndReason::Completed as i32).then_some(e.seq))
        },
        || env.mock.log(),
    )
    .await;
    let progress_ids = [opening_progress, format!("{progress_prefix}{status_end}")];
    assert_ne!(progress_ids[0], progress_ids[1]);
    let progress = eventually_or(
        "two distinct child progress notices to be durable in the parent journal",
        async || {
            let events = worker.journal.events_after(&id, parent_seq, u32::MAX).await.unwrap();
            progress_ids
                .iter()
                .map(|id| {
                    events.iter().find_map(|e| match &e.kind {
                        Some(Kind::NoticeQueued(n)) if &n.command_id == id => Some(n.clone()),
                        _ => None,
                    })
                })
                .collect::<Option<Vec<_>>>()
        },
        || env.mock.log(),
    )
    .await;
    for (notice, expected) in progress.iter().zip([OPENING, STATUS_REPORT]) {
        assert!(!notice.wake, "progress must not wake the parent: {notice:?}");
        let task_notice = notice.task_notice.as_ref().unwrap();
        assert_eq!(task_notice.session_id, child_id);
        assert_eq!(task_notice.status, "progress");
        assert_eq!(task_notice.markdown, expected);
    }
    leaf_gate.notify_one();

    let inner_notice = format!("task:{inner_task}:finished");
    let followup = eventually_or(
        "the child to take its own durable waking notice and start the gated turn",
        async || {
            let events = worker.journal.events_after(&child_id, child_seq, u32::MAX).await.unwrap();
            let queued =
                events.iter().find(|e| matches!(&e.kind, Some(Kind::NoticeQueued(n)) if n.command_id == inner_notice && n.wake))?;
            let user =
                events.iter().find(|e| e.seq > queued.seq && matches!(&e.kind, Some(Kind::User(u)) if u.command_id == inner_notice))?;
            events.iter().find(|e| e.seq > user.seq && matches!(e.kind, Some(Kind::TurnStarted(_)))).map(|e| e.seq)
        },
        || env.mock.log(),
    )
    .await;
    let parent = worker.journal.events_after(&id, parent_seq, u32::MAX).await.unwrap();
    assert!(
        parent.iter().any(|e| matches!(&e.kind, Some(Kind::BackgroundTask(t)) if t.description == parent_task && t.state == "finished")),
        "the original waiter must not stay open through the child's follow-up turn"
    );
    final_gate.notify_one();

    let parent = eventually_or(
        "the parent to consume the continuation's background notice and end its turn",
        async || {
            let events = worker.journal.events_after(&id, parent_seq, u32::MAX).await.unwrap();
            let terminal = events.iter().find_map(|e| match &e.kind {
                Some(Kind::BackgroundTask(t)) if t.description == parent_task && t.state != "started" => Some(t),
                _ => None,
            })?;
            let command_id = events.iter().find_map(|e| match &e.kind {
                Some(Kind::NoticeQueued(n)) if n.command_id.starts_with(&format!("subagent:local:{child_id}:")) => {
                    Some(n.command_id.clone())
                }
                _ => None,
            })?;
            let delivered = events.iter().find(|e| matches!(&e.kind, Some(Kind::User(u)) if u.command_id == command_id))?;
            let ended = events.iter().any(|e| e.seq > delivered.seq && matches!(e.kind, Some(Kind::TurnEnded(_))));
            ended.then_some((terminal.task_id.clone(), command_id, events))
        },
        || env.mock.log(),
    )
    .await;
    let (task_id, command_id, parent) = parent;
    let notices: Vec<_> = parent
        .iter()
        .filter_map(|e| match &e.kind {
            Some(Kind::User(u)) if u.command_id == command_id => Some(u.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(notices.len(), 1, "{notices:?}");
    let status = if let Some(report) = report {
        assert!(notices[0].contains(&format!("Report:\n{report}")), "{}", notices[0]);
        assert!(!notices[0].contains(OPENING) && !notices[0].contains("completed with no output"), "{}", notices[0]);
        "completed"
    } else {
        // A successful but empty follow-up really is reportless; the opening
        // text must not turn it into a successful report.
        assert!(notices[0].contains("completed with no output"), "{}", notices[0]);
        "completed with no output"
    };

    let receipt_seq = eventually_or(
        "the final child turn's report receipt to acknowledge durable parent delivery",
        async || {
            let events = worker.journal.events_after(&child_id, followup, u32::MAX).await.unwrap();
            let end = events.iter().find(|e| matches!(&e.kind, Some(Kind::TurnEnded(t)) if t.reason == TurnEndReason::Completed as i32))?;
            let receipt = format!("subagent:local:{child_id}:{}", end.seq);
            events.iter().find_map(|e| {
                matches!(&e.kind, Some(Kind::SubagentReported(r)) if r.command_id == receipt && r.status == status).then_some(e.seq)
            })
        },
        || env.mock.log(),
    )
    .await;
    let parent = worker.journal.events_after(&id, parent_seq, u32::MAX).await.unwrap();
    let terminals =
        parent.iter().filter(|e| matches!(&e.kind, Some(Kind::BackgroundTask(t)) if t.task_id == task_id && t.state != "started"));
    assert_eq!(terminals.count(), 1);
    for progress_id in &progress_ids {
        let delivered = parent.iter().filter(|e| matches!(&e.kind, Some(Kind::User(u)) if &u.command_id == progress_id));
        assert_eq!(delivered.count(), 1, "each report consumes its own progress update");
    }
    let detached_prefix = format!("subagent:local:{child_id}:");
    assert!(
        parent.iter().any(|e| matches!(&e.kind, Some(Kind::NoticeQueued(n)) if n.command_id.starts_with(&detached_prefix))),
        "the final report is a separate completion"
    );
    let parent_before_restart = parent.last().unwrap().seq;

    stop_first.cancel();
    c6_testkit::within("the worker connection to stop", first_conn).await.unwrap().unwrap();
    eventually("the head to see the worker offline", async || env.head.state.registry.get(worker_id).is_none().then_some(())).await;
    drop(worker);
    let (second, stop_second) = run_worker(state.path()).await;

    // Reopening runs the recovery scan. A completed, explicit parent turn
    // provides a delivery barrier for any notices recovery might have queued.
    env.mock.push_about(BARRIER, Reply::Text(BARRIER_ACK.into()));
    env.http
        .post(format!("{}/sessions/{id}/messages", env.api))
        .json(&json!({"text": BARRIER}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let recovered = eventually_or(
        "the restarted parent to record its barrier acknowledgement and finish",
        async || {
            let events = second.journal.events_after(&id, parent_before_restart, u32::MAX).await.unwrap();
            let barrier = events.iter().find(|e| matches!(&e.kind, Some(Kind::User(u)) if u.text == BARRIER))?;
            let ack = events.iter().find(|e| {
                e.seq > barrier.seq
                    && matches!(&e.kind, Some(Kind::Assistant(a)) if a.blocks.iter().any(|b| {
                        matches!(&b.block, Some(c6_proto::content_block::Block::Text(text)) if text == BARRIER_ACK)
                    }))
            })?;
            events
                .iter()
                .any(|e| e.seq > ack.seq && matches!(&e.kind, Some(Kind::TurnEnded(t)) if t.reason == TurnEndReason::Completed as i32))
                .then_some(events)
        },
        || env.mock.log(),
    )
    .await;
    let task_prefix = format!("task:{task_id}:");
    let is_replay = |id: &str| id.starts_with(&task_prefix) || id.starts_with(&detached_prefix) || id.starts_with(&progress_prefix);
    assert!(
        !recovered.iter().any(|e| match &e.kind {
            Some(Kind::BackgroundTask(t)) => t.task_id == task_id,
            Some(Kind::NoticeQueued(n)) => is_replay(&n.command_id),
            Some(Kind::User(u)) => is_replay(&u.command_id),
            _ => false,
        }),
        "recovery must not replay the child's task, completion or progress notices: {recovered:?}"
    );
    let child_after = second.journal.events_after(&child_id, receipt_seq, u32::MAX).await.unwrap();
    assert!(
        !child_after.iter().any(|e| matches!(&e.kind, Some(Kind::SubagentReported(r)) if r.command_id.starts_with(&detached_prefix))),
        "the reopened child journal must not record another completion: {child_after:?}"
    );
    stop_second.cancel();
}

/// You message a subagent directly: its report reaches the idle parent
/// with the parent's next input, or at once with wake.
#[tokio::test]
async fn your_message_to_a_subagent_reports_back() {
    message_to_a_subagent_reports_back(false).await;
}

#[tokio::test]
async fn api_message_to_a_subagent_reports_back_with_its_token_name() {
    message_to_a_subagent_reports_back(true).await;
}

async fn message_to_a_subagent_reports_back(via_api: bool) {
    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let (worker, stop) = run_worker(state.path()).await;
    let project = tempfile::tempdir().unwrap();
    let (id, child_id) = interrupted_subagent(&env, &worker, project.path()).await;
    let parent_seq = env.detail(&id).await.unwrap().session.last_seq;
    let http = if via_api {
        let token = env.head.state.store.create_api_token("ops-controller", None).await.unwrap();
        reqwest::Client::builder()
            .default_headers(
                [(reqwest::header::AUTHORIZATION, format!("Bearer {}", token.token.unwrap()).parse().unwrap())].into_iter().collect(),
            )
            .build()
            .unwrap()
    } else {
        // A signed-in browser keeps the user attribution (including with
        // sign-in disabled on this test head).
        let token = env.head.state.store.create_login_link().await.unwrap();
        let signed_in = env.http.post(format!("{}/auth/link", env.api)).json(&json!({"token": token})).send().await.unwrap();
        let cookie = signed_in.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap();
        reqwest::Client::builder()
            .default_headers(
                [
                    (reqwest::header::COOKIE, cookie.parse().unwrap()),
                    (reqwest::header::HeaderName::from_static("x-c6-realm"), "home".parse().unwrap()),
                ]
                .into_iter()
                .collect(),
            )
            .build()
            .unwrap()
    };

    // Without wake: the parent stays idle.
    env.mock.push(Reply::Text("Half the haystack is searched.".into()));
    let r =
        http.post(format!("{}/sessions/{child_id}/messages", env.api)).json(&json!({"text": "How far did you get?"})).send().await.unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    eventually("subagent answered", async || (turn_end(&env.events(&child_id).await) == Some(TurnEndReason::Completed)).then_some(()))
        .await;
    // The parent records the report for later (docs/background.md §5), but runs no turn.
    // TurnEnded precedes the report hook: wait for the durable notice,
    // not a pause that a loaded machine could outlast.
    let since = eventually("the report to be queued in the parent", async || {
        let since: Vec<Event> = env.events(&id).await.into_iter().filter(|e| e.seq > parent_seq).collect();
        since
            .iter()
            .any(|e| {
                matches!(&e.kind, EventKind::NoticeQueued { text, .. }
            if text.contains("Half the haystack is searched."))
            })
            .then_some(since)
    })
    .await;
    assert!(!since.iter().any(|e| matches!(e.kind, EventKind::TurnStarted { .. })), "nothing ran in the parent: {since:?}");

    // Its next input brings the report.
    env.mock.push(Reply::Text("Noted.".into()));
    let before = env.mock.requests().len();
    env.http.post(format!("{}/sessions/{id}/messages", env.api)).json(&json!({"text": "status?"})).send().await.unwrap();
    eventually("parent answered", async || {
        let ev = env.events(&id).await;
        (turn_end_after(&ev, parent_seq) == Some(TurnEndReason::Completed)).then_some(())
    })
    .await;
    let req = request_text(&env.mock.requests()[before]);
    assert!(req.contains("How far did you get?") && req.contains("Half the haystack is searched."), "{req}");
    let label = if via_api {
        format!("Sent to subagent {child_id} via the API (token \"ops-controller\"):")
    } else {
        format!("The user messaged subagent {child_id} directly:")
    };
    assert!(req.contains(&label.replace('"', "\\\"")), "{req}");
    let producer_events = env.head.state.store.events_after(&id, parent_seq, i64::MAX).await.unwrap();
    let report = producer_events
        .iter()
        .find_map(|e| match &e.kind {
            Some(c6_proto::session_event::Kind::User(u)) if u.command == "task-notification" => Some(u),
            _ => None,
        })
        .unwrap();
    let metadata = report.task_notice.as_ref().expect("local child report metadata");
    assert_eq!(
        (metadata.kind.as_str(), metadata.title.as_str(), metadata.session_id.as_str(), metadata.status.as_str()),
        ("subagent", "dig", child_id.as_str(), "completed")
    );
    assert_eq!(metadata.markdown, "Half the haystack is searched.");
    assert!(report.text.contains(&label), "raw attribution is retained");
    let logged = worker.journal.events_after(&child_id, 0, u32::MAX).await.unwrap();
    let input = logged
        .iter()
        .find_map(|e| match &e.kind {
            Some(c6_proto::session_event::Kind::User(u)) if u.text == "How far did you get?" => Some(u),
            _ => None,
        })
        .unwrap();
    assert_eq!(input.human_origin, !via_api, "only the signed-in browser is human");
    assert_eq!(input.api_origin.as_ref().map(|o| o.token_name.as_str()), via_api.then_some("ops-controller"));

    // With wake: the parent starts a turn by itself.
    env.mock.push(Reply::Text("All of it now.".into())); // the subagent
    env.mock.push(Reply::Text("Great.".into())); // the parent, woken
    let seq = env.detail(&id).await.unwrap().session.last_seq;
    http.post(format!("{}/sessions/{child_id}/messages", env.api))
        .json(&json!({"text": "Search the rest.", "wake": true}))
        .send()
        .await
        .unwrap();
    let ev = eventually("parent woken", async || {
        let ev = env.events(&id).await;
        (turn_end_after(&ev, seq) == Some(TurnEndReason::Completed)).then_some(ev)
    })
    .await;
    let notice = user_messages(&ev).into_iter().rev().find(|(_, c, _)| c == "task-notification").unwrap();
    assert!(notice.0.contains("All of it now."), "{notice:?}");
    assert!(notice.0.contains(&label), "{notice:?}");
    let msgs = user_messages(&env.events(&child_id).await);
    assert_eq!(msgs.last().unwrap().0, "Search the rest.");
    stop.cancel();
}

/// Resume sends the resume prompt to a stopped subagent; a finished one is
/// not resumed.
#[tokio::test]
async fn resume_continues_a_stopped_subagent() {
    resume_stopped_subagent(false).await;
}

#[tokio::test]
async fn api_resume_of_a_stopped_subagent_names_its_token() {
    resume_stopped_subagent(true).await;
}

async fn resume_stopped_subagent(via_api: bool) {
    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let (worker, stop) = run_worker(state.path()).await;
    let project = tempfile::tempdir().unwrap();
    let (id, child_id) = interrupted_subagent(&env, &worker, project.path()).await;

    let r = env.http.post(format!("{}/sessions/{id}/resume", env.api)).json(&json!({})).send().await.unwrap();
    assert_eq!(r.status(), 400, "only subagents are resumed");
    env.mock.push(Reply::Text("Found it after all.".into()));
    let mut request = env.http.post(format!("{}/sessions/{child_id}/resume", env.api)).json(&json!({}));
    if via_api {
        let token = env.head.state.store.create_api_token("ops-controller", None).await.unwrap();
        request = request.bearer_auth(token.token.unwrap());
    }
    let r = request.send().await.unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    eventually("resumed", async || (turn_end(&env.events(&child_id).await) == Some(TurnEndReason::Completed)).then_some(())).await;
    let (text, command, _) = user_messages(&env.events(&child_id).await).pop().unwrap();
    assert_eq!(command, "resume");
    assert!(text.contains("stopped partway"), "{text}");
    eventually("the parent to receive the attributed resume report", async || {
        env.events(&id).await.iter().find_map(|e| match &e.kind {
            EventKind::NoticeQueued { text, .. } if text.contains("Found it after all.") => {
                let label = if via_api {
                    format!("Sent to subagent {child_id} via the API (token \"ops-controller\"):")
                } else {
                    format!("Subagent {child_id} resumed:")
                };
                assert!(text.starts_with(&label), "{text}");
                assert!(!text.contains("The user messaged"), "a resume prompt isn't a user message: {text}");
                Some(())
            }
            _ => None,
        })
    })
    .await;
    let r = env.http.post(format!("{}/sessions/{child_id}/resume", env.api)).json(&json!({})).send().await.unwrap();
    assert_eq!(r.status(), 400, "its last turn finished");

    // A side chat on the subagent sees its conversation.
    let anchor = env.events(&child_id).await.last().unwrap().seq;
    env.mock.push(Reply::Text("It searched with echo.".into()));
    let before = env.mock.requests().len();
    let side: Value = env
        .http
        .post(format!("{}/sessions/{child_id}/side-chats", env.api))
        .json(&json!({"anchor_seq": anchor, "prompt": "How did it search?", "connection_id": env.conn_id, "model": "m"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let side_id = side["id"].as_str().unwrap().to_owned();
    eventually("side chat answered", async || (turn_end(&env.events(&side_id).await) == Some(TurnEndReason::Completed)).then_some(()))
        .await;
    let req = request_text(&env.mock.requests()[before]);
    assert!(req.contains("found-half") && req.contains("How did it search?"), "{req}");
    stop.cancel();
}

/// The parent steers a subagent running in the background: the message
/// joins the subagent's turn, and its report comes as the task's notice.
#[tokio::test]
async fn the_parent_steers_a_running_subagent() {
    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let (worker, stop) = run_worker(state.path()).await;
    let project = tempfile::tempdir().unwrap();

    env.mock.push(Reply::ToolCalls(vec![("task".into(), r#"{"description":"dig","prompt":"Dig.","run_in_background":true}"#.into())]));
    // Parent and child requests can arrive in either order. Hold steering until
    // the child is streaming, then hold its tool call until steering is queued.
    let steering = env.mock.push_gated_about(
        r#""tool_call_id":"call_0_task""#,
        Reply::ToolCalls(vec![("send_message".into(), r#"{"to":"bg1","message":"Also check the shed."}"#.into())]),
    );
    env.mock.push_about(r#""tool_call_id":"call_0_send_message""#, Reply::Text("Waiting for it.".into()));
    let child_reply =
        env.mock.push_gated_about(r#"Dig.\n\n---\n"#, Reply::ToolCalls(vec![("bash".into(), r#"{"command":"echo digging"}"#.into())]));
    env.mock.push_about(r#""tool_call_id":"call_0_bash""#, Reply::Text("Dug, and the shed is empty.".into()));
    env.mock.push_about("shed is empty", Reply::Text("Good.".into()));
    let id = env.create(&worker, project.path(), "go").await;
    eventually("child model request", async || {
        env.mock.requests().iter().any(|r| r["messages"].to_string().contains(r#"Dig.\n\n---\n"#)).then_some(())
    })
    .await;
    steering.notify_one();
    eventually("parent returned Sent and is waiting", async || {
        let ev = env.events(&id).await;
        (ev.iter().any(|e| {
            matches!(
                &e.kind,
                EventKind::ToolResult { tool, output, is_error, .. }
                    if tool == "send_message" && !*is_error && output.starts_with("Sent to ")
            )
        }) && turn_end(&ev) == Some(TurnEndReason::Completed))
        .then_some(())
    })
    .await;
    // Sent acknowledges the background continuation, not delivery to the
    // child. Its local-wait receipt names the exact input; keep the child
    // gated until its actor holds that input, or it can finish first.
    let child_id = eventually_or(
        "child holds the steering input",
        async || {
            let events = worker.journal.events_after(&id, 0, u32::MAX).await.unwrap();
            events.iter().find_map(|event| {
                let Some(c6_proto::session_event::Kind::SubagentReported(report)) = &event.kind else { return None };
                if report.call_id != "call_0_send_message" || report.status != "waiting" {
                    return None;
                }
                let command_id = report.command_id.strip_prefix("subagent:local-wait:")?;
                worker.sessions.inbox_holds(&report.child_session_id, command_id).then(|| report.child_session_id.clone())
            })
        },
        || env.mock.log(),
    )
    .await;
    // The input is journaled when the tool call completes and the agent
    // drains its inbox for the next model request, not while the reply is gated.
    child_reply.notify_one();
    let last_poll = RefCell::default();
    let diagnostics = || format!("parent/children transcripts: {:#?}\nmodel exchanges:\n{}", last_poll.borrow(), env.mock.log());
    let ev = eventually_or(
        "parent told",
        async || {
            let ev = env.events(&id).await;
            let mut children = Vec::new();
            for child in env.children(&id).await {
                children.push((child.id.clone(), env.events(&child.id).await));
            }
            let told = user_messages(&ev).iter().any(|(t, c, _)| c == "task-notification" && t.contains("shed is empty"));
            let failed = children.iter().any(|(_, events)| turn_end(events) == Some(TurnEndReason::Error));
            *last_poll.borrow_mut() = (ev.clone(), children);
            if told {
                Some(Ok(ev))
            } else if failed {
                Some(Err("child failed before reporting"))
            } else {
                None
            }
        },
        &diagnostics,
    )
    .await
    .unwrap_or_else(|why| panic!("{why}\n{}", diagnostics()));
    let sent = ev
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolResult { tool, output, .. } if tool == "send_message" => Some(output.clone()),
            _ => None,
        })
        .unwrap();
    assert!(sent.starts_with("Sent to "), "{sent}");
    let msgs = user_messages(&env.events(&child_id).await);
    assert_eq!(msgs.len(), 2, "{msgs:?}");
    assert_eq!(msgs[1].0, "Also check the shed.");
    // One turn: the message joined it.
    let turns = env.events(&child_id).await.iter().filter(|e| matches!(e.kind, EventKind::TurnStarted { .. })).count();
    assert_eq!(turns, 1);
    stop.cancel();
}

/// A worker that lost its journal gets a subagent back from the head when
/// you message it (without its parent there, with its own hooks), and the
/// subagent keeps its conversation and tools.
#[tokio::test]
async fn a_lost_subagent_is_restored_from_the_head() {
    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let (worker, stop) = run_worker(state.path()).await;
    let project = tempfile::tempdir().unwrap();
    let (_id, child_id) = interrupted_subagent(&env, &worker, project.path()).await;
    let tools = match &env.events(&child_id).await[0].kind {
        EventKind::Started { tools, .. } => tools.clone(),
        _ => panic!(),
    };
    assert!(tools.iter().any(|t| t == "task"), "it may start its own (depth 1 of 3): {tools:?}");
    assert!(!tools.iter().any(|t| t.eq_ignore_ascii_case("updates")), "a local child must not inherit the parent's update schedule");
    stop.cancel();
    drop(worker);
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Same identity, empty state: the journal is gone.
    let fresh = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(c6_worker::identity::identity_dir(fresh.path())).unwrap();
    for f in std::fs::read_dir(c6_worker::identity::identity_dir(state.path())).unwrap().flatten() {
        std::fs::copy(f.path(), c6_worker::identity::identity_dir(fresh.path()).join(f.file_name())).unwrap();
    }
    let (_reborn, stop2) = run_worker(fresh.path()).await;
    env.mock.push(Reply::Text("Picking up where I was.".into()));
    let before = env.mock.requests().len();
    env.http.post(format!("{}/sessions/{child_id}/messages", env.api)).json(&json!({"text": "Go on."})).send().await.unwrap();
    eventually("restored subagent answered", async || {
        let ev = env.events(&child_id).await;
        (turn_end(&ev) == Some(TurnEndReason::Completed)).then_some(())
    })
    .await;
    let req = &env.mock.requests()[before];
    assert!(request_text(req).contains("found-half"), "history restored");
    let offered: Vec<String> =
        req["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap().to_owned()).collect();
    let mut a = offered.clone();
    a.sort();
    let mut b = tools.clone();
    b.sort();
    assert_eq!(a, b, "the same tools");
    assert!(!offered.iter().any(|t| t.eq_ignore_ascii_case("updates")), "restoration must not widen head-owned tools");
    // Its messages would go in its top-level session's name.
    assert!(!offered.iter().any(|t| t == "message_session" || t == "list_sessions"), "{offered:?}");
    stop2.cancel();
}

/// Subagents start subagents: reports go up one level at a time, the tree
/// is listed and costed as one, and stopping the top stops every level.
#[tokio::test]
async fn subagents_nest() {
    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let (worker, stop) = run_worker(state.path()).await;
    let project = tempfile::tempdir().unwrap();

    env.mock.push(Reply::ToolCalls(vec![("task".into(), r#"{"description":"middle","prompt":"Delegate the digging."}"#.into())]));
    env.mock.push(Reply::ToolCalls(vec![("task".into(), r#"{"description":"leaf","prompt":"Dig."}"#.into())])); // middle
    env.mock.push(Reply::Text("leaf: dug".into())); // leaf
    env.mock.push(Reply::Text("middle: the leaf dug".into())); // middle
    env.mock.push(Reply::Text("top: done".into())); // parent
    let id = env.create(&worker, project.path(), "go").await;
    let ev = eventually("parent done", async || {
        let ev = env.events(&id).await;
        (turn_end(&ev) == Some(TurnEndReason::Completed)).then_some(ev)
    })
    .await;
    let out = ev
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolResult { tool, output, .. } if tool == "task" => Some(output.clone()),
            _ => None,
        })
        .unwrap();
    assert!(out.starts_with("middle: the leaf dug"), "{out}");
    let middle = env.children(&id).await;
    assert_eq!(middle.len(), 1);
    let leaf = env.children(&middle[0].id).await;
    assert_eq!(leaf.len(), 1);
    assert_eq!(leaf[0].parent_id.as_deref(), Some(middle[0].id.as_str()));
    let tree: Vec<Session> = env.http.get(format!("{}/sessions/{id}/children?tree=1", env.api)).send().await.unwrap().json().await.unwrap();
    assert_eq!(tree.iter().map(|s| s.id.clone()).collect::<Vec<_>>(), vec![middle[0].id.clone(), leaf[0].id.clone()]);
    match &env.events(&leaf[0].id).await[0].kind {
        EventKind::Started { tools, .. } => assert!(tools.iter().any(|t| t == "task"), "depth 2 of 3 may delegate: {tools:?}"),
        _ => panic!(),
    }
    // Five model calls in the tree, counted for the top session.
    let (_, calls) = c6_head::usage::cost_of(&env.head.state, std::slice::from_ref(&id)).await.unwrap();
    assert_eq!(calls, 5);
    // Search opens the leaf in the top session, through the threads; find
    // in the top session reaches it, after the call that started it.
    let found: c6_api::SearchResponse =
        env.http.get(format!("{}/search?q=leaf%3A%20dug", env.api)).send().await.unwrap().json().await.unwrap();
    let hit = found
        .results
        .iter()
        .find(|r| r.session.id == id && r.open_in.as_ref().is_some_and(|open| open.side_chats.last() == Some(&leaf[0].id)))
        .expect("the leaf's match under its root");
    let open_in = hit.open_in.as_ref().expect("opened in the top session");
    assert_eq!(open_in.session_id, id);
    assert_eq!(open_in.side_chats, vec![middle[0].id.clone(), leaf[0].id.clone()]);
    let m: c6_api::SessionMatches =
        env.http.get(format!("{}/sessions/{id}/matches?q=dug", env.api)).send().await.unwrap().json().await.unwrap();
    let opens: Vec<Vec<String>> = m.matches.iter().map(|x| x.open.clone()).collect();
    assert!(opens.contains(&vec![middle[0].id.clone(), leaf[0].id.clone()]), "{opens:?}");
    assert_eq!(opens.last().unwrap(), &Vec::<String>::new(), "the parent's own report comes last: {:?}", m.matches);

    // A stop runs down the tree.
    env.mock.push(Reply::ToolCalls(vec![("task".into(), r#"{"description":"middle","prompt":"Again."}"#.into())]));
    env.mock.push(Reply::ToolCalls(vec![("task".into(), r#"{"description":"leaf","prompt":"Again."}"#.into())]));
    let _gate = env.mock.push_gated(Reply::Text("never finishes".into()));
    env.http.post(format!("{}/sessions/{id}/messages", env.api)).json(&json!({"text": "again"})).send().await.unwrap();
    let ids = eventually("three levels working", async || {
        let tree: Vec<Session> = env.http.get(format!("{}/sessions/{id}/children?tree=1", env.api)).send().await.ok()?.json().await.ok()?;
        (tree.len() == 4
            && tree.iter().all(|s| s.status == SessionStatus::Running || s.end_reason.is_some())
            && tree[3].status == SessionStatus::Running)
            .then(|| tree.iter().skip(2).map(|s| s.id.clone()).collect::<Vec<_>>())
    })
    .await;
    env.http.post(format!("{}/sessions/{id}/interrupt", env.api)).send().await.unwrap();
    for sid in ids.iter().chain([&id]) {
        eventually("stopped", async || (turn_end(&env.events(sid).await) == Some(TurnEndReason::Interrupted)).then_some(())).await;
    }
    stop.cancel();
}

/// The subagent-limits setting: depth 1 keeps subagents from starting
/// their own, and one at a time refuses a second.
#[tokio::test]
async fn subagent_limits_apply() {
    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let (worker, stop) = run_worker(state.path()).await;
    let project = tempfile::tempdir().unwrap();
    let r = env
        .http
        .put(format!("{}/settings/subagent-limits", env.api))
        .json(&json!({"max_depth": 0, "max_running": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r = env
        .http
        .put(format!("{}/settings/subagent-limits", env.api))
        .json(&json!({"max_depth": 1, "max_running": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);

    env.mock.push(Reply::ToolCalls(vec![("task".into(), r#"{"description":"one","prompt":"One.","run_in_background":true}"#.into())]));
    let second_launch = env.mock.push_gated_about(
        r#""tool_call_id":"call_0_task""#,
        Reply::ToolCalls(vec![("task".into(), r#"{"description":"two","prompt":"Two."}"#.into())]),
    );
    let child_reply = env.mock.push_gated_about(r#"One.\n\n---\n"#, Reply::Text("one done".into()));
    env.mock.push_about(r#""tool_call_id":"call_0_task""#, Reply::Text("Only one ran.".into()));
    env.mock.push_about("one done", Reply::Text("Only one ran.".into()));
    let id = env.create(&worker, project.path(), "go").await;
    // Background launch results precede resource admission. Wait until the child
    // is actually running before attempting another launch, and keep it working
    // until that launch has hit the concurrent limit. Separate parent calls let
    // the rejection be journaled without waiting for the gated child to finish.
    eventually("first child model request", async || {
        env.mock.requests().iter().any(|r| r["messages"].to_string().contains(r#"One.\n\n---\n"#)).then_some(())
    })
    .await;
    second_launch.notify_one();
    eventually("overlapping subagent launch refused", async || {
        env.events(&id)
            .await
            .iter()
            .any(|e| {
                matches!(
                    &e.kind,
                    EventKind::ToolResult { tool, output, is_error, .. }
                        if tool == "task" && *is_error && output.contains("already working")
                )
            })
            .then_some(())
    })
    .await;
    child_reply.notify_one();
    let ev = eventually("parent done", async || {
        let ev = env.events(&id).await;
        (turn_end(&ev) == Some(TurnEndReason::Completed)).then_some(ev)
    })
    .await;
    let results: Vec<(String, bool)> = ev
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolResult { tool, output, is_error, .. } if tool == "task" => Some((output.clone(), *is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2);
    assert!(
        results.iter().any(|(o, e)| *e
            && o.contains("1 of 1 subagent slots in use")
            && o.contains("one (")
            && o.contains("bg")
            && o.contains("TaskStop")),
        "{results:?}"
    );
    assert!(results.iter().any(|(o, e)| !*e && o.starts_with("Started the subagent in the background")), "{results:?}");
    let children = env.children(&id).await;
    assert_eq!(children.len(), 1);
    let child_events = eventually("admitted child completed", async || {
        let events = env.events(&children[0].id).await;
        (turn_end(&events) == Some(TurnEndReason::Completed)).then_some(events)
    })
    .await;
    assert!(child_events.iter().any(|e| matches!(
        &e.kind,
        EventKind::Assistant { blocks, .. }
            if blocks.iter().any(|b| matches!(b, c6_api::ContentBlock::Text { text, .. } if text == "one done"))
    )));
    match &child_events[0].kind {
        EventKind::Started { tools, .. } => assert!(!tools.iter().any(|t| t == "task" || t == "send_message"), "{tools:?}"),
        _ => panic!(),
    }
    stop.cancel();
}
