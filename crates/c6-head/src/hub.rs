//! gRPC services on the worker port: `Enrollment` and `WorkerHub`.

use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use c6_core::{WorkerId, now_ms, protocol_compatible};
use c6_proto::{
    EnrollRequest, EnrollResponse, EventAck, HeadMsg, Hello, Pong, PtyFrame, Welcome, WorkerMsg, enrollment_server::Enrollment, head_msg,
    pty_frame, worker_hub_server::WorkerHub, worker_msg,
};
use futures::Stream;
use prost::Message as _;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status, Streaming};
use tracing::{info, warn};

use crate::registry::HeadTx;
use crate::store::NewWorker;
use crate::{HeadState, sessions};

/// How long a worker may stay silent before the head drops it. Workers ping
/// every 10s.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// What this head's worker link supports (docs/control-plane.md).
const LINK_CAPABILITIES: &[&str] = &[
    c6_proto::INCOGNITO_CAPABILITY,
    c6_proto::CONTROL_PLANE_CAPABILITY,
    c6_proto::DATA_PLANE_CAPABILITY,
    c6_proto::LAZY_SPECS_CAPABILITY,
    c6_proto::LIVENESS_DELTA_CAPABILITY,
];

fn has(capabilities: &[String], capability: &str) -> bool {
    capabilities.iter().any(|c| c == capability)
}

pub(crate) fn sqlite_busy(error: &anyhow::Error) -> bool {
    error.downcast_ref::<sqlx::Error>().is_some_and(|e| {
        // Extended result codes such as SQLITE_BUSY_SNAPSHOT have the same
        // low byte. Do not retry SQLITE_LOCKED or other database failures.
        e.as_database_error().and_then(|e| e.code()).and_then(|code| code.parse::<u32>().ok()).is_some_and(|code| code & 0xff == 5)
    })
}

/// Only use on reads, single statements, or atomic transactions whose error
/// is returned before any other effects. Never time out a running attempt:
/// dropping its future does not necessarily stop a SQLx SQLite worker.
pub(crate) async fn retry_sqlite_busy<T, F>(mut run: impl FnMut() -> F) -> anyhow::Result<T>
where
    F: Future<Output = anyhow::Result<T>> + Send,
{
    let start = Instant::now();
    for delay_ms in [25, 75] {
        match run().await {
            // SQLite already has a busy handler. Don't stack another full
            // busy timeout after a statement waited on persistent contention.
            Err(e) if sqlite_busy(&e) && start.elapsed() < Duration::from_secs(1) => {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            result => {
                #[cfg(test)]
                if let Err(error) = &result
                    && sqlite_busy(error)
                {
                    eprintln!("SQLite BUSY retry guard exhausted after {:?}: {error:#}", start.elapsed());
                }
                return result;
            }
        }
    }
    run().await
}

pub struct EnrollmentSvc(pub Arc<HeadState>);

#[tonic::async_trait]
impl Enrollment for EnrollmentSvc {
    async fn enroll(&self, req: Request<EnrollRequest>) -> Result<Response<EnrollResponse>, Status> {
        let req = req.into_inner();
        let st = &self.0;
        let now = now_ms();
        let secret_hash = c6_core::sha256_hex(req.secret.as_bytes());

        let Some(requested_name) = st.store.consume_enrollment(&secret_hash, now).await.map_err(internal)? else {
            return Err(Status::permission_denied("invalid, used or expired enrollment token"));
        };

        let id = WorkerId::new();
        let issued = st.pki.issue_worker_cert(&req.csr_pem, id).map_err(|e| Status::invalid_argument(e.to_string()))?;
        let name = requested_name.filter(|n| !n.is_empty()).unwrap_or_else(|| req.hostname.clone());
        let worker = NewWorker {
            id,
            name: &name,
            hostname: &req.hostname,
            os: &req.os,
            arch: &req.arch,
            version: &req.version,
            cert_serial: &issued.serial_hex,
        };
        st.store.insert_worker(&worker, &secret_hash, now).await.map_err(internal)?;
        st.registry.bump();
        info!(worker = %id, %name, hostname = %req.hostname, "worker enrolled");

        Ok(Response::new(EnrollResponse {
            worker_id: id.to_string(),
            worker_name: name,
            cert_pem: issued.cert_pem,
            ca_pem: st.pki.ca_cert_pem().to_owned(),
        }))
    }
}

pub struct HubSvc(pub Arc<HeadState>);

type HeadStream = Pin<Box<dyn Stream<Item = Result<HeadMsg, Status>> + Send>>;

type PtyStream = Pin<Box<dyn Stream<Item = Result<PtyFrame, Status>> + Send>>;

#[tonic::async_trait]
impl WorkerHub for HubSvc {
    type AttachStream = HeadStream;
    type ControlStream = HeadStream;
    type PtyStream = PtyStream;

    /// A worker's control connection (docs/control-plane.md §3): it carries
    /// the attach's control lane, and its messages go to the attach's reader.
    async fn control(&self, req: Request<Streaming<WorkerMsg>>) -> Result<Response<HeadStream>, Status> {
        use futures::StreamExt;
        let st = self.0.clone();
        let certs = req.peer_certs().ok_or_else(|| Status::unauthenticated("client certificate required"))?;
        let (worker_id, _) = certs
            .first()
            .and_then(|c| crate::pki::worker_identity(c))
            .ok_or_else(|| Status::unauthenticated("certificate has no worker identity"))?;
        let mut inbound = req.into_inner();
        let token = match tokio::time::timeout(HELLO_TIMEOUT, inbound.message()).await {
            Ok(Ok(Some(WorkerMsg { msg: Some(worker_msg::Msg::ControlOpen(open)) }))) => open.token,
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(Status::deadline_exceeded("no ControlOpen")),
            _ => return Err(Status::invalid_argument("first message must be ControlOpen")),
        };
        let offer = st.registry.claim_control(&token, worker_id, HELLO_TIMEOUT).await.ok_or_else(|| Status::not_found("no such attach"))?;
        let done = CancellationToken::new();
        if let Some(previous) = offer.current.lock().unwrap().replace(done.clone()) {
            previous.cancel();
        }
        let stream = offer.rx.clone().control_stream(offer.rx.bind_control());
        let reader = done.clone();
        tokio::spawn(async move {
            let mut deadline = tokio::time::Instant::now() + IDLE_TIMEOUT;
            loop {
                tokio::select! {
                    _ = offer.cancel.cancelled() => break,
                    _ = reader.cancelled() => break,
                    _ = tokio::time::sleep_until(deadline) => {
                        warn!(worker = %worker_id, "control connection silent; control goes back over the attach");
                        break;
                    }
                    m = inbound.message() => match m {
                        Ok(Some(msg)) => {
                            deadline = tokio::time::Instant::now() + IDLE_TIMEOUT;
                            if offer.inbox.send(msg).is_err() {
                                break;
                            }
                        }
                        _ => break,
                    },
                }
            }
            reader.cancel();
        });
        Ok(Response::new(Box::pin(stream.take_until(done.cancelled_owned()))))
    }

    /// A worker answering a terminal attach: hand the stream to the waiting
    /// browser connection identified by the attach token.
    async fn pty(&self, req: Request<Streaming<PtyFrame>>) -> Result<Response<PtyStream>, Status> {
        let certs = req.peer_certs().ok_or_else(|| Status::unauthenticated("client certificate required"))?;
        let (worker_id, _) = certs
            .first()
            .and_then(|c| crate::pki::worker_identity(c))
            .ok_or_else(|| Status::unauthenticated("certificate has no worker identity"))?;
        let mut inbound = req.into_inner();
        let open = match inbound.message().await? {
            Some(PtyFrame { frame: Some(pty_frame::Frame::Open(o)) }) => o,
            _ => return Err(Status::invalid_argument("first frame must be Open")),
        };
        let waiter = self.0.terminals.take(&open.attach_token, worker_id).ok_or_else(|| Status::not_found("no such attach"))?;
        let (tx, rx) = mpsc::channel(256);
        waiter.send((inbound, tx)).map_err(|_| Status::cancelled("viewer went away"))?;
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn attach(&self, req: Request<Streaming<WorkerMsg>>) -> Result<Response<HeadStream>, Status> {
        let st = self.0.clone();

        // Identity comes from the verified client certificate only.
        let certs = req.peer_certs().ok_or_else(|| Status::unauthenticated("client certificate required"))?;
        let (worker_id, serial) = certs
            .first()
            .and_then(|c| crate::pki::worker_identity(c))
            .ok_or_else(|| Status::unauthenticated("certificate has no worker identity"))?;
        let row = retry_sqlite_busy(|| st.store.worker(worker_id))
            .await
            .map_err(attach_error)?
            .ok_or_else(|| Status::permission_denied("unknown worker"))?;
        if row.revoked_at.is_some() || !crate::pki::same_serial(&row.cert_serial, &serial) {
            return Err(Status::permission_denied("worker revoked"));
        }

        let mut inbound = req.into_inner();
        let hello = match tokio::time::timeout(HELLO_TIMEOUT, inbound.message()).await {
            Ok(Ok(Some(WorkerMsg { msg: Some(worker_msg::Msg::Hello(h)) }))) => h,
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(Status::deadline_exceeded("no Hello")),
            _ => return Err(Status::invalid_argument("first message must be Hello")),
        };
        if !protocol_compatible(hello.protocol_version) {
            return Err(Status::failed_precondition(format!(
                "protocol version {} not supported (head speaks {})",
                hello.protocol_version,
                c6_core::PROTOCOL_VERSION
            )));
        }
        let Hello { hostname, os, arch, version, .. } = &hello;
        // A node's role is what it says the first time, then fixed: a
        // worker cannot later claim to be the memex, or the reverse.
        let says = if hello.capabilities.iter().any(|c| c == "memex") { "memex" } else { "worker" };
        let role = if row.role.is_empty() {
            retry_sqlite_busy(|| st.store.set_worker_role(worker_id, says)).await.map_err(attach_error)?;
            says.to_owned()
        } else if row.role != says {
            return Err(Status::failed_precondition(format!(
                "this node was enrolled as a {}; enroll the {says} with a new token",
                row.role
            )));
        } else {
            row.role.clone()
        };
        // The knowledge graph is the head's own now (docs/knowledge.md).
        if role == "memex" {
            return Err(Status::failed_precondition(
                "the memex is part of the head now: stop c6m (the head moves its data in when it upgrades)",
            ));
        }
        retry_sqlite_busy(|| st.store.worker_attached(worker_id, hostname, os, arch, version, now_ms())).await.map_err(attach_error)?;

        let acks = retry_sqlite_busy(|| st.store.session_positions_for_epochs(worker_id, &hello.sessions)).await.map_err(attach_error)?;
        let (tx, rx) = crate::registry::HeadTx::new();
        let control = hello.capabilities.iter().any(|c| c == c6_proto::CONTROL_PLANE_CAPABILITY);
        let control_token = if control { uuid::Uuid::new_v4().to_string() } else { String::new() };
        let disk_warning = st.machines.config.disk_warning_thresholds();
        let welcome = Welcome {
            protocol_version: c6_core::PROTOCOL_VERSION,
            head_version: c6_core::build().into(),
            worker_id: worker_id.to_string(),
            worker_name: row.name.clone(),
            acks,
            machine_sample_secs: Some(st.machines.config.sample_secs.max(1)),
            machine_disk_hold_percent: Some(st.machines.config.disk_hold_percent),
            machine_disk_warn_percent: Some(disk_warning.percent),
            machine_disk_warn_bytes: Some(disk_warning.bytes),
            session_spec_refresh: hello.capabilities.iter().any(|c| c == c6_proto::SESSION_SPEC_REFRESH_CAPABILITY),
            control_token: control_token.clone(),
            capabilities: LINK_CAPABILITIES.iter().map(|c| (*c).to_owned()).collect(),
            config_rev: st.registry.config_rev(),
            ..Default::default()
        };
        let _ = tx.push(Ok(head(head_msg::Msg::Welcome(welcome))));
        let (control_tx, control_inbox) = mpsc::unbounded_channel();
        let control_rx = rx.clone();

        tokio::spawn(async move {
            // Capture the old routes before the newly attached worker can
            // accept any creates. They cannot be in the earlier Hello.
            let private_before_attach = st.store.incognito.rows();
            let guard = st.registry.attach(worker_id, now_ms(), tx.clone(), hello.capabilities.clone(), &role).await;
            crate::incognito::reconcile_worker_from(&st, worker_id, &hello.incognito_sessions, private_before_attach).await;
            if control {
                let offer = crate::registry::ControlOffer {
                    worker_id,
                    rx: control_rx,
                    inbox: control_tx,
                    cancel: guard.cancel.clone(),
                    current: Arc::default(),
                };
                st.registry.offer_control(control_token.clone(), offer);
            } else {
                drop((control_rx, control_tx));
            }
            if role == "memex" {
                st.memex_feed.wake();
            }
            info!(worker = %worker_id, name = %row.name, version = %hello.version, "worker attached");
            if hello.uplink_episode_ms > 0 {
                let alert = crate::journal_watchdog::Alert::Uplink(hello.uplink_episode_ms, hello.uplink_stalled_seconds);
                crate::journal_watchdog::notify(&st, worker_id, vec![alert]).await;
            }
            // A lazy worker's sessions pull settings when they next run.
            if !has(&hello.capabilities, c6_proto::LAZY_SPECS_CAPABILITY) {
                let settings = st.clone();
                tokio::spawn(async move {
                    if let Err(e) = crate::sessions::refresh_notice_limits(&settings, Some(worker_id)).await {
                        tracing::warn!(worker = %worker_id, "refreshing session settings after reconnect: {e:#}");
                    }
                });
            }
            let reason = serve_worker(&st, &guard, &mut inbound, control_inbox, &tx, &hello).await;
            st.registry.withdraw_control(&control_token);
            st.store.touch_worker(worker_id, now_ms()).await.ok();
            info!(worker = %worker_id, %reason, "worker detached");
        });

        Ok(Response::new(Box::pin(rx.into_stream())))
    }
}

async fn serve_worker(
    st: &Arc<HeadState>,
    guard: &crate::registry::ConnGuard<'_>,
    inbound: &mut Streaming<WorkerMsg>,
    mut control_inbox: mpsc::UnboundedReceiver<WorkerMsg>,
    tx: &HeadTx,
    hello: &Hello,
) -> String {
    let worker_id = guard.worker_id;
    // Unbounded: the reader must never wait for the ordered lane, or pings
    // and credential requests behind an upload go unread. The worker sends
    // each unacknowledged batch once per connection, which bounds it.
    let (work, pending) = mpsc::unbounded_channel();
    // Liveness is applied by its own task, newest report first, so a busy
    // liveness lock never stalls this reader either.
    let (liveness, mut reports) = tokio::sync::watch::channel(None::<c6_proto::SessionLivenessReport>);
    {
        let (st, conn_id, stop) = (st.clone(), guard.conn_id, guard.cancel.child_token());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    changed = reports.changed() => if changed.is_err() { break },
                }
                let report = reports.borrow_and_update().clone();
                if let Some(report) = report {
                    crate::liveness::report(&st, worker_id, conn_id, report).await;
                }
            }
            crate::liveness::forget_connection(&st, worker_id, conn_id).await;
        });
    }
    // Streamed text has its own lane: it is shown as it comes and is never
    // stored, so it must not wait behind storing events and their effects.
    let (streamed, mut deltas) = mpsc::unbounded_channel::<c6_proto::EphemeralEvent>();
    {
        let (st, stop) = (st.clone(), guard.cancel.child_token());
        tokio::spawn(async move {
            let mut owners = sessions::Owners::default();
            loop {
                let ev = tokio::select! {
                    _ = stop.cancelled() => break,
                    ev = deltas.recv() => match ev { Some(ev) => ev, None => break },
                };
                sessions::on_ephemeral(&st, worker_id, ev, &mut owners).await;
            }
        });
    }
    let stop = guard.cancel.child_token();
    let _stop = stop.clone().drop_guard();
    let mut lane = tokio::spawn(ordered_work(
        st.clone(),
        worker_id,
        tx.clone(),
        hello.clone(),
        guard.deliver.clone(),
        guard.journal.clone(),
        stop,
        pending,
    ));
    // Credentials authorize durable session rows, not uploaded events. Never
    // put them behind reconnect's spec refresh/command replay or event effects
    // (which can themselves wait for a worker RPC). Replies belong to this
    // stream, not whichever connection the registry happens to hold later.
    let mut credentials = tokio::task::JoinSet::new();
    // The data plane (docs/control-plane.md §4): chunked, credit-controlled.
    let data_plane = has(&hello.capabilities, c6_proto::DATA_PLANE_CAPABILITY);
    let mut uplink_episode = hello.uplink_episode_ms;
    if data_plane {
        tx.set_chunking(Some(c6_link::CHUNK_BYTES));
        tx.set_window(Some(c6_link::Window::new().bytes()));
    }
    let mut window = c6_link::Window::new();
    let mut reassembler = c6_link::Reassembler::new(4 * crate::MAX_WORKER_MESSAGE);
    let mut received = 0u64;
    let mut liveness_book = LivenessBook::default();
    let mut deadline = tokio::time::Instant::now() + IDLE_TIMEOUT;
    loop {
        let (msg, data) = tokio::select! {
            _ = guard.cancel.cancelled() => {
                let _ = tx.push(Err(Status::aborted("connection replaced or revoked")));
                return "cancelled".into();
            }
            _ = tokio::time::sleep_until(deadline) => return "idle timeout".into(),
            _ = tx.closed() => return "response stream closed".into(),
            r = &mut lane => return ordered_work_ended(tx, r),
            r = credentials.join_next(), if !credentials.is_empty() => {
                if let Some(Err(e)) = r {
                    warn!(worker = %worker_id, "credential task failed: {e:#}");
                    return "credential task failed; reconnect to retry".into();
                }
                continue;
            }
            r = inbound.message() => (r, true),
            // The control connection's messages, when the worker has one.
            Some(m) = control_inbox.recv() => (Ok(Some(m)), false),
        };
        deadline = tokio::time::Instant::now() + IDLE_TIMEOUT;
        let (m, len) = match msg {
            Err(e) => return format!("stream error: {}", e.message()),
            Ok(None) => return "closed by worker".into(),
            Ok(Some(WorkerMsg { msg: None })) => continue, // unknown message from a newer worker
            Ok(Some(wm)) => {
                // Only data counts toward credit: control can share this
                // stream while no control connection is bound.
                let len = if c6_link::Message::class(&wm) == c6_link::Class::Control { 0 } else { wm.encoded_len() as u64 };
                (wm.msg.expect("matched above"), len)
            }
        };
        if data && data_plane && len > 0 {
            // Credit for what the worker sent on the data stream (§4.3).
            received += len;
            let _ = tx.push_coalesced("credit", Ok(head(head_msg::Msg::Credit(c6_proto::DataCredit { received_bytes: received }))));
        }
        let m = match m {
            worker_msg::Msg::Chunk(chunk) => match reassembler.push(chunk) {
                Ok(None) => continue,
                Ok(Some(bytes)) => match WorkerMsg::decode(bytes.as_slice()) {
                    Ok(WorkerMsg { msg: Some(m) }) => m,
                    Ok(WorkerMsg { msg: None }) => continue,
                    Err(e) => return format!("a chunked message did not decode: {e}"),
                },
                Err(e) => return e.to_string(),
            },
            m => m,
        };
        match m {
            worker_msg::Msg::Ping(p) => {
                let mut want_full = false;
                if let Some(report) = p.liveness {
                    match liveness_book.apply(report) {
                        Some(full) => {
                            liveness.send_replace(Some(full));
                        }
                        None => want_full = true,
                    }
                }
                let rtt = (p.last_rtt_us > 0).then_some(p.last_rtt_us);
                if let Some(us) = rtt {
                    window.rtt(Duration::from_micros(us.into()));
                }
                let mut alerts = st.registry.heartbeat(worker_id, guard.conn_id, now_ms(), rtt, p.journal_health);
                if p.uplink_recovered_episode_ms > 0 && p.uplink_recovered_episode_ms == uplink_episode {
                    uplink_episode = 0;
                    alerts.push(crate::journal_watchdog::Alert::Recovered(p.uplink_recovered_episode_ms));
                }
                // The control lane: ahead of every queued session message.
                let _ = tx.push(Ok(head(head_msg::Msg::Pong(Pong { nonce: p.nonce, want_full_liveness: want_full }))));
                if !alerts.is_empty() {
                    let st = st.clone();
                    tokio::spawn(async move { crate::journal_watchdog::notify(&st, worker_id, alerts).await });
                }
            }
            worker_msg::Msg::Hello(_) => warn!(worker = %worker_id, "duplicate Hello ignored"),
            worker_msg::Msg::ControlOpen(_) => warn!(worker = %worker_id, "ControlOpen on the attach stream ignored"),
            worker_msg::Msg::Chunk(_) => warn!(worker = %worker_id, "a chunk inside a chunked message ignored"),
            worker_msg::Msg::Credit(credit) => {
                tx.acknowledge(credit.received_bytes);
                window.acked(std::time::Instant::now(), credit.received_bytes);
                tx.set_window(Some(window.bytes()));
            }
            worker_msg::Msg::SpecPull(pull) => {
                let (st, tx, capabilities) = (st.clone(), tx.clone(), hello.capabilities.clone());
                tokio::spawn(async move {
                    let reply = sessions::spec_reply(&st, worker_id, &capabilities, pull).await;
                    let _ = tx.send(Ok(head(head_msg::Msg::SpecReply(reply)))).await;
                });
            }
            worker_msg::Msg::CredentialRequest(req) => {
                tracing::debug!(worker = %worker_id, session = %req.session_id, request_id = req.request_id,
                    connection = %req.connection_id, "credential request received on control lane");
                // Bound independent tasks. Closing the stream makes every
                // unanswered request retryable instead of silently dropping it.
                if credentials.len() >= 64 {
                    let _ = tx.push(Err(Status::unavailable("credential lane busy; reconnect to retry")));
                    return "credential lane busy".into();
                }
                let (st, tx) = (st.clone(), tx.clone());
                credentials.spawn(async move {
                    let grant = sessions::credential(&st, worker_id, req).await;
                    let _ = tx.send(Ok(head(head_msg::Msg::Credential(grant)))).await;
                });
            }
            worker_msg::Msg::RpcResponse(resp) => guard.rpc_response(resp),
            worker_msg::Msg::MachineSample(sample) => {
                // Observations never enter the durable-event lane or wait for
                // SQLite/queue capacity. Ignore malformed or oversized frames.
                if sample.sample_json.len() <= crate::machines::MAX_SAMPLE_BYTES
                    && let Ok(sample) = serde_json::from_slice::<c6_api::machines::MachineSample>(&sample.sample_json)
                {
                    st.machines.record(worker_id.to_string(), sample);
                }
            }
            worker_msg::Msg::HeadCall(call) => {
                // Off the read loop: a relayed call waits on another node.
                let st = st.clone();
                tokio::spawn(async move {
                    let control = c6_proto::is_control_call(&call.method);
                    let params = serde_json::from_slice(&call.params_json).unwrap_or(serde_json::Value::Null);
                    let reply = match crate::fabric::handle(&st, worker_id, &call.method, params).await {
                        Ok(v) => c6_proto::HeadCallReply {
                            id: call.id,
                            result_json: serde_json::to_vec(&v).unwrap_or_default(),
                            error: String::new(),
                        },
                        Err(e) => c6_proto::HeadCallReply { id: call.id, result_json: Vec::new(), error: format!("{e:#}") },
                    };
                    st.registry.reply(worker_id, reply, control).await;
                });
            }
            worker_msg::Msg::Ephemeral(ev) => {
                let _ = streamed.send(ev);
            }
            m => {
                // Keep messages which may depend on earlier durable events in
                // order, without ever waiting here.
                if work.send(m).is_err() {
                    return ordered_work_ended(tx, lane.await);
                }
            }
        }
    }
}

/// A connection's liveness picture, built from full reports and deltas
/// (liveness_delta_v1, docs/control-plane.md §6.2).
#[derive(Default)]
struct LivenessBook {
    sessions: std::collections::BTreeMap<String, c6_proto::SessionLiveness>,
    seq: Option<u64>,
}

impl LivenessBook {
    /// The full report after applying `report`, or `None` when a delta
    /// builds on a report this head never saw (ask for a full one).
    fn apply(&mut self, report: c6_proto::SessionLivenessReport) -> Option<c6_proto::SessionLivenessReport> {
        if !report.delta {
            self.sessions = report.sessions.into_iter().map(|s| (s.session_id.clone(), s)).collect();
        } else if self.seq == Some(report.base) {
            for gone in &report.gone {
                self.sessions.remove(gone);
            }
            for s in report.sessions {
                self.sessions.insert(s.session_id.clone(), s);
            }
        } else {
            self.seq = None;
            return None;
        }
        self.seq = Some(report.seq);
        Some(c6_proto::SessionLivenessReport { sessions: self.sessions.values().cloned().collect(), ..Default::default() })
    }
}

fn ordered_work_ended(tx: &HeadTx, result: Result<Result<(), Status>, tokio::task::JoinError>) -> String {
    let err = match result {
        Ok(Ok(())) => return "ordered worker task closed".into(),
        Ok(Err(err)) => err,
        Err(err) => {
            warn!("ordered worker task: {err:#}");
            Status::internal("ordered worker task failed")
        }
    };
    let reason = err.message().to_owned();
    let _ = tx.push(Err(err));
    reason
}

#[allow(clippy::too_many_arguments)] // Connection-local ordered lane and its two independent wake signals.
async fn ordered_work(
    st: Arc<HeadState>,
    worker_id: WorkerId,
    tx: HeadTx,
    hello: Hello,
    deliver: Arc<tokio::sync::Notify>,
    mut journal: tokio::sync::watch::Receiver<crate::journal_watchdog::Pulse>,
    stop: CancellationToken,
    mut pending: mpsc::UnboundedReceiver<worker_msg::Msg>,
) -> Result<(), Status> {
    let Hello { capabilities, sessions: cursors, .. } = hello;
    // Still ordered before replay, but not before the control reader starts.
    refresh_attached_specs(&st, worker_id, &tx, &capabilities, &cursors).await.map_err(attach_error)?;
    // Highest command seq sent on this connection; a new connection starts
    // over, and the worker ignores commands it already applied.
    let mut delivered = 0;
    let mut replay = crate::journal_watchdog::Replay::default();
    let mut journal_paused = false;
    deliver.notify_one();
    let mut redeliver_at = None;
    // Delivery paused on a full outbox.
    let mut waiting_room = false;
    let mut deferred = None;
    loop {
        // Do not cancel an in-flight mutation on disconnect: it may already
        // have committed and still need to publish its post-commit effects.
        if stop.is_cancelled() {
            return Ok(());
        }
        let retry_at = redeliver_at.or_else(|| journal_paused.then(|| replay.legacy_retry_at(*journal.borrow())).flatten());
        let redeliver = async {
            match retry_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        let msg = tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            _ = tx.closed() => return Ok(()),
            change = journal.changed(), if journal_paused => {
                if change.is_err() { return Ok(()); }
                None
            },
            _ = redeliver => None,
            room = tx.room(DELIVERY_QUEUE), if waiting_room => {
                if room.is_err() { return Ok(()); }
                None
            },
            _ = deliver.notified() => None,
            msg = async { match deferred.take() { Some(m) => Some(m), None => pending.recv().await } } => match msg {
                Some(msg) => Some(msg),
                None => return Ok(()),
            },
        };
        if stop.is_cancelled() {
            return Ok(());
        }
        let mut dispatch = async || -> bool {
            redeliver_at = None;
            journal_paused = !replay.ready(*journal.borrow_and_update(), tokio::time::Instant::now());
            if journal_paused {
                return true;
            }
            let writable = || !journal.borrow().degraded;
            let result = async {
                // Replay only rejected rows; later pending commands may
                // already be running or queued on the worker.
                while let Some(seq) = replay.oldest() {
                    let mut cursor = seq - 1;
                    if !deliver_pending_while(&st, worker_id, &mut cursor, seq, &tx, &capabilities, writable).await? {
                        return Ok(false);
                    }
                    if cursor < seq {
                        // Journal degraded mid-scan; keep the retry.
                        return Ok(true);
                    }
                    replay.sent(seq);
                }
                deliver_pending_while(&st, worker_id, &mut delivered, i64::MAX, &tx, &capabilities, writable).await
            }
            .await;
            waiting_room = tx.stats().data_queued_bytes >= DELIVERY_QUEUE;
            match result {
                Ok(true) => {}
                Ok(false) => return false,
                Err(e) => {
                    warn!(worker = %worker_id, "delivering commands: {e:#}");
                    if e.is::<CommandDeliveryBusy>() {
                        // A failed read leaves the cursor on the last
                        // completed command. No new notification is needed.
                        redeliver_at = Some(tokio::time::Instant::now() + Duration::from_millis(250));
                    }
                }
            }
            // A newer pulse may have stopped the delivery scan. Do not
            // consume it here: a quick healthy update must also wake us.
            if journal.has_changed().unwrap_or(false) {
                journal_paused = true;
            }
            true
        };
        match msg {
            None => {
                if !dispatch().await {
                    return Ok(());
                }
            }
            Some(worker_msg::Msg::Events(mut batch)) => {
                let session_id = batch.session_id.clone();
                let ingest = async {
                    #[cfg(test)]
                    {
                        let gate = INGEST_GATES.lock().unwrap().remove(&worker_id);
                        if let Some((entered, release)) = gate {
                            let _ = entered.send(());
                            let _ = release.await;
                        }
                    }
                    // Live uploads may be singletons. Amortize transaction and
                    // observer costs over adjacent ready messages only. Never
                    // cross a rejection, ownership change or another session.
                    let mut bytes = batch.encoded_len();
                    while batch.events.len() < 1024 && bytes < 1024 * 1024 {
                        let Ok(next) = pending.try_recv() else { break };
                        match next {
                            worker_msg::Msg::Events(more)
                                if more.session_id == batch.session_id
                                    && more.ownership_epoch == batch.ownership_epoch
                                    && more.events.len() + batch.events.len() <= 1024
                                    && bytes + more.encoded_len() <= 1024 * 1024
                                    && batch
                                        .events
                                        .last()
                                        .and_then(|e| e.seq.checked_add(1))
                                        .is_some_and(|seq| more.events.first().is_some_and(|e| e.seq == seq)) =>
                            {
                                bytes += more.encoded_len();
                                batch.events.extend(more.events);
                            }
                            other => {
                                deferred = Some(other);
                                break;
                            }
                        }
                    }
                    // `ingest` propagates errors only before the durable commit;
                    // publication, notifications, and triggers run only afterward.
                    retry_sqlite_busy(|| ingest_batch(&st, worker_id, &batch, &tx)).await
                };
                // Keep a single delivery cursor and journal fence, but poll
                // them even while a commit or post-commit hook is blocked.
                // Never cancel an in-flight ingest on stream closure.
                tokio::pin!(ingest);
                let result = loop {
                    tokio::select! {
                        result = &mut ingest => break result,
                        _ = deliver.notified(), if !stop.is_cancelled() => {
                            // Either side may need a DB connection or writer
                            // held by the other. Keep polling both to completion.
                            let delivery = dispatch();
                            tokio::pin!(delivery);
                            tokio::select! {
                                result = &mut ingest => { delivery.await; break result; }
                                open = &mut delivery => if !open { break ingest.await; },
                            }
                        }
                    }
                };
                match result {
                    Ok(_) => {}
                    Err(e) => {
                        warn!(worker = %worker_id, session = %session_id, "storing events: {e:#}");
                        // The worker sends each batch once per connection. If
                        // we can't persist it here, continuing would leave a
                        // gap that blocks even otherwise healthy later batches.
                        return Err(if sqlite_busy(&e) {
                            Status::unavailable("head database busy; reconnect to resume event upload")
                        } else {
                            Status::internal("could not store events; reconnect to resume event upload")
                        });
                    }
                }
            }
            Some(worker_msg::Msg::Ephemeral(ev)) => sessions::on_ephemeral(&st, worker_id, ev, &mut sessions::Owners::default()).await,
            Some(worker_msg::Msg::ClaudeAuth(report)) => sessions::on_claude_auth(&st, worker_id, report).await,
            Some(worker_msg::Msg::Rejected(r)) => {
                if crate::journal_watchdog::recoverable(&r.reason) && !st.store.is_incognito(&r.session_id) {
                    let pulse = *journal.borrow();
                    let seq = retry_sqlite_busy(|| st.store.pending_rejected_seq(worker_id, &r)).await.map_err(attach_error)?;
                    if let Some(seq) = seq.filter(|seq| *seq <= delivered) {
                        replay.defer(seq, pulse, tokio::time::Instant::now());
                        journal_paused = true;
                    }
                    continue;
                }
                // Rejection can enqueue a Restore and fire triggers. Do not
                // replay the handler, which is not one atomic operation.
                if let Err(e) = sessions::on_rejected(&st, worker_id, r).await {
                    warn!(worker = %worker_id, "recording rejection: {e:#}");
                }
            }
            Some(_) => unreachable!("control messages are handled by the stream reader"),
        }
    }
}

async fn ingest_batch(
    st: &HeadState,
    worker_id: WorkerId,
    batch: &c6_proto::SessionEventBatch,
    tx: &HeadTx,
) -> anyhow::Result<Option<u64>> {
    #[cfg(test)]
    if let Some(error) = INGEST_FAILURES.lock().unwrap().remove(&worker_id) {
        return Err(error.into());
    }
    sessions::ingest_worker(st, worker_id, batch.clone(), |seq| {
        let ack = EventAck { session_id: batch.session_id.clone(), seq, ownership_epoch: batch.ownership_epoch };
        let _ = tx.push(Ok(head(head_msg::Msg::Ack(ack))));
    })
    .await
}

#[cfg(test)]
static INGEST_FAILURES: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<WorkerId, sqlx::Error>>> =
    std::sync::LazyLock::new(Default::default);

#[cfg(test)]
type IngestGate = (tokio::sync::oneshot::Sender<()>, tokio::sync::oneshot::Receiver<()>);

#[cfg(test)]
static INGEST_GATES: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<WorkerId, IngestGate>>> =
    std::sync::LazyLock::new(Default::default);

#[derive(Debug, thiserror::Error)]
#[error("reading pending commands: {0}")]
struct CommandDeliveryBusy(#[source] anyhow::Error);

fn command_read_error(e: anyhow::Error) -> anyhow::Error {
    if sqlite_busy(&e) { CommandDeliveryBusy(e).into() } else { e }
}

async fn refresh_attached_specs(
    st: &HeadState,
    worker_id: WorkerId,
    tx: &HeadTx,
    capabilities: &[String],
    cursors: &[c6_proto::SessionCursor],
) -> anyhow::Result<()> {
    // A lazy worker asks per session, before each needs it (§5.3).
    if !capabilities.iter().any(|c| c == c6_proto::SESSION_SPEC_REFRESH_CAPABILITY) || has(capabilities, c6_proto::LAZY_SPECS_CAPABILITY) {
        return Ok(());
    }
    let rows: Vec<crate::store::SessionRow> = sqlx::query_as(concat!(
        "SELECT s.* FROM sessions s WHERE s.worker_id = ? AND s.archived = 0 AND s.observed = 0 AND ",
        sessions::background_session_sql!(),
    ))
    .bind(worker_id.to_string())
    .fetch_all(&st.store.pool)
    .await?;
    let installed: std::collections::HashSet<_> = cursors.iter().map(|c| (c.session_id.as_str(), c.ownership_epoch)).collect();
    for row in rows {
        // A pending Create or a lost cache is not installed on the worker yet.
        // Its Create/Restore receives current settings in deliver_pending.
        if installed.contains(&(row.id.as_str(), row.ownership_epoch as u64))
            && st.store.session_routable(&row.id, worker_id, row.ownership_epoch).await?
            && let Some(mut refresh) = sessions::refresh_spec(st, &row).await?
        {
            sessions::prepare_worker_subagents(capabilities, &mut refresh)?;
            if tx.send(Ok(head(head_msg::Msg::Command(refresh)))).await.is_err() {
                break;
            }
        }
    }
    // The worker holds startup recovery until all snapshots ahead of this
    // marker have passed through its serial command queue. Welcome alone
    // must not release turns which were recovered before connecting.
    let ready = c6_proto::SessionCommand {
        kind: Some(c6_proto::session_command::Kind::SpecsReady(c6_proto::SessionSpecsReady {})),
        ..Default::default()
    };
    let _ = tx.send(Ok(head(head_msg::Msg::Command(ready)))).await;
    Ok(())
}

/// Sends pending commands newer than `delivered`, in order. Ok(false) if the
/// stream closed.
#[cfg(test)]
async fn deliver_pending(
    st: &HeadState,
    worker_id: WorkerId,
    delivered: &mut i64,
    tx: &HeadTx,
    capabilities: &[String],
) -> anyhow::Result<bool> {
    deliver_pending_while(st, worker_id, delivered, i64::MAX, tx, capabilities, || true).await
}

/// Queued command bytes after which delivery pauses until the link takes
/// them. A restore carries a whole log; a backlog of them must not be read
/// all at once.
const DELIVERY_QUEUE: usize = 16 * 1024 * 1024;

async fn deliver_pending_while(
    st: &HeadState,
    worker_id: WorkerId,
    delivered: &mut i64,
    through_seq: i64,
    tx: &HeadTx,
    capabilities: &[String],
    writable: impl Fn() -> bool,
) -> anyhow::Result<bool> {
    while *delivered < through_seq && writable() {
        // This task also ingests the worker's events: never wait here for
        // the link to drain. ordered_work resumes once there is room.
        if tx.stats().data_queued_bytes >= DELIVERY_QUEUE {
            return Ok(true);
        }
        let rows =
            st.store.pending_commands_through(worker_id, *delivered, through_seq, DELIVERY_QUEUE).await.map_err(command_read_error)?;
        if rows.is_empty() {
            if through_seq != i64::MAX {
                // The exact retry row was already acked or no longer routable.
                *delivered = through_seq;
            }
            return Ok(true);
        }
        for row in rows {
            if !writable() {
                return Ok(true);
            }
            let mut cmd = c6_proto::decode_stored_command(&row.data)?;
            cmd.ownership_epoch = row.ownership_epoch as u64;
            if cmd.ownership_epoch != 0 && !capabilities.iter().any(|c| c == c6_proto::SESSION_MOVE_CAPABILITY) {
                // A downgraded worker ignores the epoch field. Leave the
                // command pending for a capable connection to replay.
                *delivered = row.seq;
                continue;
            }
            // Recheck after selecting this page. A command already sent is
            // still subject to the worker's durable freeze/epoch fence.
            if !st.store.session_routable(&cmd.session_id, worker_id, row.ownership_epoch).await.map_err(command_read_error)? {
                *delivered = row.seq;
                continue;
            }
            // Durable inputs (including remote notices) all pass this lane.
            // Rebuild settings at delivery, not enqueue time, so an idle
            // session's next turn sees edits made while it was waiting.
            // A lazy worker checks before the turn these start; Create and
            // Restore still carry a whole, current spec.
            let lazy = has(capabilities, c6_proto::LAZY_SPECS_CAPABILITY);
            let mut refresh = None;
            if capabilities.iter().any(|c| c == c6_proto::SESSION_SPEC_REFRESH_CAPABILITY)
                && match cmd.kind {
                    Some(
                        c6_proto::session_command::Kind::Create(_)
                        | c6_proto::session_command::Kind::Restore(_)
                        | c6_proto::session_command::Kind::RefreshSpec(_),
                    ) => true,
                    Some(
                        c6_proto::session_command::Kind::Input(_)
                        | c6_proto::session_command::Kind::DelegationEnded(_)
                        | c6_proto::session_command::Kind::ReleaseNotices(_),
                    ) => !lazy,
                    _ => false,
                }
                && let Some(session) = st.store.session(&cmd.session_id).await.map_err(command_read_error)?
                && let Some(fresh) = sessions::refresh_spec(st, &session).await.map_err(command_read_error)?
            {
                match (&mut cmd.kind, &fresh.kind) {
                    (
                        Some(c6_proto::session_command::Kind::RefreshSpec(spec)),
                        Some(c6_proto::session_command::Kind::RefreshSpec(settings)),
                    ) => {
                        // Role-model edits queue a refresh even for a lazy
                        // worker. Don't deliver a superseded snapshot after
                        // a pull already received newer settings.
                        spec.clone_from(settings);
                    }
                    (Some(c6_proto::session_command::Kind::Create(spec)), Some(c6_proto::session_command::Kind::RefreshSpec(settings))) => {
                        spec.apply_derived(settings);
                    }
                    (
                        Some(c6_proto::session_command::Kind::Restore(restore)),
                        Some(c6_proto::session_command::Kind::RefreshSpec(settings)),
                    ) => {
                        if let Some(spec) = &mut restore.spec {
                            spec.apply_derived(settings);
                        }
                    }
                    _ => refresh = Some(fresh),
                }
            }
            // Use this stream's Hello, not a replacement in the registry.
            let compatibility = match sessions::prepare_worker_subagents(capabilities, &mut cmd) {
                Ok(()) if matches!(cmd.kind, Some(c6_proto::session_command::Kind::Input(_))) => {
                    sessions::check_worker_subagent_input(st, capabilities, &cmd.session_id).await.map_err(command_read_error)
                }
                result => result,
            };
            if let Err(error) = compatibility {
                // A transient store failure or malformed saved spec is not
                // a capability refusal: leave it pending for recovery.
                if error.downcast_ref::<crate::UserError>().is_none() {
                    return Err(error);
                }
                sessions::on_rejected(
                    st,
                    worker_id,
                    c6_proto::CommandRejected {
                        command_id: cmd.command_id,
                        session_id: cmd.session_id,
                        reason: error.to_string(),
                        ownership_epoch: cmd.ownership_epoch,
                    },
                )
                .await?;
                *delivered = row.seq;
                // Rejecting Create also retires its queued inputs. Reload
                // rather than sending those from this now-stale batch.
                break;
            }
            if let Some(c6_proto::session_command::Kind::Input(input)) = &mut cmd.kind {
                // Use this connection's Hello, not a replacement connection's
                // capabilities while the previous delivery task is exiting.
                sessions::prepare_worker_input(capabilities, input);
            }
            if !writable() {
                return Ok(true);
            }
            if let Some(mut refresh) = refresh {
                sessions::prepare_worker_subagents(capabilities, &mut refresh)?;
                if tx.send(Ok(head(head_msg::Msg::Command(refresh)))).await.is_err() {
                    return Ok(false);
                }
            }
            if tx.send(Ok(head(head_msg::Msg::Command(cmd)))).await.is_err() {
                return Ok(false);
            }
            *delivered = row.seq;
        }
    }
    Ok(true)
}

fn head(msg: head_msg::Msg) -> HeadMsg {
    HeadMsg { msg: Some(msg) }
}

fn internal(e: anyhow::Error) -> Status {
    warn!("internal error: {e:#}");
    Status::internal("internal error")
}

fn attach_error(e: anyhow::Error) -> Status {
    if sqlite_busy(&e) {
        warn!("attaching worker: {e:#}");
        return Status::unavailable("head database busy; retry attach");
    }
    internal(e)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live(id: &str, state: i32) -> c6_proto::SessionLiveness {
        c6_proto::SessionLiveness { session_id: id.into(), actor_state: state, ..Default::default() }
    }

    #[test]
    fn liveness_deltas_rebuild_the_full_picture_and_a_gap_asks_for_everything() {
        let mut book = LivenessBook::default();
        let full = |sessions, seq| c6_proto::SessionLivenessReport { sessions, seq, ..Default::default() };
        let delta = |sessions, gone: Vec<&str>, base, seq| c6_proto::SessionLivenessReport {
            sessions,
            gone: gone.into_iter().map(Into::into).collect(),
            delta: true,
            base,
            seq,
        };
        let ids = |r: c6_proto::SessionLivenessReport| r.sessions.into_iter().map(|s| (s.session_id, s.actor_state)).collect::<Vec<_>>();
        assert_eq!(ids(book.apply(full(vec![live("a", 1), live("b", 1)], 1)).unwrap()), [("a".into(), 1), ("b".into(), 1)]);
        assert_eq!(ids(book.apply(delta(vec![live("b", 2), live("c", 1)], vec!["a"], 1, 2)).unwrap()), [("b".into(), 2), ("c".into(), 1)]);
        assert!(book.apply(delta(vec![live("d", 1)], vec![], 7, 8)).is_none(), "a delta on a report never seen asks for a full one");
        assert!(book.apply(delta(vec![], vec![], 8, 9)).is_none(), "and keeps asking until it comes");
        assert_eq!(ids(book.apply(full(vec![live("d", 1)], 10)).unwrap()), [("d".into(), 1)]);
    }
    use c6_proto::{UserInput, session_command};
    use prost::Message;

    #[derive(Clone, PartialEq, prost::Message)]
    struct ForkInput {
        #[prost(bool, tag = "16")]
        human_origin: bool,
    }

    #[tokio::test]
    async fn legacy_attach_refreshes_active_children_but_not_dormant_ones() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let worker = WorkerId::new();
        let cases = [("dormant", "idle"), ("running", "running"), ("waiting", "idle"), ("waiting-status", "waiting"), ("service", "idle")];
        for (id, status) in cases {
            sqlx::query(
                "INSERT INTO sessions (id, worker_id, title, cwd, connection_id, model, status, created_at, updated_at, last_seq, \
                 realm, parent_id, parent_call_id, root_id, end_reason) \
                 SELECT ?, ?, ?, cwd, 'api', model, ?, 1, 1, 2, realm, id, 'call', id, 'completed' FROM sessions WHERE id = 'session'",
            )
            .bind(id)
            .bind(worker.to_string())
            .bind(id)
            .bind(status)
            .execute(&st.store.pool)
            .await
            .unwrap();
        }
        sqlx::query("INSERT INTO remote_delegations (command_id, child_id, parent_id, call_id, created_at) VALUES ('wait', 'waiting', 'session', 'call', 0)")
            .execute(&st.store.pool).await.unwrap();
        sqlx::query("INSERT INTO running_tasks (session_id, task_id, counted) VALUES ('service', 'server', 0)")
            .execute(&st.store.pool)
            .await
            .unwrap();
        let cursors: Vec<_> =
            cases.iter().map(|(id, _)| c6_proto::SessionCursor { session_id: (*id).into(), seq: 2, ..Default::default() }).collect();
        let capabilities = vec![c6_proto::SESSION_SPEC_REFRESH_CAPABILITY.into()];
        let (tx, mut rx) = HeadTx::new();
        refresh_attached_specs(st, worker, &tx, &capabilities, &cursors).await.unwrap();
        let mut pushed = std::collections::BTreeSet::new();
        loop {
            let Some(head_msg::Msg::Command(cmd)) = rx.try_recv().unwrap().unwrap().msg else { panic!("expected command") };
            match cmd.kind {
                Some(session_command::Kind::RefreshSpec(_)) => assert!(pushed.insert(cmd.session_id)),
                Some(session_command::Kind::SpecsReady(_)) => break,
                _ => panic!("unexpected attach command"),
            }
        }
        assert_eq!(pushed, std::collections::BTreeSet::from(["running", "service", "waiting", "waiting-status"].map(String::from)));
        assert!(rx.try_recv().is_err());

        // Ack exchange and a targeted pull are different from unsolicited
        // settings fanout. Both continue to work for a dormant journal.
        assert_eq!(st.store.session_positions_for_epochs(worker, &cursors).await.unwrap().len(), cases.len());
        let pull = c6_proto::SpecPull { session_id: "dormant".into(), ..Default::default() };
        let reply = sessions::spec_reply(st, worker, &capabilities, pull).await;
        assert!(reply.error.is_empty(), "{}", reply.error);
        assert!(reply.refresh.is_some());
    }

    #[tokio::test]
    async fn worker_pong_precedes_writer_release_and_busy_batch_retries_on_same_stream() {
        use c6_proto::{Ping, SessionEvent, SessionEventBatch, UserMessage, session_event};
        use tonic::transport::{Certificate, ClientTlsConfig, Endpoint, Identity};

        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let worker = WorkerId::new();
        let key = rcgen::KeyPair::generate().unwrap();
        let csr = rcgen::CertificateParams::default().serialize_request(&key).unwrap().pem().unwrap();
        let cert = st.pki.issue_worker_cert(&csr, worker).unwrap();
        st.store
            .insert_worker(
                &NewWorker {
                    id: worker,
                    name: "stream test",
                    hostname: "localhost",
                    os: "",
                    arch: "",
                    version: "",
                    cert_serial: &cert.serial_hex,
                },
                "",
                now_ms(),
            )
            .await
            .unwrap();
        sqlx::query("UPDATE sessions SET worker_id = ? WHERE id = 'session'")
            .bind(worker.to_string())
            .execute(&st.store.pool)
            .await
            .unwrap();
        let channel = Endpoint::from_shared(format!("https://{}", head.worker_addrs[0]))
            .unwrap()
            .tls_config(
                ClientTlsConfig::new()
                    .domain_name("localhost")
                    .ca_certificate(Certificate::from_pem(st.pki.ca_cert_pem()))
                    .identity(Identity::from_pem(cert.cert_pem, key.serialize_pem())),
            )
            .unwrap()
            .connect()
            .await
            .unwrap();
        let (outbound, rx) = mpsc::channel(8);
        let send = |msg| outbound.send(WorkerMsg { msg: Some(msg) });
        send(worker_msg::Msg::Hello(Hello { protocol_version: c6_core::PROTOCOL_VERSION, ..Default::default() })).await.unwrap();
        let mut inbound =
            c6_proto::worker_hub_client::WorkerHubClient::new(channel).attach(ReceiverStream::new(rx)).await.unwrap().into_inner();
        assert!(matches!(inbound.message().await.unwrap().unwrap().msg, Some(head_msg::Msg::Welcome(_))));

        let mut live = st.hub.subscribe("session");
        // Force a single actual SQLite BUSY result without relying on a race
        // between the SQLite busy timeout and the writer's release. Other
        // production-pool operations still use their normal busy timeout.
        let opts = st.store.pool.connect_options().as_ref().clone().busy_timeout(Duration::ZERO);
        let probe = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect_with(opts).await.unwrap();
        let writer = st.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let busy = probe.begin_with("BEGIN IMMEDIATE").await.unwrap_err();
        assert_eq!(busy.as_database_error().and_then(|e| e.code()).as_deref(), Some("5"));
        assert!(INGEST_FAILURES.lock().unwrap().insert(worker, busy).is_none());
        // Prove control traffic while the ordered lane is occupied, without
        // racing its legitimate SQLite busy/reconnect deadline. Once control
        // replies arrive, release the writer and exercise the one real BUSY
        // result above through the production retry on this same stream.
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        assert!(INGEST_GATES.lock().unwrap().insert(worker, (entered, released)).is_none());
        for seq in 1..=2 {
            send(worker_msg::Msg::Events(SessionEventBatch {
                session_id: "session".into(),
                ownership_epoch: 0,
                events: vec![SessionEvent {
                    seq,
                    kind: Some(session_event::Kind::User(UserMessage { text: format!("event {seq}"), ..Default::default() })),
                    ..Default::default()
                }],
            }))
            .await
            .unwrap();
        }
        c6_testkit::within("the ordered event lane to reach its persistence gate", waiting).await.unwrap();
        send(worker_msg::Msg::Ping(Ping { nonce: 42, ..Default::default() })).await.unwrap();
        send(worker_msg::Msg::CredentialRequest(c6_proto::CredentialRequest {
            request_id: 123,
            session_id: "session".into(),
            connection_id: "api".into(),
            ..Default::default()
        }))
        .await
        .unwrap();
        let mut pong = false;
        let mut credential = false;
        c6_testkit::within("control replies while the ordered event writer is held", async {
            while !pong || !credential {
                match inbound.message().await.unwrap().unwrap().msg {
                    Some(head_msg::Msg::Pong(Pong { nonce: 42, .. })) => pong = true,
                    Some(head_msg::Msg::Credential(grant)) => {
                        assert_eq!(grant.request_id, 123);
                        assert!(grant.error.is_empty(), "{grant:?}");
                        credential = true;
                    }
                    other => panic!("unexpected reply before writer release: {other:?}"),
                }
            }
        })
        .await;
        writer.rollback().await.unwrap();
        // Turn state is stale and ingest is still gated. Ordinary input
        // must reach the wire without waiting for the next event ack.
        sqlx::query("UPDATE sessions SET status='running' WHERE id='session'").execute(&st.store.pool).await.unwrap();
        st.store
            .enqueue_command(&crate::store::NewCommand {
                id: "while-gated",
                session_id: "session",
                worker_id: worker,
                data: sessions::input_command(
                    "while-gated",
                    "session",
                    c6_proto::UserInput { text: "queued".into(), ..Default::default() },
                ),
                text: Some("queued"),
            })
            .await
            .unwrap();
        st.registry.deliver(worker);
        let command = c6_testkit::within("delivery before ingest resumes", inbound.message()).await.unwrap().unwrap();
        assert!(matches!(command.msg, Some(head_msg::Msg::Command(c)) if c.command_id == "while-gated"));
        release.send(()).unwrap();

        let mut through = 0;
        while through < 2 {
            let ack = c6_testkit::within("ack after the writer is released", inbound.message()).await.unwrap().unwrap();
            let Some(head_msg::Msg::Ack(ack)) = ack.msg else { panic!("expected cumulative ack") };
            assert!(ack.seq > through && ack.seq <= 2);
            through = ack.seq;
        }
        assert!(!INGEST_FAILURES.lock().unwrap().contains_key(&worker));
        // The live feed can also carry queue and other notifications; only
        // durable publications should appear exactly once, in upload order.
        let mut published = Vec::new();
        loop {
            match live.try_recv() {
                Ok(c6_api::StreamMsg::Event { event }) => published.push(event.seq),
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                Err(e) => panic!("lost live events: {e}"),
            }
        }
        assert_eq!(published, [1, 2]);
        assert_eq!(st.store.session_positions(worker, &["session".into()]).await.unwrap(), [("session".into(), 2)]);
        // Same pages as the worker uploader; no per-event ack exchange.
        for (start, end) in [(3, 1026), (1027, 2002)] {
            send(worker_msg::Msg::Events(SessionEventBatch {
                session_id: "session".into(),
                ownership_epoch: 0,
                events: (start..=end)
                    .map(|seq| SessionEvent {
                        seq,
                        kind: Some(session_event::Kind::InputDelivered(Default::default())),
                        ..Default::default()
                    })
                    .collect(),
            }))
            .await
            .unwrap();
        }
        for expected in [1026, 2002] {
            let ack = c6_testkit::within("backlog high water", inbound.message()).await.unwrap().unwrap();
            assert!(matches!(ack.msg, Some(head_msg::Msg::Ack(EventAck {seq,..})) if seq == expected));
        }
        drop(inbound);
        drop(outbound);
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn journal_rejection_replays_on_the_same_stream_only_after_fresh_healthy_heartbeat() {
        use c6_proto::{JournalHealth, Ping, SessionEvent, SessionEventBatch, UserMessage, session_event};
        use tonic::transport::{Certificate, ClientTlsConfig, Endpoint, Identity};

        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let worker = WorkerId::new();
        let key = rcgen::KeyPair::generate().unwrap();
        let csr = rcgen::CertificateParams::default().serialize_request(&key).unwrap().pem().unwrap();
        let cert = st.pki.issue_worker_cert(&csr, worker).unwrap();
        st.store
            .insert_worker(
                &NewWorker {
                    id: worker,
                    name: "journal replay fixture",
                    hostname: "localhost",
                    os: "",
                    arch: "",
                    version: "",
                    cert_serial: &cert.serial_hex,
                },
                "",
                now_ms(),
            )
            .await
            .unwrap();
        sqlx::query("UPDATE sessions SET worker_id = ?, connection_id = 'api' WHERE id = 'session'")
            .bind(worker.to_string())
            .execute(&st.store.pool)
            .await
            .unwrap();
        for id in ["retry-after-journal", "already-delivered"] {
            let cmd = c6_proto::SessionCommand {
                command_id: id.into(),
                session_id: "session".into(),
                kind: Some(if id == "retry-after-journal" {
                    session_command::Kind::DelegationEnded(Default::default())
                } else {
                    session_command::Kind::Input(Default::default())
                }),
                ..Default::default()
            };
            st.store
                .enqueue_command(&crate::store::NewCommand {
                    id,
                    session_id: "session",
                    worker_id: worker,
                    data: cmd.encode_to_vec(),
                    text: None,
                })
                .await
                .unwrap();
        }
        let channel = Endpoint::from_shared(format!("https://{}", head.worker_addrs[0]))
            .unwrap()
            .tls_config(
                ClientTlsConfig::new()
                    .domain_name("localhost")
                    .ca_certificate(Certificate::from_pem(st.pki.ca_cert_pem()))
                    .identity(Identity::from_pem(cert.cert_pem, key.serialize_pem())),
            )
            .unwrap()
            .connect()
            .await
            .unwrap();
        let (outbound, rx) = mpsc::channel(8);
        let send = |msg| outbound.send(WorkerMsg { msg: Some(msg) });
        send(worker_msg::Msg::Hello(Hello { protocol_version: c6_core::PROTOCOL_VERSION, ..Default::default() })).await.unwrap();
        let mut inbound =
            c6_proto::worker_hub_client::WorkerHubClient::new(channel).attach(ReceiverStream::new(rx)).await.unwrap().into_inner();
        c6_testkit::within("initial ordered command delivery", async {
            let mut commands = Vec::new();
            while commands.len() < 2 {
                if let Some(head_msg::Msg::Command(cmd)) = inbound.message().await.unwrap().unwrap().msg
                    && !cmd.command_id.is_empty()
                {
                    commands.push(cmd.command_id);
                }
            }
            assert_eq!(commands, ["retry-after-journal", "already-delivered"]);
        })
        .await;

        // A healthy report before rejection is not recovery evidence. The
        // event ack is an ordered-lane fence after the rejection, not a sleep.
        for (seq, degraded) in [(1, false), (2, true)] {
            send(worker_msg::Msg::Ping(Ping {
                nonce: seq,
                journal_health: Some(JournalHealth { degraded_since_ms: degraded.then_some(10), ..Default::default() }),
                ..Default::default()
            }))
            .await
            .unwrap();
            c6_testkit::within("the health heartbeat pong", async {
                loop {
                    match inbound.message().await.unwrap().unwrap().msg {
                        Some(head_msg::Msg::Pong(pong)) if pong.nonce == seq => break,
                        Some(head_msg::Msg::Command(cmd)) if cmd.command_id.is_empty() => {}
                        other => panic!("unexpected command before recovery: {other:?}"),
                    }
                }
            })
            .await;
            if seq == 1 {
                send(worker_msg::Msg::Rejected(c6_proto::CommandRejected {
                    command_id: "retry-after-journal".into(),
                    session_id: "session".into(),
                    reason: "could not record subagent report: starting append of seq 3 to session: worker journal unavailable: acquiring durable pool for append_owned".into(),
                    ..Default::default()
                }))
                .await
                .unwrap();
            }
            send(worker_msg::Msg::Events(SessionEventBatch {
                session_id: "session".into(),
                events: vec![SessionEvent {
                    seq,
                    kind: Some(session_event::Kind::User(UserMessage { text: "ordered fence".into(), ..Default::default() })),
                    ..Default::default()
                }],
                ..Default::default()
            }))
            .await
            .unwrap();
            let ack = c6_testkit::within("the rejection/degraded ordered-lane fence", inbound.message()).await.unwrap().unwrap();
            assert!(matches!(ack.msg, Some(head_msg::Msg::Ack(EventAck { seq: actual, .. })) if actual == seq));
            assert_eq!(st.store.pending_commands(worker, 0).await.unwrap().len(), 2, "journal rejection must not retire input");
        }
        send(worker_msg::Msg::Ping(Ping { nonce: 3, journal_health: Some(JournalHealth::default()), ..Default::default() })).await.unwrap();
        c6_testkit::within("same-stream replay after a fresh healthy heartbeat", async {
            let (mut pong, mut replayed) = (false, false);
            while !pong || !replayed {
                match inbound.message().await.unwrap().unwrap().msg {
                    Some(head_msg::Msg::Pong(p)) if p.nonce == 3 => pong = true,
                    Some(head_msg::Msg::Command(cmd)) if cmd.command_id.is_empty() => {}
                    Some(head_msg::Msg::Command(cmd)) => {
                        assert!(!replayed, "only one retry");
                        assert_eq!(cmd.command_id, "retry-after-journal", "do not resend later delivered inputs");
                        replayed = true;
                    }
                    other => panic!("unexpected recovery reply: {other:?}"),
                }
            }
        })
        .await;
        assert!(st.registry.journal_health(worker, None).unwrap().degraded_since_ms.is_none());
        drop(inbound);
        drop(outbound);
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn delivery_pauses_on_a_full_outbox_instead_of_waiting_for_the_link() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let worker = WorkerId::new();
        sqlx::query("UPDATE sessions SET worker_id = ? WHERE id = 'session'")
            .bind(worker.to_string())
            .execute(&st.store.pool)
            .await
            .unwrap();
        // Restores carry whole logs: two of them fill the outbox.
        for id in ["first", "second", "third"] {
            let cmd = c6_proto::SessionCommand {
                command_id: id.into(),
                session_id: "session".into(),
                kind: Some(session_command::Kind::Restore(c6_proto::Restore {
                    spec: Some(c6_proto::CreateSession { memories_json: "x".repeat(DELIVERY_QUEUE * 9 / 16), ..Default::default() }),
                    events: Vec::new(),
                })),
                ..Default::default()
            };
            st.store
                .enqueue_command(&crate::store::NewCommand {
                    id,
                    session_id: "session",
                    worker_id: worker,
                    data: cmd.encode_to_vec(),
                    text: None,
                })
                .await
                .unwrap();
        }
        // One session's flow has no limit of its own here, so only the
        // outbox's total can stop delivery.
        let (tx, rx) = HeadTx::with_flow_limit(usize::MAX);
        let mut delivered = 0;
        // Nothing reads the link; this must return, not wait for it.
        let open = c6_testkit::within("delivery on a full outbox", deliver_pending(st, worker, &mut delivered, &tx, &[])).await;
        assert!(open.unwrap());
        let ids = |rx: &c6_link::Receiver<Result<HeadMsg, Status>>| {
            std::iter::from_fn(|| rx.try_next())
                .filter_map(|m| match m.ok()?.msg? {
                    head_msg::Msg::Command(c) => Some(c.command_id),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&rx), ["first", "second"], "the third waits for room");
        assert!(deliver_pending(st, worker, &mut delivered, &tx, &[]).await.unwrap());
        assert_eq!(ids(&rx), ["third"], "and goes once there is room, from where it left off");
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn journal_retry_only_sends_the_matching_pending_command() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let worker = WorkerId::new();
        sqlx::query("UPDATE sessions SET worker_id = ? WHERE id = 'session'")
            .bind(worker.to_string())
            .execute(&st.store.pool)
            .await
            .unwrap();
        for id in ["journal-retry", "already-sent"] {
            let cmd = c6_proto::SessionCommand {
                command_id: id.into(),
                session_id: "session".into(),
                kind: Some(session_command::Kind::Input(Default::default())),
                ..Default::default()
            };
            st.store
                .enqueue_command(&crate::store::NewCommand {
                    id,
                    session_id: "session",
                    worker_id: worker,
                    data: cmd.encode_to_vec(),
                    text: None,
                })
                .await
                .unwrap();
        }
        let rejection = c6_proto::CommandRejected {
            command_id: "journal-retry".into(),
            session_id: "session".into(),
            ownership_epoch: 1,
            reason: "worker journal unavailable: acquiring durable pool for insert".into(),
        };
        assert!(st.store.pending_rejected_seq(worker, &rejection).await.unwrap().is_none());
        let rejection = c6_proto::CommandRejected { ownership_epoch: 0, ..rejection };
        let seq = st.store.pending_rejected_seq(worker, &rejection).await.unwrap().unwrap();
        let (tx, mut rx) = HeadTx::new();
        let mut cursor = seq - 1;
        assert!(deliver_pending_while(st, worker, &mut cursor, seq, &tx, &[], || false).await.unwrap());
        assert_eq!(cursor, seq - 1);
        assert!(rx.try_recv().is_err());
        assert!(deliver_pending_while(st, worker, &mut cursor, seq, &tx, &[], || true).await.unwrap());
        assert_eq!(cursor, seq);
        loop {
            let Some(head_msg::Msg::Command(cmd)) = rx.try_recv().unwrap().unwrap().msg else { panic!("expected command") };
            if !cmd.command_id.is_empty() {
                assert_eq!(cmd.command_id, "journal-retry");
                break;
            }
        }
        assert!(rx.try_recv().is_err(), "later pending commands were already sent");
        assert_eq!(st.store.pending_commands(worker, 0).await.unwrap().len(), 2, "retry is not a terminal rejection");
    }

    #[tokio::test]
    async fn claude_code_subagent_choices_follow_the_receiving_hello_on_create_and_restore() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let choices = serde_json::json!([
            {"id": "api", "name": "API", "kind": "openai_compat"},
            {"id": "cc", "name": "Claude Code", "kind": "claude_code", "default_model": "opus"}
        ])
        .to_string();
        for capable in [false, true] {
            let worker = WorkerId::new();
            sqlx::query("UPDATE sessions SET worker_id = ? WHERE id = 'session'")
                .bind(worker.to_string())
                .execute(&st.store.pool)
                .await
                .unwrap();
            let mut capabilities = vec!["claude_code".into()];
            if capable {
                capabilities.push("claude_code_subagents_v1".into());
            }
            let (tx, mut rx) = crate::registry::HeadTx::new();
            // An unrelated/replacement capable worker is not evidence that
            // the receiving connection implements Claude Code subagents.
            let replacement = if capable { vec!["claude_code".into()] } else { vec!["claude_code_subagents_v1".into()] };
            let guard = st.registry.attach(worker, now_ms(), tx.clone(), replacement, "worker").await;
            let mut saved = Vec::new();
            for restore in [false, true] {
                let id = format!("choices-{capable}-{restore}");
                let spec = c6_proto::CreateSession { subagent_connections_json: choices.clone(), ..Default::default() };
                let kind = if restore {
                    session_command::Kind::Restore(c6_proto::Restore { spec: Some(spec), ..Default::default() })
                } else {
                    session_command::Kind::Create(spec)
                };
                let data =
                    c6_proto::SessionCommand { command_id: id.clone(), session_id: "session".into(), kind: Some(kind), ownership_epoch: 0 }
                        .encode_to_vec();
                saved.push(data.clone());
                st.store
                    .enqueue_command(&crate::store::NewCommand { id: &id, session_id: "session", worker_id: worker, data, text: None })
                    .await
                    .unwrap();
            }
            let mut delivered = 0;
            assert!(deliver_pending(st, worker, &mut delivered, &tx, &capabilities).await.unwrap());
            for _ in 0..2 {
                let message = rx.recv().await.unwrap().unwrap();
                let Some(head_msg::Msg::Command(command)) = message.msg else { panic!("session command") };
                let spec = match command.kind.unwrap() {
                    session_command::Kind::Create(spec) => spec,
                    session_command::Kind::Restore(restore) => restore.spec.unwrap(),
                    _ => panic!("create or restore"),
                };
                let choices: Vec<c6_api::SubagentConnection> = serde_json::from_str(&spec.subagent_connections_json).unwrap();
                assert_eq!(choices.iter().any(|c| c.kind == "claude_code"), capable);
                assert!(choices.iter().any(|c| c.kind == "openai_compat"));
            }
            assert!(rx.try_recv().is_err());
            let stored: Vec<_> = st.store.pending_commands(worker, 0).await.unwrap().into_iter().map(|c| c.data).collect();
            assert_eq!(stored, saved, "wire filtering must leave the durable choices intact for a later worker");
            drop(guard);
        }
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn an_old_worker_never_receives_an_unsupported_saved_target_or_its_following_inputs() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let worker = WorkerId::new();
        sqlx::query("UPDATE sessions SET worker_id = ?, connection_id = 'api', subagent_connection_id = 'cc', subagent_model = 'opus' WHERE id = 'session'")
            .bind(worker.to_string())
            .execute(&st.store.pool)
            .await
            .unwrap();
        let target = c6_proto::ModelSpec {
            connection_id: "cc".into(),
            connection_kind: "claude_code".into(),
            model: "opus".into(),
            ..Default::default()
        };
        for (id, kind, text) in [
            (
                "restore",
                session_command::Kind::Restore(c6_proto::Restore {
                    spec: Some(c6_proto::CreateSession { subagent_target: Some(target.clone()), ..Default::default() }),
                    ..Default::default()
                }),
                None,
            ),
            ("set", session_command::Kind::SetSubagentModel(c6_proto::SetSubagentModel { model: Some(target.clone()) }), None),
            ("input", session_command::Kind::Input(UserInput { text: "continue".into(), ..Default::default() }), Some("continue")),
        ] {
            let data =
                c6_proto::SessionCommand { command_id: id.into(), session_id: "session".into(), kind: Some(kind), ownership_epoch: 0 }
                    .encode_to_vec();
            st.store.enqueue_command(&crate::store::NewCommand { id, session_id: "session", worker_id: worker, data, text }).await.unwrap();
        }
        let (tx, mut rx) = crate::registry::HeadTx::new();
        let mut delivered = 0;
        assert!(deliver_pending(st, worker, &mut delivered, &tx, &["claude_code".into()]).await.unwrap());
        assert!(rx.try_recv().is_err(), "neither the target nor a later input may run in the wrong runtime");
        let rejected: Vec<(String, String)> = sqlx::query_as("SELECT state, error FROM commands WHERE worker_id = ? ORDER BY seq")
            .bind(worker.to_string())
            .fetch_all(&st.store.pool)
            .await
            .unwrap();
        assert_eq!(rejected.len(), 3);
        assert!(rejected.iter().all(|(state, error)| state == "rejected" && error.contains("claude_code_subagents_v1")));
        let row = st.store.session("session").await.unwrap().unwrap();
        assert_eq!((row.subagent_connection_id.as_str(), row.subagent_model.as_str()), ("cc", "opus"));

        // Reconnecting an upgraded worker can use that unchanged target.
        let command = c6_proto::SessionCommand {
            command_id: "upgraded".into(),
            session_id: "session".into(),
            ownership_epoch: 0,
            kind: Some(session_command::Kind::Create(c6_proto::CreateSession {
                subagent_target: Some(target.clone()),
                ..Default::default()
            })),
        };
        st.store
            .enqueue_command(&crate::store::NewCommand {
                id: "upgraded",
                session_id: "session",
                worker_id: worker,
                data: command.encode_to_vec(),
                text: None,
            })
            .await
            .unwrap();
        assert!(deliver_pending(st, worker, &mut delivered, &tx, &["claude_code_subagents_v1".into()]).await.unwrap());
        let Some(head_msg::Msg::Command(received)) = rx.recv().await.unwrap().unwrap().msg else { panic!("create") };
        assert_eq!(received, command);

        // Rejecting Create must also suppress inputs already fetched in
        // that delivery batch, without overwriting its saved target.
        let mut unsupported = command.clone();
        unsupported.command_id = "unsupported-create".into();
        let original = unsupported.encode_to_vec();
        st.store
            .enqueue_command(&crate::store::NewCommand {
                id: "unsupported-create",
                session_id: "session",
                worker_id: worker,
                data: original.clone(),
                text: None,
            })
            .await
            .unwrap();
        let input = c6_proto::SessionCommand {
            command_id: "after-create".into(),
            session_id: "session".into(),
            ownership_epoch: 0,
            kind: Some(session_command::Kind::Input(UserInput { text: "do not run".into(), ..Default::default() })),
        };
        st.store
            .enqueue_command(&crate::store::NewCommand {
                id: "after-create",
                session_id: "session",
                worker_id: worker,
                data: input.encode_to_vec(),
                text: Some("do not run"),
            })
            .await
            .unwrap();
        assert!(deliver_pending(st, worker, &mut delivered, &tx, &["claude_code".into()]).await.unwrap());
        assert!(rx.try_recv().is_err());
        let row = st.store.session("session").await.unwrap().unwrap();
        assert_eq!(row.status, "failed");
        assert!(row.error.unwrap().contains("claude_code_subagents_v1"));
        assert_eq!((row.subagent_connection_id.as_str(), row.subagent_model.as_str()), ("cc", "opus"));
        let stored: Vec<u8> =
            sqlx::query_scalar("SELECT data FROM commands WHERE id = 'unsupported-create'").fetch_one(&st.store.pool).await.unwrap();
        assert_eq!(stored, original);
        assert!(st.store.pending_commands(worker, delivered).await.unwrap().is_empty());
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn stored_legacy_and_enriched_inputs_deliver_with_only_the_target_connections_prompt_capability() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        for capable in [false, true] {
            let worker = WorkerId::new();
            sqlx::query("UPDATE sessions SET worker_id = ? WHERE id = 'session'")
                .bind(worker.to_string())
                .execute(&st.store.pool)
                .await
                .unwrap();
            let mut capabilities = vec!["queue_ops".into(), "send_now".into()];
            if capable {
                capabilities.push("user_input_prompt_v1".into());
            }
            for legacy in [true, false] {
                let id = format!("{capable}-{legacy}");
                let input = UserInput {
                    text: "original [@Plan](c6:doc:d1)".into(),
                    human_origin: true,
                    prompt: if legacy { String::new() } else { "original text plus enriched document".into() },
                    task_card_origin: c6_proto::TaskCardOrigin::Answer as i32,
                    ..Default::default()
                };
                let data = if legacy {
                    crate::store::tests::legacy_input_command(&id, "session", input)
                } else {
                    c6_proto::SessionCommand {
                        command_id: id.clone(),
                        session_id: "session".into(),
                        kind: Some(session_command::Kind::Input(input)),
                        ownership_epoch: 0,
                    }
                    .encode_to_vec()
                };
                st.store
                    .enqueue_command(&crate::store::NewCommand {
                        id: &id,
                        session_id: "session",
                        worker_id: worker,
                        data,
                        text: Some("original"),
                    })
                    .await
                    .unwrap();
            }
            let (tx, mut rx) = crate::registry::HeadTx::new();
            // A replacing connection must not cause a prompt to be sent to
            // the old connection whose own Hello did not advertise it.
            let guard = st.registry.attach(worker, now_ms(), tx.clone(), vec!["user_input_prompt_v1".into()], "worker").await;
            let mut delivered = 0;
            assert!(deliver_pending(st, worker, &mut delivered, &tx, &capabilities).await.unwrap());
            for legacy in [true, false] {
                let message = rx.recv().await.unwrap().unwrap();
                let Some(head_msg::Msg::Command(command)) = message.msg else { panic!("input command") };
                assert_eq!(command.command_id, format!("{capable}-{legacy}"));
                let Some(session_command::Kind::Input(input)) = command.kind else { panic!("input") };
                assert_eq!(input.text, "original [@Plan](c6:doc:d1)");
                assert!(input.human_origin);
                assert_eq!(input.task_card_origin, c6_proto::TaskCardOrigin::Answer as i32);
                assert_eq!(!input.prompt.is_empty(), capable && !legacy);
                if !capable {
                    ForkInput::decode(input.encode_to_vec().as_slice()).expect("old worker must not receive a string tag 16");
                }
                let stored = st.store.pending_input(&format!("{capable}-{legacy}")).await.unwrap().unwrap().2;
                let Some(session_command::Kind::Input(saved)) = c6_proto::decode_stored_command(&stored).unwrap().kind else {
                    panic!("saved input")
                };
                assert_eq!(!saved.prompt.is_empty(), !legacy, "wire downgrade must not erase saved enrichment");
            }
            assert!(rx.try_recv().is_err());
            drop(guard);
        }
        head.shutdown().await.unwrap();
    }
}
