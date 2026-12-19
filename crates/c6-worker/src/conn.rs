//! The worker's connection to the head: attach, heartbeat, event upload,
//! command delivery, reconnect.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use c6_api::machines::DiskWarningThresholds;
use c6_proto::{
    CommandRejected, HeadMsg, Hello, Ping, RpcResponse, SessionEvent, SessionEventBatch, WorkerMsg, head_msg, session_command,
    worker_hub_client::WorkerHubClient, worker_msg,
};
use prost::Message;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use tonic::Code;
use tonic::transport::Endpoint;
use tracing::{info, warn};

use crate::Worker;
use crate::journal::Journal;
use crate::link::WorkerTx;

const PING_INTERVAL: Duration = Duration::from_secs(10);
/// No message from the head for this long means the connection is dead.
const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// The whole connection, TLS included: `connect_timeout` covers only TCP,
/// and a listener that accepts but never answers (a proxy whose backend is
/// down, a head mid-restart) would otherwise hold a reconnect forever.
const CONNECT_DEADLINE: Duration = Duration::from_secs(30);
/// Data waiting this long for credit means the data connection is stuck.
const DATA_STALL: Duration = Duration::from_secs(60);
/// A control round trip slower than this is logged (docs/control-plane.md §7).
const CONTROL_RTT_WARNING: Duration = Duration::from_secs(2);
const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// A connection that lasted this long resets the backoff.
const STABLE_AFTER: Duration = Duration::from_secs(60);
/// Events per upload message.
const UPLOAD_BATCH: u32 = 1024;
/// Encoded bytes per upload message, including the `WorkerMsg` envelope.
/// Small enough that a batch never occupies the link for long; the outbox
/// interleaves sessions between batches (docs/control-plane.md §4).
const UPLOAD_BYTES: usize = 1024 * 1024;
/// What this worker's link supports (docs/control-plane.md).
const LINK_CAPABILITIES: &[&str] = &[
    c6_proto::CONTROL_PLANE_CAPABILITY,
    c6_proto::DATA_PLANE_CAPABILITY,
    c6_proto::LAZY_SPECS_CAPABILITY,
    c6_proto::LIVENESS_DELTA_CAPABILITY,
    c6_proto::OBLIGATIONS_EXACT_CAPABILITY,
    c6_proto::OBLIGATIONS_WAITS_CAPABILITY,
];
/// Largest message either way (a `Restore` carries a whole session log).
pub(crate) const MAX_MESSAGE: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnState {
    Connecting,
    Attached { worker_name: String, head_version: String },
    Disconnected { reason: String },
}

/// How often what kit runs left on the container runtime is looked for.
const SWEEP: Duration = Duration::from_secs(10 * 60);

/// Removes what this worker's kit runs left on the container runtime and
/// no run owns (c6_tools::kits::sweep): at start, then every few minutes.
fn sweep_kits(shutdown: CancellationToken) {
    tokio::spawn(async move {
        loop {
            if let Some(rt) = c6_tools::kits::runtime().await {
                let n = c6_tools::kits::sweep(&rt).await;
                if n > 0 {
                    info!(n, "removed what kit runs left on the container runtime");
                }
            }
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = tokio::time::sleep(SWEEP) => {}
            }
        }
    });
}

/// Why `attach_once` ended.
enum Ended {
    /// Retry with backoff.
    Retry(anyhow::Error),
    /// The head will not accept this worker until something changes (revoked,
    /// incompatible version). Stop.
    Fatal(anyhow::Error),
    Shutdown,
}

/// Keeps the worker attached to the head until `shutdown` or a fatal
/// rejection.
pub async fn run(worker: Arc<Worker>, state: watch::Sender<ConnState>, shutdown: CancellationToken) -> anyhow::Result<()> {
    // An update in progress counts this start (docs/updates.md).
    crate::update::on_start(&worker, &shutdown)?;
    // Sessions from Claude Code and Codex, when the head says this worker imports.
    crate::imports::spawn(worker.clone(), shutdown.clone());
    crate::codex_limits::spawn(worker.clone(), shutdown.clone());
    sweep_kits(shutdown.clone());
    let mut backoff = MIN_BACKOFF;
    let mut private_grace = None;
    let mut episode = None;
    loop {
        state.send_replace(ConnState::Connecting);
        let started = Instant::now();
        let ended = attach_once(&worker, &state, &shutdown, &mut private_grace, &mut episode).await;
        if !matches!(&ended, Ended::Retry(_)) {
            worker.link.stop_credentials();
            worker.sessions.close_all_incognito().await?;
        }
        worker.link.disconnected();
        let err = match ended {
            Ended::Shutdown => return Ok(()),
            Ended::Fatal(e) => {
                state.send_replace(ConnState::Disconnected { reason: format!("{e:#}") });
                return Err(e);
            }
            Ended::Retry(e) => e,
        };
        if private_grace.is_none() {
            let cancel = CancellationToken::new();
            private_grace = Some(cancel.clone());
            let sessions = worker.sessions.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = cancel.cancelled() => {},
                    _ = tokio::time::sleep(Duration::from_secs(60)) => {
                        if let Err(error) = sessions.close_all_incognito().await {
                            warn!(%error, "closing disconnected incognito sessions");
                        }
                    }
                }
            });
        }
        if started.elapsed() >= STABLE_AFTER {
            backoff = MIN_BACKOFF;
        }
        let delay = jitter(backoff);
        warn!(error = %format!("{err:#}"), retry_in = ?delay, "disconnected from head");
        state.send_replace(ConnState::Disconnected { reason: format!("{err:#}") });
        tokio::select! {
            _ = shutdown.cancelled() => return worker.sessions.close_all_incognito().await,
            _ = tokio::time::sleep(delay) => {}
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn attach_once(
    worker: &Arc<Worker>,
    state: &watch::Sender<ConnState>,
    shutdown: &CancellationToken,
    private_grace: &mut Option<CancellationToken>,
    episode: &mut Option<(i64, u64)>,
) -> Ended {
    let stall = std::env::var("C6_UPLINK_STALL_SECONDS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| (1..=86400).contains(n))
        .map(Duration::from_secs)
        .unwrap_or(DATA_STALL);
    let identity = &worker.identity;
    let endpoint = match Endpoint::from_shared(identity.meta.head_url.clone()).and_then(|e| e.tls_config(identity.tls_config())) {
        Ok(e) => e
            .connect_timeout(Duration::from_secs(10))
            .http2_keep_alive_interval(Duration::from_secs(20))
            .keep_alive_timeout(Duration::from_secs(10))
            .keep_alive_while_idle(true),
        Err(e) => return Ended::Fatal(anyhow::Error::new(e).context("invalid head URL")),
    };
    let channel = tokio::select! {
        _ = shutdown.cancelled() => return Ended::Shutdown,
        r = tokio::time::timeout(CONNECT_DEADLINE, endpoint.connect()) => match r {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => return Ended::Retry(anyhow::Error::new(e).context(format!("connecting to {}", identity.meta.head_url))),
            Err(_) => return Ended::Retry(anyhow::anyhow!("connecting to {}: no TLS session in {}s", identity.meta.head_url, CONNECT_DEADLINE.as_secs())),
        },
    };

    let (tx, rx) = WorkerTx::new();
    let control_rx = rx.clone();
    // It runs kit jobs for the head (docs/knowledge.md §6.2), unless told not to.
    let offers_kits = worker.runs_kit_jobs();
    let kits = offers_kits && c6_tools::kits::runtime().await.is_some();
    let mut capabilities = crate::capabilities(worker, crate::claude_code::find_claude().is_some(), kits);
    let mut browser = worker.sessions.browser_bridge.as_ref().map(|(bridge, _)| {
        let changes = bridge.subscribe();
        capabilities.extend(bridge.capabilities());
        changes
    });
    if cfg!(target_os = "linux") {
        for (bin, arg, capability) in [("bwrap", "--version", "bubblewrap"), ("socat", "-V", "socat")] {
            if crate::claude_code::runnable(bin.as_ref(), arg).await {
                capabilities.push(capability.into());
            }
        }
    }
    capabilities.push(c6_proto::SESSION_MOVE_CAPABILITY.into());
    capabilities.push(c6_proto::SESSION_MOVE_TARGET_CAPABILITY.into());
    capabilities.push("notice_settings_v1".into());
    capabilities.push(c6_proto::SESSION_SPEC_REFRESH_CAPABILITY.into());
    capabilities.push("memory_index_v1".into());
    // docs/control-plane.md: control connection, scheduled data, lazy configuration.
    for capability in LINK_CAPABILITIES {
        capabilities.push((*capability).into());
    }
    let degraded = worker.journal_health.lock().unwrap().as_ref().is_some_and(|health| health.degraded_since_ms.is_some());
    // Cursors optimize event replay; they are not needed to attach. In
    // particular a stalled worker needs the link to report why it is stuck.
    let sessions = if degraded {
        Vec::new()
    } else {
        match tokio::time::timeout(CONNECT_DEADLINE, worker.journal.session_cursors()).await {
            Ok(Ok(cursors)) => cursors,
            _ => {
                warn!("attaching without journal cursors; unacknowledged events will replay");
                Vec::new()
            }
        }
    };
    let hello = Hello {
        uplink_episode_ms: episode.unwrap_or_default().0,
        uplink_stalled_seconds: episode.unwrap_or_default().1,
        protocol_version: c6_core::PROTOCOL_VERSION,
        version: c6_core::build().into(),
        hostname: crate::hostname(),
        os: c6_core::host_os().into(),
        arch: c6_core::host_arch().into(),
        capabilities,
        incognito_sessions: worker.journal.incognito_ids(),
        sessions,
    };
    // Fence queued automatic work on reconnect too, not just Worker::open.
    // Active turns/native work continue; new dispatch waits for this attach.
    let spec_generation = worker.sessions.await_initial_specs();
    let _ = tx.push(WorkerMsg { msg: Some(worker_msg::Msg::Hello(hello)) });

    let client = WorkerHubClient::new(channel.clone()).max_decoding_message_size(MAX_MESSAGE).max_encoding_message_size(MAX_MESSAGE);
    let mut inbound = match client.clone().attach(rx.into_stream()).await {
        Ok(r) => r.into_inner(),
        Err(s) => return classify(s),
    };

    let (head_caps, control_token, config_rev) = match tokio::time::timeout(READ_TIMEOUT, inbound.message()).await {
        Ok(Ok(Some(HeadMsg { msg: Some(head_msg::Msg::Welcome(w)) }))) => {
            info!(worker = %w.worker_id, name = %w.worker_name, head = %w.head_version, "attached to head");
            worker.machine_sample_secs.store(w.machine_sample_secs.unwrap_or(0), std::sync::atomic::Ordering::Relaxed);
            // The head owns runtime warning thresholds. Older heads may omit either field.
            let warning = disk_warning_thresholds(&w);
            worker.machine_disk_warn_percent.store(warning.percent.to_bits(), std::sync::atomic::Ordering::Relaxed);
            worker.resource_guardian.lock().unwrap().configure_disk_warning(warning);
            worker.sessions.launch_pressure.configure_disk(w.machine_disk_hold_percent);
            if !w.session_spec_refresh {
                worker.sessions.specs_ready_for(spec_generation);
            }
            // One transaction for every session's position, before the
            // uploader reads what the head still lacks.
            let acks: Vec<_> = w.acks.iter().map(|a| (a.session_id.clone(), a.seq, a.ownership_epoch)).collect();
            if !matches!(tokio::time::timeout(CONNECT_DEADLINE, worker.journal.set_acked_batch(&acks)).await, Ok(Ok(_))) {
                warn!("could not record attach acknowledgments; unacknowledged events will replay");
            }
            state.send_replace(ConnState::Attached { worker_name: w.worker_name, head_version: w.head_version });
            (w.capabilities, w.control_token, w.config_rev)
        }
        Ok(Err(s)) => return classify(s),
        Err(_) => return Ended::Retry(anyhow::anyhow!("timed out waiting for Welcome")),
        _ => return Ended::Retry(anyhow::anyhow!("expected Welcome from head")),
    };

    if !head_caps.iter().any(|c| c == c6_proto::INCOGNITO_CAPABILITY)
        && let Err(error) = worker.sessions.close_all_incognito().await
    {
        return Ended::Retry(error.context("closing incognito sessions before attaching to an older head"));
    }
    if let Some(grace) = private_grace.take() {
        grace.cancel();
    }
    worker
        .link
        .obligations_exact
        .store(head_caps.iter().any(|c| c == c6_proto::OBLIGATIONS_EXACT_CAPABILITY), std::sync::atomic::Ordering::Relaxed);
    worker
        .link
        .obligations_waits
        .store(head_caps.iter().any(|c| c == c6_proto::OBLIGATIONS_WAITS_CAPABILITY), std::sync::atomic::Ordering::Relaxed);
    worker.link.connected(tx.clone());
    // After connecting: the sessions this wakes pull their configuration now.
    worker.sessions.configure_lazy(head_caps.iter().any(|c| c == c6_proto::LAZY_SPECS_CAPABILITY), config_rev);
    worker.set_channel(Some(channel));
    crate::update::attached(worker);
    let _clear_channel = ClearChannel(worker.clone());
    let uploads = CancellationToken::new();
    let _stop_uploads = uploads.clone().drop_guard();
    // A separate task so a slow uplink never stops us reading acks and commands.
    tokio::spawn(crate::machines::run(worker.clone(), tx.clone(), uploads.clone()));
    let requests = dispatch_rpcs(worker.clone(), tx.clone(), uploads.clone());
    // Commands are applied in order by their own task, so the read loop
    // keeps going while one waits on the head (e.g. for a credential, whose
    // reply arrives on this very stream). A head that sends no worker-wide
    // SpecsReady marker (lazy_specs_v1) lets each session's commands go on
    // their own, so one session's slow restore never holds up another's
    // input (docs/control-plane.md §4.2).
    let per_session = head_caps.iter().any(|c| c == c6_proto::LAZY_SPECS_CAPABILITY);
    let commands = dispatch_commands(worker.clone(), tx.clone(), uploads.clone(), spec_generation, per_session);
    // The control connection, when the head offers one.
    let (control_to_reader, mut from_control) = mpsc::unbounded_channel::<HeadMsg>();
    if !control_token.is_empty() && head_caps.iter().any(|c| c == c6_proto::CONTROL_PLANE_CAPABILITY) {
        tokio::spawn(control_loop(endpoint.clone(), control_token.clone(), control_rx, control_to_reader, uploads.clone()));
    } else {
        drop((control_rx, control_to_reader));
    }
    let data_plane = head_caps.iter().any(|c| c == c6_proto::DATA_PLANE_CAPABILITY);
    if data_plane {
        tx.set_chunking(Some(c6_link::CHUNK_BYTES));
        tx.set_window(Some(c6_link::Window::new().bytes()));
    }
    let mut window = c6_link::Window::new();
    // Install the byte window first. Drop aborts even a stuck journal query.
    let mut tasks = tokio::task::JoinSet::new();
    let (progress, mut observed) = watch::channel(tokio::time::Instant::now());
    let (acks, queue) = mpsc::unbounded_channel();
    tasks.spawn(record_acks(worker.journal.clone(), queue, progress.clone()));
    let fault = worker.overrides.lock().unwrap().stall_upload.take();
    tasks.spawn(upload(worker.journal.clone(), tx.clone(), progress, stall, fault));
    let mut recovered = 0;
    let mut reassembler = c6_link::Reassembler::new(4 * MAX_MESSAGE);
    let mut received = 0u64;
    let mut last_progress = Instant::now();
    let liveness_delta = head_caps.iter().any(|c| c == c6_proto::LIVENESS_DELTA_CAPABILITY);
    worker.sessions.liveness_full_next();

    let mut pings = tokio::time::interval(PING_INTERVAL);
    // Docker or Podman started after we attached: attach again, saying so.
    let mut look_for_kits = tokio::time::interval(Duration::from_secs(60));
    look_for_kits.tick().await;
    let mut nonce = 0u64;
    let mut in_flight: HashMap<u64, Instant> = HashMap::new();
    let mut last_rtt_us = 0u32;
    let mut deadline = tokio::time::Instant::now() + READ_TIMEOUT;

    loop {
        let last = *observed.borrow();
        let (msg, data) = tokio::select! {
            _ = async {
                match &mut browser {
                    Some(changes) => { let _ = changes.changed().await; }
                    None => std::future::pending::<()>().await,
                }
            } => return Ended::Retry(anyhow::anyhow!("browser connection changed: refresh capabilities")),
            result = tasks.join_next() => {
                episode.get_or_insert((c6_core::now_ms(), 0));
                return Ended::Retry(anyhow::anyhow!("event uploader or ack recorder stopped: {result:?}"));
            }
            Ok(()) = observed.changed() => {
                if let Some((id, _)) = episode.take() {
                    recovered = id;
                    pings.reset_immediately();
                }
                continue;
            }
            _ = tokio::time::sleep_until(last + stall) => {
                if *observed.borrow() != last { continue; }
                episode.get_or_insert((c6_core::now_ms(), stall.as_secs()));
                return Ended::Retry(anyhow::anyhow!("event uplink stalled for {}s; reconnecting", stall.as_secs()));
            }
            _ = shutdown.cancelled() => return Ended::Shutdown,
            _ = tokio::time::sleep_until(deadline) => return Ended::Retry(anyhow::anyhow!("head unresponsive")),
            _ = look_for_kits.tick(), if offers_kits && !kits => {
                if c6_tools::kits::runtime().await.is_some() {
                    return Ended::Retry(anyhow::anyhow!("a container runtime is here now: attaching again to say so"));
                }
                continue;
            }
            _ = pings.tick() => {
                worker.sessions.report_disk_pressure();
                nonce += 1;
                in_flight.insert(nonce, Instant::now());
                // Bound the map if pongs go missing.
                in_flight.retain(|n, _| nonce - n < 16);
                // Never block the read loop on a ping; the read deadline
                // catches a dead connection.
                let liveness = Some(worker.sessions.liveness_ping(liveness_delta));
                // The data-plane watchdog (§6.3): data waiting for credit
                // that never comes means the data connection is stuck.
                if data_plane {
                    if tx.stats().in_flight == 0 {
                        last_progress = Instant::now();
                    } else if last_progress.elapsed() > DATA_STALL {
                        episode.get_or_insert((c6_core::now_ms(), DATA_STALL.as_secs()));
                        return Ended::Retry(anyhow::anyhow!("data stream stalled: no credit from the head for {}s", DATA_STALL.as_secs()));
                    }
                }
                let journal_health = worker.journal_health.lock().unwrap().clone();
                let ping = Ping { nonce, last_rtt_us, liveness, journal_health, uplink_recovered_episode_ms: recovered };
                if tx.push(WorkerMsg { msg: Some(worker_msg::Msg::Ping(ping)) }).is_err() {
                    return Ended::Retry(anyhow::anyhow!("outbound stream closed"));
                }
                continue;
            }
            msg = inbound.message() => (msg, true),
            Some(m) = from_control.recv() => (Ok(Some(m)), false),
        };
        let (m, len) = match msg {
            Ok(Some(HeadMsg { msg: None })) => {
                deadline = tokio::time::Instant::now() + READ_TIMEOUT; // newer head
                continue;
            }
            Ok(Some(hm)) => {
                // Only data counts toward credit: control can share this
                // stream while no control connection is bound.
                let control = c6_link::head_msg_class(&hm) == c6_link::Class::Control;
                let len = if control { 0 } else { hm.encoded_len() as u64 };
                (hm.msg.expect("matched above"), len)
            }
            Ok(None) => return Ended::Retry(anyhow::anyhow!("head closed the connection")),
            Err(s) => return classify(s),
        };
        deadline = tokio::time::Instant::now() + READ_TIMEOUT;
        if data && data_plane && len > 0 {
            // Credit for what the head sent on the data stream (§4.3).
            received += len;
            let _ = tx.push_coalesced(
                "credit",
                WorkerMsg { msg: Some(worker_msg::Msg::Credit(c6_proto::DataCredit { received_bytes: received })) },
            );
        }
        let m = match m {
            head_msg::Msg::Chunk(chunk) => match reassembler.push(chunk) {
                Ok(None) => continue,
                Ok(Some(bytes)) => match HeadMsg::decode(bytes.as_slice()) {
                    Ok(HeadMsg { msg: Some(m) }) => m,
                    Ok(HeadMsg { msg: None }) => continue,
                    Err(e) => return Ended::Retry(anyhow::anyhow!("a chunked message from the head did not decode: {e}")),
                },
                Err(e) => return Ended::Retry(anyhow::Error::new(e)),
            },
            m => m,
        };
        match m {
            head_msg::Msg::RestartExpected(restart) => worker.link.expect_restart(restart.until_ms),
            head_msg::Msg::Pong(p) => {
                if let Some(sent) = in_flight.remove(&p.nonce) {
                    let rtt = sent.elapsed();
                    last_rtt_us = rtt.as_micros().min(u32::MAX as u128) as u32;
                    window.rtt(rtt);
                    if rtt > CONTROL_RTT_WARNING {
                        warn!(rtt_ms = rtt.as_millis() as u64, "slow control round trip to the head");
                    }
                }
                if p.want_full_liveness {
                    worker.sessions.liveness_full_next();
                }
            }
            head_msg::Msg::Welcome(_) => warn!("unexpected second Welcome"),
            // Never touch the journal here: its connection may be
            // busy, and this loop must keep reading (docs/control-plane.md §5.4).
            head_msg::Msg::Ack(a) => {
                if acks.send(a).is_err() {
                    episode.get_or_insert((c6_core::now_ms(), 0));
                    return Ended::Retry(anyhow::anyhow!("ack recorder stopped"));
                }
            }
            head_msg::Msg::Command(cmd) => {
                if commands.send(cmd).is_err() {
                    return Ended::Retry(anyhow::anyhow!("command queue closed"));
                }
            }
            head_msg::Msg::Credential(grant) => worker.link.on_grant(grant),
            head_msg::Msg::HeadCallReply(reply) => worker.link.on_call_reply(reply),
            head_msg::Msg::RpcRequest(req) => {
                if requests.send(req).is_err() {
                    return Ended::Retry(anyhow::anyhow!("RPC queue closed"));
                }
            }
            head_msg::Msg::Credit(credit) => {
                last_progress = Instant::now();
                tx.acknowledge(credit.received_bytes);
                window.acked(Instant::now(), credit.received_bytes);
                tx.set_window(Some(window.bytes()));
            }
            head_msg::Msg::ConfigChanged(changed) => worker.sessions.config_changed(changed.rev),
            head_msg::Msg::SpecReply(reply) => worker.link.on_spec_reply(reply),
            head_msg::Msg::Chunk(_) => warn!("a chunk inside a chunked message ignored"),
        }
    }
}

/// Applies the head's commands: in arrival order, one task for all, or
/// (`per_session`) in arrival order per session, each session on its own.
fn dispatch_commands(
    worker: Arc<Worker>,
    tx: WorkerTx,
    stop: CancellationToken,
    spec_generation: u64,
    per_session: bool,
) -> mpsc::UnboundedSender<c6_proto::SessionCommand> {
    let (commands, mut queue) = mpsc::unbounded_channel::<c6_proto::SessionCommand>();
    tokio::spawn(async move {
        let mut sessions: HashMap<String, mpsc::UnboundedSender<c6_proto::SessionCommand>> = HashMap::new();
        loop {
            let cmd = tokio::select! {
                _ = stop.cancelled() => return,
                c = queue.recv() => match c {
                    Some(c) => c,
                    None => return,
                },
            };
            if !per_session {
                if !apply_command(&worker, &tx, &stop, cmd, spec_generation).await {
                    return;
                }
                continue;
            }
            let lane = sessions.entry(cmd.session_id.clone()).or_insert_with(|| {
                let (lane, mut mine) = mpsc::unbounded_channel::<c6_proto::SessionCommand>();
                let (worker, tx, stop) = (worker.clone(), tx.clone(), stop.clone());
                tokio::spawn(async move {
                    while let Some(cmd) = tokio::select! {
                        _ = stop.cancelled() => None,
                        c = mine.recv() => c,
                    } {
                        if !apply_command(&worker, &tx, &stop, cmd, spec_generation).await {
                            return;
                        }
                    }
                });
                lane
            });
            if lane.send(cmd).is_err() {
                return;
            }
        }
    });
    commands
}

/// Applies one command; false once the connection is gone.
async fn apply_command(
    worker: &Arc<Worker>,
    tx: &WorkerTx,
    stop: &CancellationToken,
    cmd: c6_proto::SessionCommand,
    spec_generation: u64,
) -> bool {
    let (command_id, session_id) = (cmd.command_id.clone(), cmd.session_id.clone());
    let ownership_epoch = cmd.ownership_epoch;
    // The manager can recover a lost cache via Restore before checking
    // ownership. No other command can install a new incarnation.
    if !matches!(&cmd.kind, Some(session_command::Kind::Restore(_) | session_command::Kind::SpecsReady(_)))
        && let Err(reason) = worker.journal.check_ownership(&session_id, ownership_epoch).await
    {
        // A lost cache has neither an ownership row nor a session.
        // Let the head recover its current owner as for legacy cache loss.
        let reason = if ownership_epoch != 0
            && matches!(&cmd.kind, Some(session_command::Kind::Input(_)))
            && matches!(worker.journal.ownership(&session_id).await, Ok((0, false, _)))
            && matches!(worker.journal.has_session(&session_id).await, Ok(false))
        {
            "unknown session on this worker".into()
        } else {
            format!("{reason:#}")
        };
        return reject_command(tx, command_id, session_id, ownership_epoch, reason).await.is_ok();
    }
    let result = match cmd.kind {
        Some(session_command::Kind::RefreshSpec(spec)) => worker.sessions.refresh_spec_for(&session_id, spec, spec_generation).await,
        Some(session_command::Kind::SpecsReady(_)) => {
            // An old connection's command task cannot release a
            // newer attach's generation while it is shutting down.
            worker.sessions.specs_ready_for(spec_generation);
            Ok(())
        }
        Some(session_command::Kind::ChangePlace(place)) => {
            // Put the move in the mailbox before dispatching the next command,
            // but let the actor finish slow workspace preparation on its own.
            match worker.sessions.enqueue_change_place(&session_id, &command_id, place).await {
                Ok(Some(result)) => {
                    let (tx, stop) = (tx.clone(), stop.clone());
                    tokio::spawn(async move {
                        tokio::select! {
                            _ = stop.cancelled() => {},
                            _ = async {
                                if let Err(reason) = result.await {
                                    let _ = reject_command(&tx, command_id, session_id, ownership_epoch, reason).await;
                                }
                            } => {},
                        }
                    });
                    return true;
                }
                Ok(None) => return true, // already applied; the journal event is its ack
                Err(reason) => Err(reason),
            }
        }
        _ => worker.sessions.handle(cmd).await,
    };
    match result {
        Err(reason) => reject_command(tx, command_id, session_id, ownership_epoch, reason).await.is_ok(),
        Ok(()) => true,
    }
}

/// The control connection (docs/control-plane.md §3): a second TCP
/// connection that carries the outbox's control lane, so session traffic
/// queued on the attach connection (in sockets, proxies or HTTP/2 windows)
/// never delays pings, credentials or notices. Reconnects while the attach
/// lasts; meanwhile control goes over the attach. What the head sends on it
/// goes to the read loop.
async fn control_loop(
    endpoint: Endpoint,
    token: String,
    rx: c6_link::Receiver<WorkerMsg>,
    to_reader: mpsc::UnboundedSender<HeadMsg>,
    stop: CancellationToken,
) {
    let mut backoff = MIN_BACKOFF;
    loop {
        let started = Instant::now();
        let ended = control_once(&endpoint, &token, &rx, &to_reader, &stop).await;
        if stop.is_cancelled() || to_reader.is_closed() {
            return;
        }
        if let Err(e) = ended {
            warn!(error = %format!("{e:#}"), "control connection ended; control goes over the attach meanwhile");
        }
        if started.elapsed() >= STABLE_AFTER {
            backoff = MIN_BACKOFF;
        }
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = tokio::time::sleep(jitter(backoff)) => {}
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn control_once(
    endpoint: &Endpoint,
    token: &str,
    rx: &c6_link::Receiver<WorkerMsg>,
    to_reader: &mpsc::UnboundedSender<HeadMsg>,
    stop: &CancellationToken,
) -> anyhow::Result<()> {
    use futures::StreamExt;
    // Its own TCP connection: never the attach's.
    let channel = tokio::select! {
        _ = stop.cancelled() => return Ok(()),
        c = tokio::time::timeout(CONNECT_DEADLINE, endpoint.connect()) => match c {
            Ok(c) => c?,
            Err(_) => anyhow::bail!("no TLS session in {}s", CONNECT_DEADLINE.as_secs()),
        },
    };
    let client = WorkerHubClient::new(channel).max_decoding_message_size(MAX_MESSAGE).max_encoding_message_size(MAX_MESSAGE);
    let open = WorkerMsg { msg: Some(worker_msg::Msg::ControlOpen(c6_proto::ControlOpen { token: token.to_owned() })) };
    // Control moves here only once the head has taken the stream: what it
    // refuses must not swallow control messages meanwhile.
    let (accepted, on_accept) = tokio::sync::oneshot::channel::<()>();
    let ended = CancellationToken::new();
    let lane = rx.clone();
    let items = futures::stream::once(async move { open }).chain(
        futures::stream::once(async move {
            let accepted = on_accept.await.is_ok();
            (lane.clone(), accepted.then(|| lane.bind_control()))
        })
        .flat_map(|(lane, binding)| match binding {
            Some(binding) => lane.control_stream(binding).left_stream(),
            None => futures::stream::empty().right_stream(),
        })
        .take_until(ended.clone().cancelled_owned()),
    );
    let _end = ended.drop_guard();
    let mut inbound = client.clone().control(items).await?.into_inner();
    let _ = accepted.send(());
    loop {
        let m = tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            m = tokio::time::timeout(READ_TIMEOUT, inbound.message()) => m,
        };
        match m {
            Ok(Ok(Some(m))) => {
                if to_reader.send(m).is_err() {
                    return Ok(());
                }
            }
            Ok(Ok(None)) => anyhow::bail!("the head closed the control connection"),
            Ok(Err(s)) => anyhow::bail!("{}: {}", s.code(), s.message()),
            Err(_) => anyhow::bail!("control connection silent for {}s", READ_TIMEOUT.as_secs()),
        }
    }
}

/// Prepare in wire order, off the ACK read loop (JSON inputs can be large).
/// Kit registration must precede a following cancellation, even before its
/// independently running execution future is first polled.
fn dispatch_rpcs(worker: Arc<Worker>, tx: WorkerTx, stop: CancellationToken) -> mpsc::UnboundedSender<c6_proto::RpcRequest> {
    let (requests, mut queue) = mpsc::unbounded_channel::<c6_proto::RpcRequest>();
    tokio::spawn(async move {
        loop {
            let req = tokio::select! {
                _ = stop.cancelled() => return,
                request = queue.recv() => match request { Some(request) => request, None => return },
            };
            let mut params = serde_json::from_slice(&req.params_json).unwrap_or(serde_json::Value::Null);
            let job = (req.method == "kit.job").then(|| crate::rpc::kit_job(worker.clone(), params.take()));
            let (worker, tx, stop) = (worker.clone(), tx.clone(), stop.clone());
            tokio::spawn(async move {
                let result = if let Some(job) = job {
                    tokio::select! {
                        biased;
                        _ = stop.cancelled() => return,
                        result = job => result,
                    }
                } else {
                    crate::rpc::handle(&worker, &req.method, params).await
                };
                let resp = match result {
                    Ok(value) => {
                        RpcResponse { id: req.id, result_json: serde_json::to_vec(&value).unwrap_or_default(), error: String::new() }
                    }
                    Err(error) => RpcResponse { id: req.id, result_json: Vec::new(), error: format!("{error:#}") },
                };
                let _ = tx.send(WorkerMsg { msg: Some(worker_msg::Msg::RpcResponse(resp)) }).await;
            });
        }
    });
    requests
}

async fn reject_command(
    tx: &WorkerTx,
    command_id: String,
    session_id: String,
    ownership_epoch: u64,
    reason: String,
) -> Result<(), c6_link::Closed<WorkerMsg>> {
    warn!(session = %session_id, %reason, "command rejected");
    let rejected = CommandRejected { command_id, session_id, reason, ownership_epoch };
    tx.send(WorkerMsg { msg: Some(worker_msg::Msg::Rejected(rejected)) }).await
}

/// Records the head's acknowledgments off the read loop: whatever has
/// arrived, newest per session, in one transaction.
async fn record_acks(
    journal: Arc<Journal>,
    mut queue: mpsc::UnboundedReceiver<c6_proto::EventAck>,
    progress: watch::Sender<tokio::time::Instant>,
) {
    while let Some(first) = queue.recv().await {
        let mut newest: HashMap<String, (u64, u64)> = HashMap::new(); // session: (epoch, seq)
        let mut add = |a: c6_proto::EventAck| {
            let e = newest.entry(a.session_id).or_insert((a.ownership_epoch, a.seq));
            if e.0 == a.ownership_epoch {
                e.1 = e.1.max(a.seq);
            } else {
                *e = (a.ownership_epoch, a.seq);
            }
        };
        add(first);
        while let Ok(a) = queue.try_recv() {
            add(a);
        }
        let batch: Vec<_> = newest.into_iter().map(|(session, (epoch, seq))| (session, seq, epoch)).collect();
        match journal.record_positions(&batch).await {
            Ok((skipped, advanced)) => {
                if advanced {
                    progress.send_replace(tokio::time::Instant::now());
                }
                if skipped != 0 {
                    warn!(skipped, "acknowledgments for another ownership epoch ignored");
                }
            }
            Err(e) => {
                warn!("recording acks: {e:#}");
                return;
            }
        }
    }
}

async fn upload(
    journal: Arc<Journal>,
    tx: WorkerTx,
    progress: watch::Sender<tokio::time::Instant>,
    stall: Duration,
    fault: Option<Arc<tokio::sync::Notify>>,
) {
    let mut sent: HashMap<String, (u64, u64)> = HashMap::new(); // (epoch, seq)
    loop {
        let mut progressed = false;
        let cursors = match journal.unacked().await {
            Ok(c) => {
                if c.is_empty() {
                    progress.send_replace(tokio::time::Instant::now());
                }
                c
            }
            Err(e) => {
                warn!("reading journal: {e:#}");
                Vec::new()
            }
        };
        for c in cursors {
            if let Some(expire) = &fault {
                expire.notified().await;
                progress.send_replace(tokio::time::Instant::now() - stall);
                std::future::pending::<()>().await;
            }
            let from = match sent.get(&c.session_id) {
                Some(&(epoch, seq)) if epoch == c.epoch => seq.max(c.acked_seq),
                _ => c.acked_seq,
            };
            if c.last_seq <= from {
                continue;
            }
            let events = match journal.events_after_owned(&c.session_id, from, UPLOAD_BATCH, c.epoch).await {
                Ok(e) if !e.is_empty() => e,
                Ok(_) => continue,
                Err(e) => {
                    warn!("reading journal: {e:#}");
                    continue;
                }
            };
            let batch = upload_batch(c.session_id.clone(), c.epoch, events, UPLOAD_BYTES);
            let last = batch.events.last().map(|e| e.seq).unwrap_or(from);
            if tx.send(WorkerMsg { msg: Some(worker_msg::Msg::Events(batch)) }).await.is_err() {
                return;
            }
            sent.insert(c.session_id, (c.epoch, last));
            progressed = true;
        }
        if !progressed {
            // Failed reads can consume the only append wakeup. Retry even when idle.
            let _ = tokio::time::timeout((stall / 4).min(Duration::from_secs(5)), journal.appended.notified()).await;
        }
    }
}

fn upload_batch(session_id: String, ownership_epoch: u64, mut events: Vec<SessionEvent>, max_bytes: usize) -> SessionEventBatch {
    use prost::encoding::{encoded_len_varint, key_len, message};

    let mut batch = SessionEventBatch { session_id, events: Vec::new(), ownership_epoch };
    let mut batch_len = batch.encoded_len();
    let fitting = events
        .iter()
        .take_while(|event| {
            batch_len += message::encoded_len(2, *event); // SessionEventBatch.events
            let envelope_len = key_len(3) + encoded_len_varint(batch_len as u64); // WorkerMsg.events
            batch_len + envelope_len <= max_bytes
        })
        .count();
    // Always attempt the first event, even if it alone exceeds the batch target.
    events.truncate(fitting.max(1));
    batch.events = events;
    batch
}

struct ClearChannel(Arc<Worker>);

impl Drop for ClearChannel {
    fn drop(&mut self) {
        self.0.set_channel(None);
    }
}

fn classify(s: tonic::Status) -> Ended {
    let err = anyhow::anyhow!("{}: {}", s.code(), s.message());
    match s.code() {
        Code::PermissionDenied | Code::Unauthenticated => {
            Ended::Fatal(err.context("head rejected this worker; re-enroll with `c6w enroll --force <token>`"))
        }
        Code::FailedPrecondition => Ended::Fatal(err),
        _ => Ended::Retry(err),
    }
}

fn jitter(d: Duration) -> Duration {
    d.mul_f64(rand::random_range(0.5..1.0))
}

fn disk_warning_thresholds(welcome: &c6_proto::Welcome) -> DiskWarningThresholds {
    let defaults = DiskWarningThresholds::default();
    DiskWarningThresholds {
        percent: welcome.machine_disk_warn_percent.filter(|n| (0.0..=100.0).contains(n)).unwrap_or(defaults.percent),
        bytes: welcome.machine_disk_warn_bytes.unwrap_or(defaults.bytes),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn backlog_pipelines_five_batches_without_waiting_for_an_ack() {
        use c6_proto::session_event::Kind;
        let dir = tempfile::tempdir().unwrap();
        let journal = Arc::new(Journal::open(&dir.path().join("journal.db")).await.unwrap());
        let event = |seq, kind| SessionEvent { seq, kind: Some(kind), ..Default::default() };
        journal.create_session("s", &Default::default(), &event(1, Kind::Started(Default::default()))).await.unwrap();
        let mut events: Vec<_> = (2..5000).map(|seq| event(seq, Kind::User(Default::default()))).collect();
        events.push(event(5000, Kind::TurnStarted(Default::default())));
        journal.append_turn_owned("s", &events, 0).await.unwrap();
        let (tx, mut rx) = WorkerTx::new();
        let (progress, _seen) = watch::channel(tokio::time::Instant::now());
        let sender = tokio::spawn(upload(journal, tx, progress, DATA_STALL, None));
        let mut expected = 1;
        for _ in 0..5 {
            let msg = c6_testkit::within("pipelined batch", rx.recv()).await.unwrap();
            let Some(worker_msg::Msg::Events(batch)) = msg.msg else { panic!("expected events") };
            for event in batch.events {
                assert_eq!(event.seq, expected);
                expected += 1;
            }
        }
        assert_eq!(expected, 5001);
        sender.abort();
    }

    #[test]
    fn welcome_disk_thresholds_preserve_old_wire_tags_defaults_and_explicit_zero() {
        #[derive(Clone, PartialEq, prost::Message)]
        struct LegacyWelcome {
            #[prost(double, optional, tag = "8")]
            percent: Option<f64>,
            #[prost(uint64, tag = "13")]
            data_window: u64,
        }
        let old = LegacyWelcome { percent: Some(12.0), data_window: 4096 };
        let decoded = c6_proto::Welcome::decode(old.encode_to_vec().as_slice()).unwrap();
        assert_eq!(disk_warning_thresholds(&decoded), DiskWarningThresholds { percent: 12.0, ..Default::default() });
        assert_eq!(disk_warning_thresholds(&c6_proto::Welcome::default()), DiskWarningThresholds::default());
        let new = c6_proto::Welcome {
            machine_disk_warn_percent: Some(0.0),
            machine_disk_warn_bytes: Some(0),
            data_window: 4096,
            ..Default::default()
        };
        assert_eq!(disk_warning_thresholds(&new), DiskWarningThresholds { percent: 0.0, bytes: 0 });
        let bytes = new.encode_to_vec();
        assert!(bytes.ends_with(&[0x70, 0]), "absolute threshold must use optional varint field 14");
        assert_eq!(LegacyWelcome::decode(bytes.as_slice()).unwrap(), LegacyWelcome { percent: Some(0.0), data_window: 4096 });
        for percent in [f64::NAN, -1.0, 101.0] {
            assert_eq!(
                disk_warning_thresholds(&c6_proto::Welcome { machine_disk_warn_percent: Some(percent), ..Default::default() }).percent,
                15.0
            );
        }
    }

    #[test]
    fn journal_upload_batch_counts_envelope_and_keeps_a_contiguous_prefix() {
        let session_id = "session".to_owned();
        let events: Vec<_> = (1..=3)
            .map(|seq| SessionEvent {
                seq,
                kind: Some(c6_proto::session_event::Kind::User(c6_proto::UserMessage {
                    attachments: vec![c6_proto::Attachment { data: vec![0; 128], ..Default::default() }],
                    ..Default::default()
                })),
                ..Default::default()
            })
            .collect();
        let wire_len = |batch| WorkerMsg { msg: Some(worker_msg::Msg::Events(batch)) }.encoded_len();
        let two_events = wire_len(SessionEventBatch { session_id: session_id.clone(), events: events[..2].to_vec(), ownership_epoch: 0 });

        let batch = upload_batch(session_id.clone(), 0, events.clone(), two_events);
        assert_eq!(batch.events, events[..2]);
        assert_eq!(wire_len(batch), two_events);
        let batch = upload_batch(session_id.clone(), 0, events.clone(), two_events - 1);
        assert_eq!(batch.events, events[..1]);
        assert!(wire_len(batch) < two_events);
        let first = events[..1].to_vec();
        let batch = upload_batch(session_id, 0, events, 1);
        assert_eq!(batch.events, first, "a single event still goes out above the batch target");
    }
}
