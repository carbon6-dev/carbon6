//! M5 chaos: head restarts mid-turn, worker restarts mid-turn, and a worker
//! that lost its journal.

#[path = "liveness.rs"]
mod liveness;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use c6_api::{Event, EventKind, SessionDetail, SessionStatus, TurnEndReason};
use c6_head::HeadConfig;
use c6_testkit::eventually;
use c6_testkit::{MockLlm, Reply};
use c6_worker::{ConnState, Worker, conn, enroll};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

fn cfg(dir: &Path) -> HeadConfig {
    HeadConfig {
        data_dir: dir.to_owned(),
        bind: vec!["127.0.0.1".parse().unwrap()],
        ui_port: 0,
        worker_port: 0,
        auth: false,
        ..Default::default()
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

struct Env {
    head: Option<c6_head::Head>,
    listeners: crate::HeadListeners,
    head_dir: tempfile::TempDir,
    api: String,
    http: reqwest::Client,
    mock: MockLlm,
    conn_id: String,
}

impl Env {
    async fn new() -> Self {
        let head_dir = tempfile::tempdir().unwrap();
        let listeners = crate::HeadListeners::new();
        let head = listeners.start(cfg(head_dir.path())).await;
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
        Self { head: Some(head), listeners, head_dir, api, http, mock, conn_id: conn["id"].as_str().unwrap().to_owned() }
    }

    async fn enroll(&self, state: &Path) {
        self.enroll_named(state, None).await;
    }

    async fn enroll_named(&self, state: &Path, name: Option<&str>) {
        let e = c6_head::api::new_enrollment(&self.head.as_ref().unwrap().state, name).await.unwrap();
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

    async fn idle_after(&self, id: &str, min_seq: u64) -> SessionDetail {
        eventually("session idle", async || {
            self.detail(id)
                .await
                .filter(|d| d.session.status == SessionStatus::Idle && d.queued.is_empty() && d.session.last_seq >= min_seq)
        })
        .await
    }
}

#[tokio::test]
async fn queued_input_follows_worker_turns_while_upload_is_frozen() {
    use c6_proto::session_event::Kind;
    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let worker = crate::open_worker(state.path()).await;
    let expire = Arc::new(tokio::sync::Notify::new());
    worker.overrides.lock().unwrap().stall_upload = Some(expire.clone());
    let (tx, mut rx) = watch::channel(ConnState::Connecting);
    let stop = CancellationToken::new();
    tokio::spawn(conn::run(worker.clone(), tx, stop.clone()));
    c6_testkit::within("attach", rx.wait_for(|s| matches!(s, ConnState::Attached { .. }))).await.unwrap();
    env.mock.push(Reply::Text("first done".into()));
    let gate = env.mock.push_gated(Reply::Text("second done".into()));
    env.mock.push(Reply::Text("queue drained".into()));
    let id = env.create(&worker, project.path(), "start").await;
    let log = async || worker.journal.events_after(&id, 0, 500).await.unwrap();
    let turns = async || log().await.iter().filter(|e| matches!(e.kind, Some(Kind::TurnEnded(_)))).count();
    eventually("worker idle without uploading TurnEnded", async || (turns().await == 1).then_some(())).await;
    let head = &env.head.as_ref().unwrap().state;
    sqlx::query("UPDATE sessions SET status='running' WHERE id=?").bind(&id).execute(head.store.pool()).await.unwrap();
    let send = async |text: &str| {
        let queued: c6_api::QueuedInput = env
            .http
            .post(format!("{}/sessions/{id}/messages", env.api))
            .json(&json!({"text":text}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        queued.command_id
    };
    let idle = send("idle input").await;
    eventually("idle worker takes input before any ack", async || (env.mock.requests().len() == 2).then_some(())).await;
    let a = send("first queued").await;
    let b = send("second queued").await;
    eventually("both inputs in the running actor's inbox", async || {
        (worker.sessions.inbox_holds(&id, &a) && worker.sessions.inbox_holds(&id, &b)).then_some(())
    })
    .await;
    assert_eq!(turns().await, 1);
    gate.notify_one();
    // Inputs that reach a running turn join it at the next model-request
    // boundary (c6_agent::run_turn), so the second turn consumes both.
    eventually("the running turn takes both inputs", async || (turns().await == 2 && env.mock.requests().len() == 3).then_some(())).await;
    let last = log().await.last().unwrap().seq;
    assert!(head.store.events_after(&id, 0, 1).await.unwrap().is_empty());
    expire.notify_one();
    env.idle_after(&id, last).await;
    let users: Vec<_> = log()
        .await
        .into_iter()
        .filter_map(|e| match e.kind {
            Some(Kind::User(u)) => Some(u.command_id),
            _ => None,
        })
        .skip(1)
        .collect();
    assert_eq!(users, [idle, a, b]);
    assert_eq!(env.mock.requests().len(), 3);
    stop.cancel();
}

#[tokio::test]
async fn stalled_upload_with_live_control_reconnects_and_resolves() {
    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let worker = crate::open_worker(state.path()).await;
    let expire = Arc::new(tokio::sync::Notify::new());
    worker.overrides.lock().unwrap().stall_upload = Some(expire.clone());
    let (tx, mut rx) = watch::channel(ConnState::Connecting);
    let stop = CancellationToken::new();
    tokio::spawn(conn::run(worker.clone(), tx, stop.clone()));
    c6_testkit::within("first attach", rx.wait_for(|s| matches!(s, ConnState::Attached { .. }))).await.unwrap();
    let head = &env.head.as_ref().unwrap().state;
    let wid = worker.identity.meta.worker_id;
    let original = head.registry.get(wid).unwrap().conn_id;
    env.mock
        .push(Reply::ToolCalls(vec![("task".into(), json!({"description":"dig","prompt":"Dig.","run_in_background":true}).to_string())]));
    let inspect = env.mock.push_gated(Reply::ToolCalls(vec![("bash_output".into(), json!({"id":"bg1"}).to_string())]));
    env.mock.push(Reply::Text("Waiting for the child.".into()));
    env.mock.push(Reply::Text("Child admitted.".into()));
    env.mock.push(Reply::Text("Done.".into()));
    let id = env.create(&worker, project.path(), "delegate").await;
    eventually("child is awaiting admission", async || {
        let events = worker.journal.events_after(&id, 0, 100).await.ok()?;
        let child = events.iter().find_map(|event| match &event.kind {
            Some(c6_proto::session_event::Kind::SubagentSpawned(s)) => Some(s),
            _ => None,
        })?;
        (worker.sessions.task_state(&child.child_session_id, &child.background_task_id)["status"] == "waiting").then_some(())
    })
    .await;
    inspect.notify_one();
    eventually("parent sees the admission wait", async || {
        env.mock.requests().iter().any(|r| r.to_string().contains("waiting for the head to admit this subagent")).then_some(())
    })
    .await;
    worker.link.fresh_credential(&id, &env.conn_id).await.unwrap();
    assert_eq!(head.registry.get(wid).unwrap().conn_id, original);
    let last = worker.journal.unacked().await.unwrap().into_iter().find(|c| c.session_id == id).unwrap().last_seq;
    expire.notify_one();
    eventually("replacement attach after the stalled uploader", async || (head.registry.get(wid)?.conn_id != original).then_some(())).await;
    eventually("ordered replay and committed acknowledgments", async || {
        // The public events API omits internal records (e.g. SpecRefreshed),
        // so only the durable raw journal can prove a gap-free replay.
        let events = head.store.events_after(&id, 0, i64::MAX).await.ok()?;
        (events.last()?.seq >= last
            && events.windows(2).all(|w| w[1].seq == w[0].seq + 1)
            && !worker.journal.unacked().await.unwrap().iter().any(|c| c.session_id == id && c.acked_seq < last))
        .then_some(())
    })
    .await;
    let replayed = head.store.events_after(&id, 0, last as i64).await.unwrap();
    assert_eq!(replayed, worker.journal.events_after(&id, 0, last as u32).await.unwrap());
    eventually("one uplink incident and its recovery", async || {
        let episodes: i64 = sqlx::query_scalar("SELECT count(*) FROM worker_journal_alerts a JOIN worker_journal_alerts b USING(worker_id,episode_ms) WHERE a.kind='uplink' AND b.kind='uplink_recovered' AND a.worker_id=?")
            .bind(wid.to_string()).fetch_one(head.store.pool()).await.unwrap();
        (episodes == 1).then_some(())
    }).await;
    stop.cancel();
}

/// A durability failure is local to an actor, not a worker restart. Neither
/// resuming the open turn nor delivering inputs already queued needs a poke.
#[tokio::test]
async fn journal_failure_resumes_without_an_external_poke() {
    let env = Env::new().await;
    let prompt = "EDITED-RECOVERY: continue the turn after its failed journal write.";
    assert!(
        env.http
            .put(format!("{}/settings/prompts/session.resume_after_failure", env.api))
            .json(&json!({"body": prompt}))
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let (worker, stop) = run_worker(state.path()).await;
    let project = tempfile::tempdir().unwrap();
    let gate = env.mock.push_gated(Reply::Text("reject-this-journal-event".into()));
    env.mock.push(Reply::Text("Recovered the interrupted work.".into()));
    let id = env.create(&worker, project.path(), "finish the work").await;
    eventually("the first request to reach the model", async || (!env.mock.requests().is_empty()).then_some(())).await;
    let db = sqlx::SqlitePool::connect(&format!("sqlite:{}", state.path().join("journal.db").display())).await.unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_turn_write BEFORE INSERT ON events \
         WHEN instr(NEW.data, CAST('reject-this-journal-event' AS BLOB)) > 0 \
         BEGIN SELECT RAISE(FAIL, 'injected journal write failure'); END",
    )
    .execute(&db)
    .await
    .unwrap();
    gate.notify_one();
    eventually("the failed turn to resume without a message or notice", async || {
        env.events(&id).await.iter().any(|e| matches!(&e.kind, EventKind::Assistant { blocks, .. } if format!("{blocks:?}").contains("Recovered the interrupted work"))).then_some(())
    }).await;
    let events = env.events(&id).await;
    assert!(events.iter().any(|e| matches!(&e.kind, EventKind::TurnEnded { reason, .. } if *reason == TurnEndReason::Error)));
    assert_eq!(env.mock.requests().len(), 2);
    assert!(env.mock.requests()[1]["messages"].to_string().contains(prompt));
    stop.cancel();
    db.close().await;
}

#[tokio::test]
async fn journal_failure_preserves_inputs_waiting_for_the_next_boundary() {
    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let (worker, stop) = run_worker(state.path()).await;
    let project = tempfile::tempdir().unwrap();
    let gate = env.mock.push_gated(Reply::Text("reject-this-journal-event".into()));
    env.mock.push(Reply::Text("Saw the queued input after recovery.".into()));
    let id = env.create(&worker, project.path(), "finish the work").await;
    eventually("the first model request", async || (!env.mock.requests().is_empty()).then_some(())).await;
    // Go directly to the worker: the head cannot rescue this by redelivery.
    worker
        .sessions
        .handle(c6_proto::SessionCommand {
            session_id: id.clone(),
            command_id: "queued-before-failure".into(),
            ownership_epoch: 0,
            kind: Some(c6_proto::session_command::Kind::Input(c6_proto::UserInput {
                text: "Do not drop this queued input".into(),
                ..Default::default()
            })),
        })
        .await
        .unwrap();
    eventually("input waiting in the worker inbox", async || worker.sessions.inbox_holds(&id, "queued-before-failure").then_some(())).await;
    let db = sqlx::SqlitePool::connect(&format!("sqlite:{}", state.path().join("journal.db").display())).await.unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_turn_write BEFORE INSERT ON events \
         WHEN instr(NEW.data, CAST('reject-this-journal-event' AS BLOB)) > 0 \
         BEGIN SELECT RAISE(FAIL, 'injected journal write failure'); END",
    )
    .execute(&db)
    .await
    .unwrap();
    gate.notify_one();
    eventually("the queued input to be taken after the failed actor recovers", async || {
        env.events(&id)
            .await
            .iter()
            .any(|e| matches!(&e.kind, EventKind::User { command_id, .. } if command_id == "queued-before-failure"))
            .then_some(())
    })
    .await;
    let events = env.events(&id).await;
    assert_eq!(
        events.iter().filter(|e| matches!(&e.kind, EventKind::User { command_id, .. } if command_id == "queued-before-failure")).count(),
        1
    );
    stop.cancel();
    db.close().await;
}

#[tokio::test]
async fn journal_failure_keeps_a_notice_whose_queue_marker_could_not_be_written() {
    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let (worker, stop) = run_worker(state.path()).await;
    let project = tempfile::tempdir().unwrap();
    let gate = env.mock.push_gated(Reply::Text("The old request was canceled.".into()));
    env.mock.push(Reply::Text("Recovered with the notice.".into()));
    let id = env.create(&worker, project.path(), "finish the work").await;
    eventually("the first model request", async || (!env.mock.requests().is_empty()).then_some(())).await;
    let db = sqlx::SqlitePool::connect(&format!("sqlite:{}", state.path().join("journal.db").display())).await.unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_notice_write BEFORE INSERT ON events \
         WHEN instr(NEW.data, CAST('notice-with-no-marker' AS BLOB)) > 0 \
         BEGIN SELECT RAISE(FAIL, 'injected notice queue failure'); END",
    )
    .execute(&db)
    .await
    .unwrap();
    worker
        .sessions
        .handle(c6_proto::SessionCommand {
            session_id: id.clone(),
            command_id: "notice-with-no-marker".into(),
            ownership_epoch: 0,
            kind: Some(c6_proto::session_command::Kind::Input(c6_proto::UserInput {
                text: "This notice must survive its failed queue write".into(),
                from_session_id: "sender".into(),
                ..Default::default()
            })),
        })
        .await
        .unwrap();
    eventually("the failed actor to stop its old turn", async || (worker.sessions.running() == 0).then_some(())).await;
    sqlx::query("DROP TRIGGER fail_notice_write").execute(&db).await.unwrap();
    gate.notify_one();
    eventually("the retained notice to be taken without head redelivery", async || {
        env.events(&id)
            .await
            .iter()
            .any(|e| matches!(&e.kind, EventKind::User { command_id, .. } if command_id == "notice-with-no-marker"))
            .then_some(())
    })
    .await;
    let events = env.events(&id).await;
    // Scheduling may append updated queue snapshots; they must all retain
    // the same notice and payload, not become independent deliveries.
    let queued: std::collections::HashSet<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::NoticeQueued { command_id, text, .. } if command_id == "notice-with-no-marker" => {
                Some((command_id.as_str(), text.as_str()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(queued, std::collections::HashSet::from([("notice-with-no-marker", "This notice must survive its failed queue write")]));
    assert_eq!(
        events.iter().filter(|e| matches!(&e.kind, EventKind::User { command_id, .. } if command_id == "notice-with-no-marker")).count(),
        1
    );
    stop.cancel();
    db.close().await;
}

#[tokio::test]
async fn journal_failure_keeps_a_background_completion_before_its_first_event() {
    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let (worker, stop) = run_worker(state.path()).await;
    let project = tempfile::tempdir().unwrap();
    let release = project.path().join("finish");
    let shell_gate = crate::shell_gate::ShellGate::new();
    env.mock.push(Reply::ToolCalls(vec![(
        "bash".into(),
        json!({
            "command": shell_gate.command(&release, "printf 'completion output\\n'"), "run_in_background": true
        })
        .to_string(),
    )]));
    let gate = env.mock.push_gated(Reply::Text("The old request was canceled.".into()));
    env.mock.push(Reply::Text("Saw the completed background command.".into()));
    let id = env.create(&worker, project.path(), "start the background command").await;
    eventually("the background start and the gated second request", async || {
        (env.mock.requests().len() == 2
            && env.events(&id).await.iter().any(|e| matches!(&e.kind, EventKind::BackgroundTask { state, .. } if state == "started")))
        .then_some(())
    })
    .await;
    let db = sqlx::SqlitePool::connect(&format!("sqlite:{}", state.path().join("journal.db").display())).await.unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_completion BEFORE INSERT ON events \
         WHEN instr(NEW.data, CAST('finished' AS BLOB)) > 0 \
         BEGIN SELECT RAISE(FAIL, 'injected background completion failure'); END",
    )
    .execute(&db)
    .await
    .unwrap();
    std::fs::write(&release, "").unwrap();
    eventually("recovery to close the turn after its completion callback failed", async || {
        env.events(&id)
            .await
            .iter()
            .any(|e| matches!(&e.kind, EventKind::TurnEnded { reason, .. } if *reason == TurnEndReason::Error))
            .then_some(())
    })
    .await;
    sqlx::query("DROP TRIGGER fail_completion").execute(&db).await.unwrap();
    gate.notify_one();
    eventually("the completion notice to be taken without callback redelivery", async || {
        env.events(&id)
            .await
            .iter()
            .any(|e| matches!(&e.kind, EventKind::User { command_id, .. } if command_id == "task:bg1:finished"))
            .then_some(())
    })
    .await;
    let events = env.events(&id).await;
    assert_eq!(events.iter().filter(|e| matches!(&e.kind, EventKind::BackgroundTask { state, .. } if state == "finished")).count(), 1);
    assert_eq!(
        events.iter().filter(|e| matches!(&e.kind, EventKind::User { command_id, .. } if command_id == "task:bg1:finished")).count(),
        1
    );
    stop.cancel();
    db.close().await;
}

#[tokio::test]
async fn approved_self_placement_survives_head_restart_until_turn_end() {
    let mut env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let (worker, stop) = run_worker(state.path()).await;
    let source = tempfile::tempdir().unwrap();
    let destination = tempfile::tempdir().unwrap();
    let cwd = destination.path().canonicalize().unwrap();
    let gate = env.mock.push_gated(Reply::Text("finished".into()));
    let id = env.create(&worker, source.path(), "hold this turn").await;
    eventually("running", async || env.detail(&id).await.filter(|d| d.session.status == SessionStatus::Running)).await;
    let path = format!("{}/sessions/{id}/placement", env.api);
    let places: Value = env.http.get(&path).send().await.unwrap().json().await.unwrap();
    let body = json!({"kind":"target", "worker":worker.identity.meta.worker_id.0, "cwd":cwd, "expected_place_seq":places[0]["seq"]});
    assert_eq!(env.http.post(&path).json(&body).send().await.unwrap().status(), reqwest::StatusCode::CONFLICT);
    let st = &env.head.as_ref().unwrap().state;
    let ask = c6_head::agent_ops::call_for(st, &id, "sessions.place.change", json!({"id":id,"body":body})).await.unwrap();
    let decision = ask["asked"].as_i64().unwrap();
    let approved =
        c6_head::decisions::answer(st, decision, &c6_api::DecisionAnswer { option: Some("Allow".into()), ..Default::default() }, "test")
            .await
            .unwrap();
    assert!(approved.context["placement_command_id"].is_null());
    assert!(approved.context["placement_result"].as_str().unwrap().contains("turn ends"));
    eventually("quiet notice while running", async || {
        env.events(&id).await.into_iter().find(|e| matches!(&e.kind, EventKind::Notice { message, .. } if message.contains("turn ends")))
    })
    .await;
    let notice_id = format!("placement-wait:{decision}");
    let (notice_state, data): (String, Vec<u8>) =
        sqlx::query_as("SELECT state, data FROM commands WHERE id = ?").bind(&notice_id).fetch_one(st.store.pool()).await.unwrap();
    assert_eq!(notice_state, "done", "the journaled quiet notice must retire its command before the idle boundary");
    let notice = c6_proto::decode_stored_command(&data).unwrap();
    worker.sessions.handle(notice.clone()).await.unwrap();
    env.head.take().unwrap().shutdown().await.unwrap();
    env.head = Some(env.listeners.start(cfg(env.head_dir.path())).await);
    let st = &env.head.as_ref().unwrap().state;
    let pending = c6_head::decisions::get(st, decision).await.unwrap().unwrap();
    assert_eq!(pending.context["placement_until"], approved.context["placement_until"]);
    worker.sessions.handle(notice).await.unwrap();
    worker
        .sessions
        .handle(c6_proto::SessionCommand {
            session_id: id.clone(),
            command_id: "quiet-replay-barrier".into(),
            kind: Some(c6_proto::session_command::Kind::QuietNotice(c6_proto::Notice {
                message: "replay barrier".into(),
                ..Default::default()
            })),
            ..Default::default()
        })
        .await
        .unwrap();
    eventually("quiet replay barrier journaled", async || worker.journal.is_applied("quiet-replay-barrier").await.unwrap().then_some(()))
        .await;
    env.mock.push(Reply::Text("noted".into()));
    gate.notify_one();
    let settled = eventually("approved move completed", async || {
        c6_head::decisions::get(st, decision)
            .await
            .unwrap()
            .filter(|d| d.context["placement_until"].is_null() && d.context["placement_result"].is_string())
    })
    .await;
    assert!(settled.context["placement_result"].as_str().unwrap().contains("completed"), "{}", settled.context);
    let events = env.events(&id).await;
    assert_eq!(events.iter().filter(|e| matches!(&e.kind, EventKind::Notice { message, .. } if message.contains("turn ends"))).count(), 1);
    assert_eq!(events.iter().filter(|e| matches!(e.kind, EventKind::PlaceChanged { .. })).count(), 1);
    assert_eq!(Path::new(&env.detail(&id).await.unwrap().session.cwd), cwd.as_path());
    stop.cancel();
}

#[tokio::test]
async fn head_restarts_during_a_long_turn() {
    let mut env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let (worker, stop) = run_worker(state.path()).await;
    let project = tempfile::tempdir().unwrap();
    const STEPS: usize = 15;
    let mut restarts = Vec::new();
    for i in 0..STEPS {
        let reply = Reply::ToolCalls(vec![("bash".into(), format!(r#"{{"command":"echo step-{i}"}}"#))]);
        if i % 5 == 0 {
            restarts.push((i, env.mock.push_gated(reply)));
        } else {
            env.mock.push(reply);
        }
    }
    env.mock.push(Reply::Text("finished".into()));
    let id = env.create(&worker, project.path(), "do the steps").await;

    for (step, gate) in restarts {
        // Restart at known points in a live turn, not a delay that can
        // expire during setup or after all the steps on a loaded machine.
        c6_testkit::eventually_or("the next gated step", async || (env.mock.requests().len() > step).then_some(()), || env.mock.log())
            .await;
        env.head.take().unwrap().shutdown().await.unwrap();
        gate.notify_one();
        // Keep the offline-progress coverage: this tool result must be
        // journaled with no head, before a new attachment can upload it.
        let result = eventually("the next step to finish offline", async || {
            let (_, events) = worker.journal.load_session(&id).await.unwrap()?;
            let result = events
                .iter()
                .filter_map(|e| match &e.kind {
                    Some(c6_proto::session_event::Kind::ToolResult(r)) => Some(r.clone()),
                    _ => None,
                })
                .nth(step);
            assert!(
                result.is_some() || !events.iter().any(|e| matches!(e.kind, Some(c6_proto::session_event::Kind::TurnEnded(_)))),
                "the turn ended before step {step}: {events:?}"
            );
            result
        })
        .await;
        assert!(!result.is_error, "{result:?}");
        assert_eq!(result.output, format!("step-{step}\n"));
        env.head = Some(env.listeners.start(cfg(env.head_dir.path())).await);
        eventually("the worker to reattach", async || {
            (env.head.as_ref().unwrap().state.registry.get(worker.identity.meta.worker_id).is_some() && worker.link.is_connected())
                .then_some(())
        })
        .await;
    }
    // Wait for a terminal event, not the expected successful event count:
    // an early error should fail the assertions, not turn into a timeout.
    let ended = eventually("the restarted turn to end", async || {
        env.detail(&id).await.filter(|d| d.session.status == SessionStatus::Idle && d.session.end_reason.is_some())
    })
    .await;
    assert_eq!(ended.session.end_reason, Some(TurnEndReason::Completed), "{ended:?}");
    let (_, journal) = worker.journal.load_session(&id).await.unwrap().unwrap();
    let head_log = env.head.as_ref().unwrap().state.store.events_after(&id, 0, 100_000).await.unwrap();
    assert_eq!(head_log, journal, "head and worker agree byte for byte");
    let outputs: Vec<String> = env
        .events(&id)
        .await
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::ToolResult { output, .. } => Some(output),
            _ => None,
        })
        .collect();
    assert_eq!(outputs, (0..STEPS).map(|i| format!("step-{i}\n")).collect::<Vec<_>>());
    stop.cancel();
}

#[tokio::test]
async fn worker_restart_mid_turn_then_continue() {
    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let (first, stop_first) = run_worker(state.path()).await;
    let project = tempfile::tempdir().unwrap();
    let _gate = env.mock.push_gated(Reply::Text("never finishes".into()));
    let id = env.create(&first, project.path(), "start").await;
    eventually("turn running", async || env.detail(&id).await.filter(|d| d.session.status == SessionStatus::Running)).await;

    // "Crash": the old process stops talking; a new one opens the same state
    // (once the old one has released the state directory lock).
    env.mock.push(Reply::Text("carried on".into()));
    stop_first.cancel();
    drop(first);
    let (second, stop_second) = run_worker(state.path()).await;

    // The turn the restart cut short is closed as such, and the session
    // goes on by itself, told why (docs/restarts.md §4).
    eventually("the session carrying on", async || {
        let events = env.events(&id).await;
        let cut = events.iter().position(|e| matches!(e.kind, EventKind::TurnEnded { reason: TurnEndReason::WorkerRestarted, .. }))?;
        events[cut..]
            .iter()
            .any(|e| matches!(&e.kind, EventKind::Assistant { blocks, .. } if format!("{blocks:?}").contains("carried on")))
            .then_some(())
    })
    .await;
    assert!(
        env.mock.requests().iter().any(|r| r["messages"].to_string().contains("worker restarted while you were working")),
        "the agent is told its turn was cut short"
    );
    env.idle_after(&id, 0).await;

    // And it keeps working on the restarted worker.
    env.mock.push(Reply::Text("back again".into()));
    let last = env.events(&id).await.last().unwrap().seq;
    env.http.post(format!("{}/sessions/{id}/messages", env.api)).json(&json!({"text": "continue"})).send().await.unwrap();
    env.idle_after(&id, last + 4).await;
    let texts: Vec<String> = env
        .events(&id)
        .await
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::Assistant { blocks, .. } => Some(format!("{blocks:?}")),
            _ => None,
        })
        .collect();
    assert!(texts.last().unwrap().contains("back again"));
    drop(second);
    stop_second.cancel();
}

#[tokio::test]
async fn lost_journal_is_restored_from_the_head() {
    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    let (worker, stop) = run_worker(state.path()).await;
    let project = tempfile::tempdir().unwrap();
    env.mock.push(Reply::Text("first answer".into()));
    let id = env.create(&worker, project.path(), "remember the word pineapple").await;
    env.idle_after(&id, 6).await;
    stop.cancel();
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Same identity, empty state: the journal is gone.
    let fresh = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(c6_worker::identity::identity_dir(fresh.path())).unwrap();
    for f in std::fs::read_dir(c6_worker::identity::identity_dir(state.path())).unwrap().flatten() {
        std::fs::copy(f.path(), c6_worker::identity::identity_dir(fresh.path()).join(f.file_name())).unwrap();
    }
    let (_reborn, stop2) = run_worker(fresh.path()).await;

    env.mock.push(Reply::Text("it was pineapple".into()));
    let before = env.mock.requests().len();
    env.http.post(format!("{}/sessions/{id}/messages", env.api)).json(&json!({"text": "what was the word?"})).send().await.unwrap();
    env.idle_after(&id, 10).await;
    let req = &env.mock.requests()[before];
    let msgs = req["messages"].as_array().unwrap();
    let all: String = msgs.iter().map(|m| m["content"].to_string()).collect();
    assert!(all.contains("remember the word pineapple") && all.contains("first answer"), "history restored: {all}");
    stop2.cancel();
}

/// A background command outlives a worker restart: the restarted worker
/// takes it up, follows its output, and its end (exit code and all of its
/// output) reaches the agent as usual (docs/restarts.md §3).
#[tokio::test]
async fn a_background_command_outlives_a_worker_restart() {
    let env = Env::new().await;
    let state = tempfile::tempdir().unwrap();
    env.enroll(state.path()).await;
    // The first worker runs in a runtime of its own, ended below as a real
    // worker's process ends: everything it was doing stops with it.
    let first_rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let st = state.path().to_owned();
    let (first, stop_first) = first_rt.spawn(async move { run_worker(&st).await }).await.unwrap();
    let project = tempfile::tempdir().unwrap();
    let gate = project.path().join("gate");
    let shell_gate = crate::shell_gate::ShellGate::new();
    // Its output ("early-line", "late-line") differs from its text.
    let wait = shell_gate.command(&gate, "printf 'late-%s\\n' line; exit 3");
    let command = format!("printf 'early-%s\\n' line; {wait}");
    env.mock.push(Reply::ToolCalls(vec![("bash".into(), json!({"command": command, "run_in_background": true}).to_string())]));
    env.mock.push(Reply::Text("started it".into()));
    let id = env.create(&first, project.path(), "run the long job").await;
    let detail = env.idle_after(&id, 4).await;
    let started = eventually("the command's first output", async || {
        let held = state.path().join("held").join(&id);
        let task = std::fs::read_dir(&held).ok()?.flatten().next()?.path();
        std::fs::read_to_string(task.join("out")).ok().filter(|o| o.contains("early-line")).map(|_| task)
    })
    .await;

    // The worker goes; the command doesn't. (The next worker opens the
    // state once this one lets go of it: `run_worker` waits for that.)
    stop_first.cancel();
    drop(first);
    first_rt.shutdown_background();
    let meta: Value = serde_json::from_slice(&std::fs::read(started.join("meta.json")).unwrap()).unwrap();
    let pgid = nix::unistd::Pid::from_raw(meta["pgid"].as_i64().unwrap() as i32);
    assert!(nix::sys::signal::kill(pgid, None).is_ok(), "still running without its worker");
    env.mock.push(Reply::Text("the job finished".into()));
    let (second, stop_second) = run_worker(state.path()).await;

    // It finishes under the new worker, and its end wakes the agent.
    std::fs::write(&gate, "").unwrap();
    let after = detail.session.last_seq;
    let code = eventually("the command's end, reported", async || {
        env.events(&id).await.into_iter().find_map(|e| match e.kind {
            EventKind::BackgroundTask { state, exit_code, .. } if e.seq > after && state == "finished" => Some(exit_code),
            _ => None,
        })
    })
    .await;
    assert_eq!(code, 3, "its exit code");
    // The agent is told, with all of its output, from both workers' time.
    eventually("the agent told of its end", async || {
        env.mock
            .requests()
            .iter()
            .any(|r| {
                let m = r["messages"].to_string();
                m.contains("early-line") && m.contains("late-line")
            })
            .then_some(())
    })
    .await;
    assert!(
        !env.events(&id).await.iter().any(|e| matches!(&e.kind, EventKind::BackgroundTask { state, .. } if state == "lost")),
        "not lost"
    );
    eventually("its files cleared", async || (!started.exists()).then_some(())).await;
    drop(second);
    stop_second.cancel();
}
