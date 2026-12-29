//! M1 acceptance: a coding task runs end to end on a worker and survives a
//! head outage mid-turn.

use std::path::Path;

use c6_api::{Connection, Event, EventKind, Session, SessionDetail, SessionStatus};
use c6_head::HeadConfig;
use c6_testkit::eventually;
use c6_testkit::{MockLlm, Reply};
use c6_worker::{ConnState, Identity, Worker, conn, enroll};
use serde_json::json;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

fn head_config(data_dir: &Path) -> HeadConfig {
    HeadConfig {
        data_dir: data_dir.to_owned(),
        bind: vec!["127.0.0.1".parse().unwrap()],
        ui_port: 0,
        worker_port: 0,
        auth: false,
        ..Default::default()
    }
}

#[tokio::test]
async fn task_runs_and_survives_head_outage() {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let mock = MockLlm::start().await;
    let head_dir = tempfile::tempdir().unwrap();
    let worker_dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("AGENTS.md"), "Always be brief.").unwrap();

    let listeners = crate::HeadListeners::new();
    let head = listeners.start(head_config(head_dir.path())).await;
    let ui_port = head.ui_addrs[0].port();
    let api = format!("http://127.0.0.1:{ui_port}/api/v1");
    let http = reqwest::Client::new();

    let enrollment = c6_head::api::new_enrollment(&head.state, Some("w1")).await.unwrap();
    let identity = enroll::enroll(&enrollment.token).await.unwrap();
    identity.save(worker_dir.path()).unwrap();
    // This fixture asserts the exact task/replay log, not host-pressure advice.
    let worker = Worker::open_with_resource_sampler(
        worker_dir.path(),
        Identity::load(worker_dir.path()).unwrap(),
        c6_worker::ResourceMeasurement::default,
    )
    .await
    .unwrap();
    let worker_id = worker.identity.meta.worker_id;
    let (state_tx, mut state_rx) = watch::channel(ConnState::Connecting);
    let stop = CancellationToken::new();
    tokio::spawn(conn::run(worker.clone(), state_tx, stop.clone()));
    c6_testkit::within("the worker to attach", state_rx.wait_for(|s| matches!(s, ConnState::Attached { .. }))).await.unwrap();

    // Connection and session through the HTTP API.
    let conn: Connection = http
        .post(format!("{api}/connections"))
        .json(&json!({"name": "mock", "base_url": mock.base_url(), "api_key": "sk-test"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(conn.has_api_key);

    mock.push(Reply::ToolCalls(vec![("write".into(), r#"{"path":"hello.txt","content":"hello\n"}"#.into())]));
    mock.push(Reply::Text("Created hello.txt.".into()));
    let session: Session = http
        .post(format!("{api}/sessions"))
        .json(&json!({
            "worker_id": worker_id.0, "cwd": project.path().display().to_string(),
            "connection_id": conn.id, "model": "mock-1", "prompt": "Create hello.txt"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(session.title, "Create hello.txt");

    let detail = |id: String| {
        let http = http.clone();
        let api = api.clone();
        async move { http.get(format!("{api}/sessions/{id}")).send().await.ok()?.json::<SessionDetail>().await.ok() }
    };
    let events = |id: String| {
        let http = http.clone();
        let api = api.clone();
        async move { http.get(format!("{api}/sessions/{id}/events")).send().await.unwrap().json::<Vec<Event>>().await.unwrap() }
    };

    eventually("first turn to finish", async || {
        detail(session.id.clone())
            .await
            .filter(|d| d.session.status == SessionStatus::Idle && d.session.last_seq >= 9 && d.queued.is_empty())
    })
    .await;
    assert_eq!(std::fs::read_to_string(project.path().join("hello.txt")).unwrap(), "hello\n");

    let evs = events(session.id.clone()).await;
    let kinds: Vec<&str> = evs.iter().map(kind).collect();
    assert_eq!(
        kinds,
        ["started", "checkpoint", "user", "turn_started", "assistant", "usage", "tool_result", "assistant", "usage", "turn_ended"]
    );
    let EventKind::Started { system_prompt, .. } = &evs[0].kind else { panic!() };
    assert!(system_prompt.contains("Always be brief."), "AGENTS.md is in the prompt");
    assert_eq!(mock.requests()[0]["model"], "mock-1");

    // Second turn: the head goes away mid-stream; the worker finishes offline.
    let gate = mock.push_gated(Reply::ToolCalls(vec![("bash".into(), r#"{"command":"echo offline > offline.txt"}"#.into())]));
    mock.push(Reply::Text("Wrote offline.txt.".into()));
    http.post(format!("{api}/sessions/{}/messages", session.id)).json(&json!({"text": "Now write offline.txt"})).send().await.unwrap();
    eventually("second turn to start", async || detail(session.id.clone()).await.filter(|d| d.session.status == SessionStatus::Running))
        .await;

    head.shutdown().await.unwrap();
    gate.notify_one();
    eventually("offline turn to finish on the worker", async || {
        let (_, evs) = worker.journal.load_session(&session.id).await.unwrap()?;
        matches!(evs.last()?.kind, Some(c6_proto::session_event::Kind::TurnEnded(_))).then_some(())
    })
    .await;
    assert!(project.path().join("offline.txt").exists());
    let (_, journal) = worker.journal.load_session(&session.id).await.unwrap().unwrap();

    // The head comes back on the same ports and catches up.
    let head = listeners.start(head_config(head_dir.path())).await;
    let last = journal.last().unwrap().seq;
    eventually("head to catch up", async || {
        detail(session.id.clone()).await.filter(|d| d.session.last_seq == last && d.session.status == SessionStatus::Idle)
    })
    .await;

    let synced = head.state.store.events_after(&session.id, 0, 10_000).await.unwrap();
    assert_eq!(synced, journal, "head log equals the worker journal");
    // The stream replays the log, then says it has (what follows is live).
    let (window, replayed) = replay(ui_port, &session.id, "after=0").await;
    assert_eq!(window, None);
    // Internal dispatch and refresh evidence is not in public replay.
    let all = events(session.id.clone()).await;
    let visible = |start, end| all.iter().map(|e| e.seq).filter(|seq| (start..=end).contains(seq)).collect::<Vec<_>>();
    assert_eq!(replayed.iter().map(|e| e.seq).collect::<Vec<_>>(), visible(0, last));

    // A window: the last turn, from your message (a tail of 3 reaches into
    // it), and before it only what the summary needs.
    let second = all.iter().rev().find(|e| matches!(e.kind, EventKind::User { .. })).unwrap().seq;
    let (window, tail) = replay(ui_port, &session.id, "after=0&tail=3").await;
    assert_eq!(window, Some(second));
    let (before, from): (Vec<_>, Vec<_>) = tail.iter().partition(|e| e.seq < second);
    assert!(before.iter().all(|e| e.kind.summary()), "{before:?}");
    let summary: Vec<u64> = all.iter().filter(|e| e.seq < second && e.kind.summary()).map(|e| e.seq).collect();
    assert_eq!(before.iter().map(|e| e.seq).collect::<Vec<_>>(), summary);
    assert_eq!(from.iter().map(|e| e.seq).collect::<Vec<_>>(), visible(second, last));
    // Or one reaching back to an event: from the turn it's in.
    let (window, _) = replay(ui_port, &session.id, "after=0&tail=3&at=5").await;
    assert_eq!(window, Some(3));
    // Scrolling up: the turn before, whole.
    let page: Vec<Event> =
        http.get(format!("{api}/sessions/{}/events?before={second}&limit=3", session.id)).send().await.unwrap().json().await.unwrap();
    assert_eq!(page.iter().map(|e| e.seq).collect::<Vec<_>>(), visible(3, second - 1));
    eventually("worker to see the acks", async || worker.journal.unacked().await.unwrap().is_empty().then_some(())).await;

    stop.cancel();
    head.shutdown().await.unwrap();
}

/// A session's stream from `query` up to where it says it has caught up:
/// the window it says it sends, and the events.
async fn replay(ui_port: u16, session: &str, query: &str) -> (Option<u64>, Vec<Event>) {
    use futures::StreamExt;
    let url = format!("ws://127.0.0.1:{ui_port}/api/v1/sessions/{session}/stream?{query}");
    let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    let (mut window, mut events) = (None, Vec::new());
    loop {
        let msg = c6_testkit::within("the next stream message", ws.next()).await.unwrap().unwrap();
        let tokio_tungstenite::tungstenite::Message::Text(text) = msg else { continue };
        match serde_json::from_str::<c6_api::StreamMsg>(&text).unwrap() {
            c6_api::StreamMsg::Event { event } => events.push(event),
            c6_api::StreamMsg::Window { from } => window = Some(from),
            c6_api::StreamMsg::Synced => return (window, events),
            _ => {}
        }
    }
}

#[tokio::test]
async fn bad_cwd_fails_the_session() {
    let mock = MockLlm::start().await;
    let head_dir = tempfile::tempdir().unwrap();
    let worker_dir = tempfile::tempdir().unwrap();
    let head = c6_head::start(head_config(head_dir.path())).await.unwrap();
    let api = format!("http://127.0.0.1:{}/api/v1", head.ui_addrs[0].port());
    let http = reqwest::Client::new();

    let enrollment = c6_head::api::new_enrollment(&head.state, None).await.unwrap();
    enroll::enroll(&enrollment.token).await.unwrap().save(worker_dir.path()).unwrap();
    let worker = Worker::open(worker_dir.path(), Identity::load(worker_dir.path()).unwrap()).await.unwrap();
    let stop = CancellationToken::new();
    tokio::spawn(conn::run(worker.clone(), watch::channel(ConnState::Connecting).0, stop.clone()));

    let conn: Connection = http
        .post(format!("{api}/connections"))
        .json(&json!({"name": "m", "base_url": mock.base_url()}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let session: Session = http
        .post(format!("{api}/sessions"))
        .json(&json!({"worker_id": worker.identity.meta.worker_id.0, "cwd": "/definitely/not/here", "connection_id": conn.id, "model": "m", "prompt": "hi"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let detail = eventually("rejection", async || {
        let d: SessionDetail = http.get(format!("{api}/sessions/{}", session.id)).send().await.ok()?.json().await.ok()?;
        (d.session.status == SessionStatus::Failed).then_some(d)
    })
    .await;
    assert!(detail.session.error.as_deref().unwrap().contains("does not exist"), "{:?}", detail.session);
    assert_eq!(detail.queued[0].rejected.as_deref(), Some("session failed to start"));
    let r = http.post(format!("{api}/sessions/{}/messages", session.id)).json(&json!({"text": "again"})).send().await.unwrap();
    assert_eq!(r.status(), 400);

    stop.cancel();
    head.shutdown().await.unwrap();
}

fn kind(e: &Event) -> &'static str {
    match e.kind {
        EventKind::Started { .. } => "started",
        EventKind::User { .. } => "user",
        EventKind::TurnStarted { .. } => "turn_started",
        EventKind::Assistant { .. } => "assistant",
        EventKind::ToolResult { .. } => "tool_result",
        EventKind::Usage { .. } => "usage",
        EventKind::TurnEnded { .. } => "turn_ended",
        EventKind::Error { .. } => "error",
        EventKind::Compaction { .. } => "compaction",
        EventKind::ModelSwitched { .. } => "model_switched",
        EventKind::Checkpoint { .. } => "checkpoint",
        EventKind::Rewound { .. } => "rewound",
        EventKind::BackgroundTask { .. } => "background_task",
        EventKind::Output { .. } => "output",
        EventKind::Memory { .. } => "memory",
        EventKind::Approval { .. } => "approval",
        EventKind::Notice { .. } => "notice",
        EventKind::Question { .. } => "question",
        EventKind::SubagentSpawned { .. } => "subagent_spawned",
        EventKind::SubagentModelSet { .. } => "subagent_model_set",
        EventKind::NoticeQueued { .. } => "notice_queued",
        EventKind::PlaceChanged { .. } => "place_changed",
    }
}
