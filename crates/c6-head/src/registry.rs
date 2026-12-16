//! Live worker connections.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use c6_core::WorkerId;
use c6_proto::{HeadMsg, SessionCommand, head_msg};
use tokio::sync::{Notify, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::journal_watchdog::{Alert, Journal, Pulse};

/// What the head sends a worker: control first, session data scheduled
/// fairly behind it (docs/control-plane.md).
pub type HeadTx = c6_link::Outbox<Result<HeadMsg, tonic::Status>>;
type RpcWaiters = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<serde_json::Value, String>>>>>;

struct PendingRpc(RpcWaiters, u64);
impl Drop for PendingRpc {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(&self.1);
    }
}

#[derive(Clone, Debug)]
pub struct LiveWorker {
    pub conn_id: u64,
    pub connected_since: i64,
    pub last_seen: i64,
    pub rtt_us: Option<u32>,
    pub capabilities: Vec<String>,
    /// "worker" or "memex".
    pub role: String,
    cancel: CancellationToken,
    tx: HeadTx,
    /// Requests awaiting this connection's response; dropped with it.
    rpc_waiters: RpcWaiters,
    /// Wakes the connection task to send newly queued commands. All durable
    /// command delivery goes through that one task, which keeps it in order.
    deliver: Arc<Notify>,
    journal: watch::Sender<Pulse>,
}

/// A worker's control stream, offered in `Welcome` and waiting for the
/// worker to open it (docs/control-plane.md §3).
#[derive(Clone)]
pub struct ControlOffer {
    pub worker_id: WorkerId,
    /// The attach's outbox, whose control lane the stream carries.
    pub rx: c6_link::Receiver<Result<HeadMsg, tonic::Status>>,
    /// Where the control stream's messages go: the attach's reader.
    pub inbox: tokio::sync::mpsc::UnboundedSender<c6_proto::WorkerMsg>,
    /// The attach's lifetime.
    pub cancel: CancellationToken,
    /// The stream serving this offer now; a reconnected one replaces it.
    pub current: Arc<Mutex<Option<CancellationToken>>>,
}

pub struct Registry {
    conns: Mutex<HashMap<WorkerId, LiveWorker>>,
    /// Retain the last evidence and episode markers across worker reconnects.
    journals: Mutex<HashMap<WorkerId, Journal>>,
    /// Configuration revision (lazy_specs_v1): rises with every change that
    /// would have refreshed sessions. Starts at the boot time in ms, so a
    /// restarted head never goes back below what workers have seen.
    config_rev: AtomicU64,
    control_offers: Mutex<HashMap<String, ControlOffer>>,
    offered: Notify,
    last_attach: Mutex<HashMap<WorkerId, u64>>,
    /// Orders a loss commit against publication of replacement connections.
    pub(crate) liveness_commit: tokio::sync::Mutex<()>,
    next_conn: AtomicU64,
    /// Bumped on every change; UI subscribers coalesce on it.
    changed: watch::Sender<u64>,
    /// Parent of every connection's token, so head shutdown ends them all.
    shutdown: CancellationToken,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ConnectionStamp {
    pub live: Option<u64>,
    /// Remembers a reconnect even if the replacement already disconnected.
    pub last: Option<u64>,
}

/// Handle owned by a connection's task. Dropping it unregisters the
/// connection, unless a newer connection for the same worker replaced it.
pub struct ConnGuard<'a> {
    registry: &'a Registry,
    pub worker_id: WorkerId,
    pub conn_id: u64,
    pub cancel: CancellationToken,
    pub deliver: Arc<Notify>,
    pub(crate) journal: watch::Receiver<Pulse>,
    rpc_waiters: RpcWaiters,
}

impl ConnGuard<'_> {
    /// Delivers a worker's response to the waiting request.
    pub fn rpc_response(&self, resp: c6_proto::RpcResponse) {
        if let Some(w) = self.rpc_waiters.lock().unwrap().remove(&resp.id) {
            let result = if resp.error.is_empty() {
                serde_json::from_slice(&resp.result_json).map_err(|e| format!("bad response from worker: {e}"))
            } else {
                Err(resp.error)
            };
            let _ = w.send(result);
        }
    }
}

impl Drop for ConnGuard<'_> {
    fn drop(&mut self) {
        // Requests belong to this exact connection, not merely its worker
        // UUID. Wake coordinators on disconnect/replacement rather than
        // retaining their senders until an unrelated response timeout.
        self.rpc_waiters.lock().unwrap().clear();
        let removed = {
            let mut conns = self.registry.conns.lock().unwrap();
            match conns.get(&self.worker_id) {
                Some(c) if c.conn_id == self.conn_id => conns.remove(&self.worker_id).is_some(),
                _ => false,
            }
        };
        if removed {
            self.registry.bump();
        }
    }
}

impl Registry {
    pub fn new(shutdown: CancellationToken) -> Self {
        Self {
            conns: Mutex::default(),
            journals: Mutex::default(),
            config_rev: AtomicU64::new(c6_core::now_ms().max(0) as u64),
            control_offers: Mutex::default(),
            offered: Notify::new(),
            last_attach: Mutex::default(),
            liveness_commit: tokio::sync::Mutex::new(()),
            next_conn: AtomicU64::new(1),
            changed: watch::channel(0).0,
            shutdown,
        }
    }

    /// Registers a connection. A previous connection for the same worker is
    /// cancelled: the newest one wins.
    pub async fn attach(&self, worker_id: WorkerId, now: i64, tx: HeadTx, capabilities: Vec<String>, role: &str) -> ConnGuard<'_> {
        let _fence = self.liveness_commit.lock().await;
        self.attach_inner(worker_id, now, tx, capabilities, role)
    }

    fn attach_inner(&self, worker_id: WorkerId, now: i64, tx: HeadTx, capabilities: Vec<String>, role: &str) -> ConnGuard<'_> {
        let conn_id = self.next_conn.fetch_add(1, Ordering::Relaxed);
        let cancel = self.shutdown.child_token();
        let deliver = Arc::new(Notify::new());
        let rpc_waiters = RpcWaiters::default();
        let (journal_tx, journal) = watch::channel(Pulse::default());
        let live = LiveWorker {
            conn_id,
            connected_since: now,
            last_seen: now,
            rtt_us: None,
            capabilities,
            role: role.to_owned(),
            cancel: cancel.clone(),
            tx,
            rpc_waiters: rpc_waiters.clone(),
            deliver: deliver.clone(),
            journal: journal_tx,
        };
        let mut conns = self.conns.lock().unwrap();
        self.last_attach.lock().unwrap().insert(worker_id, conn_id);
        if let Some(old) = conns.insert(worker_id, live) {
            old.cancel.cancel();
        }
        drop(conns);
        self.bump();
        ConnGuard { registry: self, worker_id, conn_id, cancel, deliver, rpc_waiters, journal }
    }

    /// Asks the worker's connection (if any) to deliver pending commands.
    pub fn deliver(&self, worker_id: WorkerId) {
        if let Some(c) = self.conns.lock().unwrap().get(&worker_id) {
            c.deliver.notify_one();
        }
    }

    pub(crate) fn expect_restart(&self, until_ms: i64) {
        for live in self.conns.lock().unwrap().values() {
            let msg = HeadMsg { msg: Some(head_msg::Msg::RestartExpected(c6_proto::RestartExpected { until_ms })) };
            // Advisory, not a prerequisite for survival: workers use bounded
            // reconnect recovery even if the head dies first.
            let _ = live.tx.push(Ok(msg));
        }
    }

    /// Calls a worker method and waits for its result.
    pub async fn call(
        &self,
        worker_id: WorkerId,
        method: &str,
        params: serde_json::Value,
        timeout: std::time::Duration,
    ) -> Result<serde_json::Value, String> {
        self.call_with_params(worker_id, method, |_| params, timeout).await
    }

    /// Builds parameters for the same connection that sends the request and
    /// owns its response waiter. The synchronous builder runs without the
    /// registry lock; a replacement cannot change this call's target.
    pub async fn call_with_params(
        &self,
        worker_id: WorkerId,
        method: &str,
        params: impl FnOnce(&LiveWorker) -> serde_json::Value + Send,
        timeout: std::time::Duration,
    ) -> Result<serde_json::Value, String> {
        let live = self.get(worker_id).ok_or("worker is not connected")?;
        let params = params(&live);
        if (method.starts_with("move.") || (method == "session.queue_op" && params["ownership_epoch"].as_u64().unwrap_or(0) != 0))
            && !live.capabilities.iter().any(|c| c == c6_proto::SESSION_MOVE_CAPABILITY)
        {
            return Err("worker does not support session ownership fencing".into());
        }
        if matches!(method, "move.preflight" | "move.write" | "move.prepare")
            && params["request"]["cwd"].is_string()
            && !live.capabilities.iter().any(|c| c == c6_proto::SESSION_MOVE_TARGET_CAPABILITY)
        {
            return Err("Worker: update the destination worker before moving to a selected folder or worktree".into());
        }
        if method.starts_with("move.")
            && params["requires_topology"] == true
            && !live.capabilities.iter().any(|c| c == c6_proto::TOPOLOGY_CAPABILITY)
        {
            return Err("Worker: update this worker before moving a topology session".into());
        }
        let (tx, waiters) = (live.tx, live.rpc_waiters);
        let id = self.next_conn.fetch_add(1, Ordering::Relaxed);
        let (done, wait) = oneshot::channel();
        waiters.lock().unwrap().insert(id, done);
        let _pending = PendingRpc(waiters.clone(), id);
        let req = c6_proto::RpcRequest { id, method: method.to_owned(), params_json: serde_json::to_vec(&params).unwrap_or_default() };
        let result = tokio::time::timeout(timeout, async {
            if tx.send(Ok(HeadMsg { msg: Some(head_msg::Msg::RpcRequest(req)) })).await.is_err() {
                return Err("worker disconnected".into());
            }
            wait.await.unwrap_or_else(|_| Err("worker disconnected".into()))
        })
        .await;
        match result {
            Ok(result) => result,
            Err(_) => Err("worker did not respond in time".into()),
        }
    }

    /// Sends a non-durable command now; false if the worker is not connected.
    pub fn send_command(&self, worker_id: WorkerId, cmd: SessionCommand) -> bool {
        let tx = self
            .conns
            .lock()
            .unwrap()
            .get(&worker_id)
            .filter(|live| cmd.ownership_epoch == 0 || live.capabilities.iter().any(|c| c == c6_proto::SESSION_MOVE_CAPABILITY))
            .map(|c| c.tx.clone());
        tx.is_some_and(|tx| tx.try_send(Ok(HeadMsg { msg: Some(head_msg::Msg::Command(cmd)) })).is_ok())
    }

    /// Gate on the same connection that receives these private commands.
    pub(crate) fn send_incognito(&self, worker_id: WorkerId, commands: Vec<SessionCommand>) -> bool {
        self.send_incognito_on(worker_id, None, commands)
    }

    pub(crate) fn send_incognito_on(&self, worker_id: WorkerId, connection: Option<u64>, commands: Vec<SessionCommand>) -> bool {
        let conns = self.conns.lock().unwrap();
        let Some(live) = conns.get(&worker_id).filter(|live| {
            connection.is_none_or(|id| live.conn_id == id) && live.capabilities.iter().any(|c| c == c6_proto::INCOGNITO_CAPABILITY)
        }) else {
            return false;
        };
        commands.into_iter().all(|cmd| live.tx.push(Ok(HeadMsg { msg: Some(head_msg::Msg::Command(cmd)) })).is_ok())
    }

    /// Live observations must not disappear merely because the control stream
    /// is busy. Recovered waits explicitly report an unavailable observer.
    pub async fn send_capability_observation(&self, worker_id: WorkerId, cmd: SessionCommand) -> bool {
        // Gate and send on the same captured connection: a replacement may
        // have downgraded while the bounded control stream was busy.
        let tx = self
            .conns
            .lock()
            .unwrap()
            .get(&worker_id)
            .filter(|live| live.capabilities.iter().any(|c| c == c6_proto::BACKGROUND_SUBSCRIPTIONS_CAPABILITY))
            .filter(|live| cmd.ownership_epoch == 0 || live.capabilities.iter().any(|c| c == c6_proto::SESSION_MOVE_CAPABILITY))
            .map(|live| live.tx.clone());
        match tx {
            Some(tx) => tx.send(Ok(HeadMsg { msg: Some(head_msg::Msg::Command(cmd)) })).await.is_ok(),
            None => false,
        }
    }

    /// Settings changes are retried on the next attach after disconnection.
    pub async fn send_settings(&self, worker_id: WorkerId, cmd: SessionCommand) -> bool {
        let tx = self.conns.lock().unwrap().get(&worker_id).map(|c| c.tx.clone());
        match tx {
            Some(tx) => tx.send(Ok(HeadMsg { msg: Some(head_msg::Msg::Command(cmd)) })).await.is_ok(),
            None => false,
        }
    }

    /// A snapshot was prepared for this exact connection's capabilities.
    /// Reconnection retries it at attach; never redirect it to a replacement.
    pub async fn send_spec_refresh(&self, worker_id: WorkerId, conn_id: u64, cmd: SessionCommand) -> bool {
        let tx = self
            .conns
            .lock()
            .unwrap()
            .get(&worker_id)
            .filter(|live| {
                live.conn_id == conn_id
                    && live.capabilities.iter().any(|c| c == c6_proto::SESSION_SPEC_REFRESH_CAPABILITY)
                    && (cmd.ownership_epoch == 0 || live.capabilities.iter().any(|c| c == c6_proto::SESSION_MOVE_CAPABILITY))
            })
            .map(|live| live.tx.clone());
        match tx {
            Some(tx) => tx.send(Ok(HeadMsg { msg: Some(head_msg::Msg::Command(cmd)) })).await.is_ok(),
            None => false,
        }
    }

    pub(crate) fn heartbeat(
        &self,
        worker_id: WorkerId,
        conn_id: u64,
        now: i64,
        rtt_us: Option<u32>,
        journal_health: Option<c6_proto::JournalHealth>,
    ) -> Vec<Alert> {
        let mut conns = self.conns.lock().unwrap();
        let Some(c) = conns.get_mut(&worker_id).filter(|c| c.conn_id == conn_id && !c.cancel.is_cancelled()) else {
            return Vec::new();
        };
        c.last_seen = now;
        if rtt_us.is_some() {
            c.rtt_us = rtt_us;
        }
        let alerts = journal_health.map_or_else(Vec::new, |health| {
            c.journal.send_modify(|pulse| {
                pulse.generation += 1;
                pulse.degraded = health.degraded_since_ms.is_some();
            });
            self.journals.lock().unwrap().entry(worker_id).or_default().observe(conn_id, now, health)
        });
        drop(conns);
        self.bump();
        alerts
    }

    pub(crate) fn journal_health(&self, worker: WorkerId, conn_id: Option<u64>) -> Option<c6_api::WorkerJournalHealth> {
        let journals = self.journals.lock().unwrap();
        let (observed_conn, health) = journals.get(&worker)?.report.as_ref()?;
        conn_id.is_none_or(|id| id == *observed_conn).then(|| health.clone())
    }

    pub(crate) fn journal_snapshot(&self) -> Vec<serde_json::Value> {
        let conns = self.conns.lock().unwrap();
        let journals = self.journals.lock().unwrap();
        let mut rows = journals.iter().collect::<Vec<_>>();
        rows.sort_unstable_by_key(|(id, _)| id.to_string());
        rows.into_iter()
            .filter_map(|(worker, journal)| {
                let (conn, health) = journal.report.as_ref()?;
                Some(serde_json::json!({
                    "worker_id": worker.to_string(),
                    "connected": conns.get(worker).is_some_and(|c| c.conn_id == *conn && !c.cancel.is_cancelled()),
                    "observed_at_ms": health.observed_at_ms,
                    "degraded_since_ms": health.degraded_since_ms,
                    "last_error": health.last_error,
                    "holders": health.holders,
                    "restarted_at_ms": health.restarted_at_ms,
                    "restart_guard": health.restart_guard,
                }))
            })
            .collect()
    }

    /// Drops a worker's connection, if any (used on revoke).
    pub fn kick(&self, worker_id: WorkerId) {
        if let Some(c) = self.conns.lock().unwrap().get(&worker_id) {
            c.cancel.cancel();
        }
    }

    pub fn get(&self, worker_id: WorkerId) -> Option<LiveWorker> {
        self.conns.lock().unwrap().get(&worker_id).cloned()
    }

    pub(crate) fn connection_stamp(&self, worker_id: WorkerId) -> ConnectionStamp {
        let conns = self.conns.lock().unwrap();
        ConnectionStamp { live: conns.get(&worker_id).map(|c| c.conn_id), last: self.last_attach.lock().unwrap().get(&worker_id).copied() }
    }

    /// Connected workers with a capability (e.g. `kits`), longest connected first.
    pub fn with_capability(&self, capability: &str) -> Vec<WorkerId> {
        let conns = self.conns.lock().unwrap();
        let mut v: Vec<(i64, WorkerId)> =
            conns.iter().filter(|(_, c)| c.capabilities.iter().any(|x| x == capability)).map(|(id, c)| (c.connected_since, *id)).collect();
        v.sort();
        v.into_iter().map(|(_, id)| id).collect()
    }

    /// The connected memex, if any.
    pub fn memex(&self) -> Option<WorkerId> {
        self.conns.lock().unwrap().iter().find(|(_, c)| c.role == "memex").map(|(id, _)| *id)
    }

    /// Answers a head call. `control`: it came on the control plane, so
    /// the answer goes there too (docs/control-plane.md §3.1).
    pub async fn reply(&self, worker_id: WorkerId, reply: c6_proto::HeadCallReply, control: bool) {
        let tx = self.conns.lock().unwrap().get(&worker_id).map(|c| c.tx.clone());
        if let Some(tx) = tx {
            let msg = Ok(HeadMsg { msg: Some(head_msg::Msg::HeadCallReply(reply)) });
            let _ = if control { tx.push_control(msg) } else { tx.send(msg).await };
        }
    }

    pub fn config_rev(&self) -> u64 {
        self.config_rev.load(Ordering::SeqCst)
    }

    /// A configuration change: a new revision, announced to every lazy
    /// worker in one small control message (docs/control-plane.md §5.2).
    pub fn config_changed(&self) -> u64 {
        let rev = self.config_rev.fetch_add(1, Ordering::SeqCst) + 1;
        for live in self.conns.lock().unwrap().values() {
            if live.capabilities.iter().any(|c| c == c6_proto::LAZY_SPECS_CAPABILITY) {
                let msg = HeadMsg { msg: Some(head_msg::Msg::ConfigChanged(c6_proto::ConfigChanged { rev })) };
                let _ = live.tx.push_coalesced("config", Ok(msg));
            }
        }
        rev
    }

    pub fn offer_control(&self, token: String, offer: ControlOffer) {
        self.control_offers.lock().unwrap().insert(token, offer);
        self.offered.notify_waiters();
    }

    /// Whether `worker`'s control lane currently runs on its own connection.
    pub fn control_connected(&self, worker: WorkerId) -> bool {
        self.control_offers
            .lock()
            .unwrap()
            .values()
            .any(|o| o.worker_id == worker && o.current.lock().unwrap().as_ref().is_some_and(|c| !c.is_cancelled()))
    }

    pub fn withdraw_control(&self, token: &str) {
        if let Some(offer) = self.control_offers.lock().unwrap().remove(token)
            && let Some(current) = offer.current.lock().unwrap().take()
        {
            current.cancel();
        }
    }

    /// The offer for `token`, waiting up to `wait` for the attach that
    /// makes it. Only the worker it was made for may claim it.
    pub async fn claim_control(&self, token: &str, worker_id: WorkerId, wait: std::time::Duration) -> Option<ControlOffer> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let offered = self.offered.notified();
            tokio::pin!(offered);
            offered.as_mut().enable();
            if let Some(offer) = self.control_offers.lock().unwrap().get(token) {
                return (offer.worker_id == worker_id).then(|| offer.clone());
            }
            if tokio::time::timeout_at(deadline, offered).await.is_err() {
                return None;
            }
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    pub fn bump(&self) {
        self.changed.send_modify(|v| *v = v.wrapping_add(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn newer_connection_wins() {
        let reg = Registry::new(CancellationToken::new());
        let id = WorkerId::new();
        let tx = crate::registry::HeadTx::new().0;
        let first = reg.attach(id, 1, tx.clone(), vec![], "worker").await;
        let second = reg.attach(id, 2, tx, vec![], "worker").await;
        assert!(first.cancel.is_cancelled());
        drop(first); // must not unregister the newer connection
        assert_eq!(reg.get(id).unwrap().conn_id, second.conn_id);
        drop(second);
        assert!(reg.get(id).is_none());
    }

    #[tokio::test]
    async fn journal_observations_are_fenced_and_alerts_survive_reconnect() {
        let reg = Registry::new(CancellationToken::new());
        let id = WorkerId::new();
        let tx = HeadTx::new().0;
        let first = reg.attach(id, 1, tx.clone(), vec![], "worker").await;
        let degraded = c6_proto::JournalHealth { degraded_since_ms: Some(2), ..Default::default() };
        assert_eq!(reg.heartbeat(id, first.conn_id, 2, None, Some(degraded.clone())), [Alert::Degraded(2)]);
        let second = reg.attach(id, 3, tx, vec![], "worker").await;
        assert!(reg.heartbeat(id, first.conn_id, 4, None, Some(Default::default())).is_empty());
        assert!(reg.journal_health(id, Some(second.conn_id)).is_none());
        assert_eq!(reg.journal_snapshot()[0]["connected"], false);
        assert!(reg.heartbeat(id, second.conn_id, 5, None, Some(degraded)).is_empty());
        assert!(second.journal.borrow().degraded);
        assert_eq!(reg.journal_snapshot()[0]["connected"], true);
        assert_eq!(reg.journal_health(id, Some(second.conn_id)).unwrap().observed_at_ms, 5);
        drop(second);
        assert_eq!(reg.journal_health(id, None).unwrap().observed_at_ms, 5);
    }

    #[tokio::test]
    async fn settings_wait_for_space_instead_of_dropping_the_update() {
        let reg = Registry::new(CancellationToken::new());
        let id = WorkerId::new();
        // A session's flow holding one message: the second waits for the first.
        let (tx, mut rx) = crate::registry::HeadTx::with_flow_limit(1);
        let _connection = reg.attach(id, 1, tx, vec!["notice_settings_v1".into()], "worker").await;
        assert!(reg.send_command(id, SessionCommand { command_id: "first".into(), ..Default::default() }));
        let update = reg.send_settings(id, SessionCommand { command_id: "update".into(), ..Default::default() });
        tokio::pin!(update);
        assert!(futures::poll!(update.as_mut()).is_pending(), "the bounded stream is full");
        let first = rx.recv().await.unwrap().unwrap();
        assert!(matches!(first.msg, Some(head_msg::Msg::Command(command)) if command.command_id == "first"));
        assert!(update.await);
        let second = rx.recv().await.unwrap().unwrap();
        assert!(matches!(second.msg, Some(head_msg::Msg::Command(command)) if command.command_id == "update"));
    }

    #[tokio::test]
    async fn call_with_params_keeps_capabilities_sender_and_waiter_on_selected_connection_after_replacement() {
        use base64::Engine;
        use prost::Message;

        #[derive(Clone, PartialEq, prost::Message)]
        struct ForkInput {
            #[prost(bool, tag = "16")]
            human_origin: bool,
        }

        for capable in [false, true] {
            let reg = Registry::new(CancellationToken::new());
            let id = WorkerId::new();
            let (selected_tx, mut selected_rx) = crate::registry::HeadTx::new();
            let (replacement_tx, mut replacement_rx) = crate::registry::HeadTx::new();
            let capabilities = if capable { vec!["user_input_prompt_v1".into()] } else { vec![] };
            let selected = reg.attach(id, 1, selected_tx, capabilities, "worker").await;
            let replacement = Mutex::new(None);
            let input = c6_proto::UserInput { text: "original".into(), prompt: "expanded mention".into(), ..Default::default() };
            let call = reg.call_with_params(
                id,
                "session.queue_op",
                |live| {
                    assert_eq!(live.conn_id, selected.conn_id);
                    // Replace after target selection but before encoding. This
                    // also proves the builder does not hold the registry lock.
                    let capabilities = if capable { vec![] } else { vec!["user_input_prompt_v1".into()] };
                    // This registry is isolated; no liveness task can race the callback.
                    *replacement.lock().unwrap() = Some(reg.attach_inner(id, 2, replacement_tx, capabilities, "worker"));
                    let mut wire_input = input.clone();
                    crate::sessions::prepare_worker_input(&live.capabilities, &mut wire_input);
                    let data = base64::engine::general_purpose::STANDARD.encode(wire_input.encode_to_vec());
                    serde_json::json!({ "op": "update", "data": data })
                },
                std::time::Duration::from_secs(5),
            );
            let reply = async {
                let message = selected_rx.recv().await.unwrap().unwrap();
                let Some(head_msg::Msg::RpcRequest(request)) = message.msg else { panic!("queue RPC") };
                assert!(selected.cancel.is_cancelled());
                assert!(replacement_rx.try_recv().is_err(), "request must not follow the replacement connection");
                let params: serde_json::Value = serde_json::from_slice(&request.params_json).unwrap();
                let data = base64::engine::general_purpose::STANDARD.decode(params["data"].as_str().unwrap()).unwrap();
                let delivered = c6_proto::UserInput::decode(data.as_slice()).unwrap();
                assert_eq!(delivered.prompt, if capable { "expanded mention" } else { "" });
                if !capable {
                    ForkInput::decode(data.as_slice()).expect("selected old worker must not receive string tag 16");
                }
                // A replacement's response cannot settle the selected
                // connection's waiter, even with the same request id.
                replacement.lock().unwrap().as_ref().unwrap().rpc_response(c6_proto::RpcResponse {
                    id: request.id,
                    result_json: br#"{"connection":"replacement"}"#.to_vec(),
                    error: String::new(),
                });
                selected.rpc_response(c6_proto::RpcResponse {
                    id: request.id,
                    result_json: br#"{"connection":"selected"}"#.to_vec(),
                    error: String::new(),
                });
            };
            let (result, ()) = tokio::join!(call, reply);
            assert_eq!(result.unwrap()["connection"], "selected");
            assert_eq!(input.prompt, "expanded mention", "wire gating must leave the saved input intact");
        }
    }

    #[tokio::test]
    async fn complete_target_gate_uses_the_captured_connection_after_replacement() {
        for method in ["move.preflight", "move.write", "move.prepare"] {
            for capable in [false, true] {
                let reg = Registry::new(CancellationToken::new());
                let id = WorkerId::new();
                let (selected_tx, mut selected_rx) = crate::registry::HeadTx::new();
                let (replacement_tx, mut replacement_rx) = crate::registry::HeadTx::new();
                let capabilities = |target| {
                    let mut capabilities = vec![c6_proto::SESSION_MOVE_CAPABILITY.into()];
                    if target {
                        capabilities.push(c6_proto::SESSION_MOVE_TARGET_CAPABILITY.into());
                    }
                    capabilities
                };
                let selected = reg.attach(id, 1, selected_tx, capabilities(capable), "worker").await;
                let replacement = Mutex::new(None);
                let call = reg.call_with_params(
                    id,
                    method,
                    |live| {
                        assert_eq!(live.conn_id, selected.conn_id);
                        // Upgrade or downgrade after capture, before the gate.
                        // Neither capability checks nor sending may follow it.
                        *replacement.lock().unwrap() = Some(reg.attach_inner(id, 2, replacement_tx, capabilities(!capable), "worker"));
                        serde_json::json!({"request": {"cwd": "/selected/checkout"}})
                    },
                    std::time::Duration::from_secs(5),
                );
                if capable {
                    let reply = async {
                        let message = selected_rx.recv().await.unwrap().unwrap();
                        let Some(head_msg::Msg::RpcRequest(request)) = message.msg else { panic!("move RPC") };
                        assert_eq!(request.method, method);
                        assert!(selected.cancel.is_cancelled());
                        assert!(replacement_rx.try_recv().is_err(), "must not send to the downgraded replacement");
                        selected.rpc_response(c6_proto::RpcResponse {
                            id: request.id,
                            result_json: br#"{"connection":"selected"}"#.to_vec(),
                            error: String::new(),
                        });
                    };
                    let (result, ()) = tokio::join!(call, reply);
                    assert_eq!(result.unwrap()["connection"], "selected");
                } else {
                    let error = call.await.unwrap_err();
                    assert!(error.contains("update the destination worker"), "{method}: {error}");
                    assert!(selected_rx.try_recv().is_err(), "old captured worker must receive no request");
                    assert!(replacement_rx.try_recv().is_err(), "must not redirect to the upgraded replacement");
                }
            }
        }
    }

    #[tokio::test]
    async fn legacy_move_and_cleanup_rpcs_do_not_require_complete_target_capability() {
        for method in ["move.preflight", "move.write", "move.prepare", "move.activate", "move.abort", "move.retire"] {
            let reg = Registry::new(CancellationToken::new());
            let id = WorkerId::new();
            let (tx, mut rx) = crate::registry::HeadTx::new();
            let connection = reg.attach(id, 1, tx, vec![c6_proto::SESSION_MOVE_CAPABILITY.into()], "worker").await;
            let params = if matches!(method, "move.activate" | "move.abort" | "move.retire") {
                serde_json::json!({"request": {"cwd": "/selected/checkout"}})
            } else {
                serde_json::json!({"request": {"clone": false}})
            };
            let call = reg.call(id, method, params, std::time::Duration::from_secs(5));
            let reply = async {
                let message = rx.recv().await.unwrap().unwrap();
                let Some(head_msg::Msg::RpcRequest(request)) = message.msg else { panic!("move RPC") };
                assert_eq!(request.method, method);
                connection.rpc_response(c6_proto::RpcResponse { id: request.id, result_json: b"{}".to_vec(), error: String::new() });
            };
            let (result, ()) = tokio::join!(call, reply);
            assert!(result.is_ok(), "{method}: {result:?}");
        }
    }
}
