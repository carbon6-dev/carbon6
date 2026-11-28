//! End to end: a real head and worker over loopback mTLS.

use std::path::Path;

use c6_api::WorkerStatus;
use c6_head::HeadConfig;
use c6_worker::{ConnState, Identity, Worker, conn, enroll};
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

async fn wait_for(rx: &mut watch::Receiver<ConnState>, pred: impl Fn(&ConnState) -> bool) -> ConnState {
    c6_testkit::within("timed out waiting for state", rx.wait_for(|s| pred(s))).await.unwrap().clone()
}

async fn status(head: &c6_head::Head, id: c6_core::WorkerId) -> WorkerStatus {
    let workers = c6_head::api::workers_snapshot(&head.state).await.unwrap();
    workers.iter().find(|w| w.id == id.0).expect("worker listed").status
}

#[tokio::test]
async fn enroll_attach_restart_revoke() {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let head_dir = tempfile::tempdir().unwrap();
    let worker_dir = tempfile::tempdir().unwrap();

    let listeners = crate::HeadListeners::new();
    let head = listeners.start(head_config(head_dir.path())).await;

    // Enroll with a one-time token.
    let enrollment = c6_head::api::new_enrollment(&head.state, Some("testbox")).await.unwrap();
    let identity = enroll::enroll(&enrollment.token).await.unwrap();
    assert_eq!(identity.meta.worker_name, "testbox");
    identity.save(worker_dir.path()).unwrap();
    let identity = Identity::load(worker_dir.path()).unwrap();
    let id = identity.meta.worker_id;
    let worker_state = worker_dir.path().join("state");

    let reuse = enroll::enroll(&enrollment.token).await;
    assert!(reuse.is_err(), "token must be single-use");

    // Attach.
    let (state_tx, mut state_rx) = watch::channel(ConnState::Connecting);
    let stop = CancellationToken::new();
    let worker = Worker::open(&worker_state, identity).await.unwrap();
    let worker = tokio::spawn(conn::run(worker, state_tx, stop.clone()));
    wait_for(&mut state_rx, |s| matches!(s, ConnState::Attached { .. })).await;
    assert_eq!(status(&head, id).await, WorkerStatus::Online);

    // Head restarts on the same port; the worker comes back by itself.
    head.shutdown().await.unwrap();
    wait_for(&mut state_rx, |s| matches!(s, ConnState::Disconnected { .. })).await;
    let head = listeners.start(head_config(head_dir.path())).await;
    wait_for(&mut state_rx, |s| matches!(s, ConnState::Attached { .. })).await;
    assert_eq!(status(&head, id).await, WorkerStatus::Online);

    // Revocation disconnects the worker and it stops retrying.
    assert!(head.state.store.revoke_worker(id, c6_core::now_ms()).await.unwrap());
    head.state.registry.kick(id);
    let result = c6_testkit::within("worker should stop", worker).await.unwrap();
    assert!(result.is_err(), "revoked worker must stop");
    assert_eq!(status(&head, id).await, WorkerStatus::Revoked);

    head.shutdown().await.unwrap();
}

#[tokio::test]
async fn control_messages_travel_on_their_own_connection() {
    let head_dir = tempfile::tempdir().unwrap();
    let worker_dir = tempfile::tempdir().unwrap();
    let listeners = crate::HeadListeners::new();
    let head = listeners.start(head_config(head_dir.path())).await;
    let enrollment = c6_head::api::new_enrollment(&head.state, Some("controlbox")).await.unwrap();
    enroll::enroll(&enrollment.token).await.unwrap().save(worker_dir.path()).unwrap();
    let identity = Identity::load(worker_dir.path()).unwrap();
    let id = identity.meta.worker_id;
    let (state_tx, mut state_rx) = watch::channel(ConnState::Connecting);
    let stop = CancellationToken::new();
    let worker = Worker::open(&worker_dir.path().join("state"), identity).await.unwrap();
    let run = tokio::spawn(conn::run(worker.clone(), state_tx, stop.clone()));
    wait_for(&mut state_rx, |s| matches!(s, ConnState::Attached { .. })).await;

    // After Welcome the worker opens a second connection for control
    // (docs/control-plane.md §3); the head binds the attach's control lane to it.
    c6_testkit::eventually("the worker's control connection", async || head.state.registry.control_connected(id).then_some(())).await;
    // Pings and pongs now cross it: the head keeps hearing from the worker.
    let before = head.state.registry.get(id).unwrap().last_seen;
    c6_testkit::eventually("a heartbeat over the control connection", async || {
        (head.state.registry.get(id)?.last_seen > before).then_some(())
    })
    .await;
    // A head call answered on the control plane round-trips.
    let status = worker.link.call("update.status", serde_json::json!({"state": "idle"})).await;
    assert!(status.is_ok() || status.as_ref().is_err_and(|e| !e.to_string().contains("no answer")), "{status:?}");

    stop.cancel();
    c6_testkit::within("the worker to stop", run).await.unwrap().unwrap();
    head.shutdown().await.unwrap();
}

#[tokio::test]
async fn wrong_ca_fingerprint_is_rejected() {
    let head_dir = tempfile::tempdir().unwrap();
    let head = c6_head::start(head_config(head_dir.path())).await.unwrap();
    let enrollment = c6_head::api::new_enrollment(&head.state, None).await.unwrap();

    let mut token = c6_core::enrollment::EnrollmentToken::decode(&enrollment.token).unwrap();
    token.ca_sha256 = "00".repeat(32);
    let err = enroll::enroll(&token.encode()).await.err().expect("must fail");
    assert!(format!("{err:#}").contains("pinned"), "{err:#}");

    head.shutdown().await.unwrap();
}
