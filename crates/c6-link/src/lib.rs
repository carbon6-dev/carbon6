//! Outbound queues for the head–worker link (docs/control-plane.md).
//!
//! An [`Outbox`] keeps control messages apart from session data. Control
//! goes out first, always, from its own queue, and on a peer that speaks
//! `control_plane_v1` over its own connection. Data is scheduled by weighted
//! deficit round robin across classes and, within a class, across sessions,
//! so no session's backlog delays another session's messages. Large data
//! messages go out in chunks that can be preempted between pieces, and the
//! bytes in flight stay within a window the receiver's credit replenishes.

mod classify;
mod reassemble;
mod window;

use std::collections::{HashMap, VecDeque};
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use c6_proto::LinkChunk;
use futures::Stream;
use tokio::sync::Notify;

pub use classify::head_msg_class;
pub use reassemble::{Reassembler, TooLarge};
pub use window::Window;

/// What a message is to the scheduler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// Never waits behind data (docs/control-plane.md §3.1).
    Control,
    /// Blocks someone now: session input, replies a turn or the UI waits on.
    Interactive,
    /// Must arrive, in order per session: events, acks, rejections.
    Durable,
    /// Large or background transfers.
    Bulk,
}

/// A message the outbox can schedule.
pub trait Message: Sized + Send + 'static {
    fn class(&self) -> Class;
    /// Fairness key: the session the message belongs to, or its purpose.
    /// Messages with one key and class keep their order.
    fn key(&self) -> String;
    fn wire_len(&self) -> usize;
    /// The message encoded whole, for chunking; `None` if it cannot be chunked.
    fn encode_whole(&self) -> Option<Vec<u8>>;
    fn from_chunk(chunk: LinkChunk) -> Self;
}

/// Bytes a flow gets per round; a class gets its weight times this.
const QUANTUM: i64 = 64 * 1024;
/// Interactive, Durable, Bulk.
const WEIGHTS: [i64; 3] = [6, 3, 1];
/// Data pieces on a data_plane_v1 stream.
pub const CHUNK_BYTES: usize = 256 * 1024;
/// A sender of one flow waits once this much of it is queued.
pub const FLOW_LIMIT: usize = 4 * 1024 * 1024;
/// A control message that waited longer than this is logged.
const CONTROL_WAIT_WARNING: Duration = Duration::from_secs(1);

pub struct Closed<T>(pub T);

impl<T> std::fmt::Debug for Closed<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Closed(..)")
    }
}

impl<T> std::fmt::Debug for TrySendError<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            TrySendError::Full(_) => "Full(..)",
            TrySendError::Closed(_) => "Closed(..)",
        })
    }
}

pub enum TrySendError<T> {
    /// This message's flow already has `FLOW_LIMIT` queued.
    Full(T),
    Closed(T),
}

struct Item<T> {
    msg: T,
    len: usize,
    at: Instant,
    coalesce: Option<&'static str>,
}

struct Flow<T> {
    items: VecDeque<Item<T>>,
    bytes: usize,
    deficit: i64,
}

#[derive(Default)]
struct Lane<T> {
    flows: HashMap<String, Flow<T>>,
    order: VecDeque<String>,
    deficit: i64,
}

impl<T> Lane<T> {
    fn new() -> Self {
        Self { flows: HashMap::new(), order: VecDeque::new(), deficit: 0 }
    }

    fn push(&mut self, key: String, item: Item<T>) {
        let flow = self.flows.entry(key.clone()).or_insert_with(|| Flow { items: VecDeque::new(), bytes: 0, deficit: 0 });
        if flow.items.is_empty() {
            self.order.push_back(key);
        }
        flow.bytes += item.len;
        flow.items.push_back(item);
    }

    /// Picks the flow whose turn it is (deficit round robin) and returns
    /// its head's length, leaving it at the front of `order`.
    fn select(&mut self) -> Option<usize> {
        let rounds = self.order.len() * 2 + 2;
        for _ in 0..rounds {
            let key = self.order.front()?;
            let flow = self.flows.get_mut(key).expect("ordered flows exist");
            let len = flow.items.front().expect("ordered flows are non-empty").len;
            if flow.deficit >= len as i64 {
                return Some(len);
            }
            flow.deficit += QUANTUM;
            self.order.rotate_left(1);
        }
        // Items larger than every flow's deficit (unchunked legacy streams):
        // progress beats exact fairness.
        let key = self.order.front()?;
        let len = self.flows[key].items.front().expect("ordered flows are non-empty").len;
        self.flows.get_mut(key).expect("ordered flows exist").deficit = len as i64;
        Some(len)
    }

    fn pop_selected(&mut self) -> Item<T> {
        let key = self.order.front().expect("selected").clone();
        let flow = self.flows.get_mut(&key).expect("ordered flows exist");
        let item = flow.items.pop_front().expect("selected flows are non-empty");
        flow.bytes -= item.len;
        flow.deficit -= item.len as i64;
        if flow.items.is_empty() {
            self.flows.remove(&key);
            self.order.pop_front();
        }
        item
    }

    fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    fn oldest(&self) -> Option<Instant> {
        self.flows.values().filter_map(|f| f.items.front().map(|i| i.at)).min()
    }
}

struct State<T> {
    control: VecDeque<Item<T>>,
    lanes: [Lane<T>; 3],
    cursor: usize,
    chunk: Option<usize>,
    /// Bytes allowed in flight; `u64::MAX` without flow control.
    window: u64,
    sent: u64,
    acked: u64,
    next_stream: u64,
    data_bytes: usize,
    /// The receiving end is gone.
    closed: bool,
    /// Live control streams: while any is bound, control leaves only through
    /// them and the attach stream carries data alone.
    control_binds: usize,
}

struct Shared<T> {
    state: Mutex<State<T>>,
    /// Something to send, credit, or the end.
    ready: Notify,
    /// Data left a queue, or the outbox closed.
    space: Notify,
    senders: AtomicUsize,
    /// Queued bytes in one flow at which its senders wait.
    flow_limit: usize,
}

/// The sending side. Clones share the queues; the receiver ends once every
/// clone is dropped and the queues are empty.
pub struct Outbox<T: Message> {
    shared: Arc<Shared<T>>,
}

/// A handle that does not keep the outbox open.
pub struct WeakOutbox<T: Message> {
    shared: Weak<Shared<T>>,
}

impl<T: Message> std::fmt::Debug for WeakOutbox<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WeakOutbox")
    }
}

impl<T: Message> std::fmt::Debug for Outbox<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Outbox").field("stats", &self.stats()).finish()
    }
}

impl<T: Message> Clone for WeakOutbox<T> {
    fn clone(&self) -> Self {
        Self { shared: self.shared.clone() }
    }
}

impl<T: Message> WeakOutbox<T> {
    pub fn upgrade(&self) -> Option<Outbox<T>> {
        let shared = self.shared.upgrade()?;
        // Only revive an outbox some sender still holds open.
        let mut n = shared.senders.load(Ordering::Acquire);
        loop {
            if n == 0 {
                return None;
            }
            match shared.senders.compare_exchange(n, n + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Some(Outbox { shared }),
                Err(now) => n = now,
            }
        }
    }
}

impl<T: Message> Clone for Outbox<T> {
    fn clone(&self) -> Self {
        self.shared.senders.fetch_add(1, Ordering::AcqRel);
        Self { shared: self.shared.clone() }
    }
}

impl<T: Message> Drop for Outbox<T> {
    fn drop(&mut self) {
        if self.shared.senders.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.shared.ready.notify_waiters();
        }
    }
}

/// Queue sizes and ages, for logs and the Activity page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub control_queued: usize,
    pub data_queued_bytes: usize,
    pub oldest_control: Option<Duration>,
    pub oldest_data: Option<Duration>,
    pub in_flight: u64,
    pub window: Option<u64>,
    pub sent: u64,
}

impl<T: Message> Outbox<T> {
    pub fn new() -> (Self, Receiver<T>) {
        Self::with_flow_limit(FLOW_LIMIT)
    }

    /// An outbox whose flows count as full at `limit` queued bytes (tests:
    /// 1 makes a flow hold one message, like a channel of capacity one).
    pub fn with_flow_limit(limit: usize) -> (Self, Receiver<T>) {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                control: VecDeque::new(),
                lanes: [Lane::new(), Lane::new(), Lane::new()],
                cursor: 0,
                chunk: None,
                window: u64::MAX,
                sent: 0,
                acked: 0,
                next_stream: 1,
                data_bytes: 0,
                closed: false,
                control_binds: 0,
            }),
            ready: Notify::new(),
            space: Notify::new(),
            senders: AtomicUsize::new(1),
            flow_limit: limit.max(1),
        });
        (Self { shared: shared.clone() }, Receiver { guard: Arc::new(ReceiverGuard(shared)) })
    }

    /// Queues a message without waiting, whatever its flow holds.
    pub fn push(&self, msg: T) -> Result<(), Closed<T>> {
        let class = msg.class();
        self.enqueue(msg, class, None)
    }

    /// Queues a message on the control lane whatever its class (a reply goes
    /// on the lane its request came on).
    pub fn push_control(&self, msg: T) -> Result<(), Closed<T>> {
        self.enqueue(msg, Class::Control, None)
    }

    /// Queues a control message that replaces an unsent one with the same
    /// `kind` (credit, liveness: only the newest matters).
    pub fn push_coalesced(&self, kind: &'static str, msg: T) -> Result<(), Closed<T>> {
        self.enqueue(msg, Class::Control, Some(kind))
    }

    /// Queues a message, first waiting while its flow has `FLOW_LIMIT`
    /// queued. Control never waits.
    pub async fn send(&self, msg: T) -> Result<(), Closed<T>> {
        let class = msg.class();
        if class != Class::Control {
            let key = msg.key();
            loop {
                let mut space = pin!(self.shared.space.notified());
                space.as_mut().enable();
                {
                    let st = self.shared.state.lock().unwrap();
                    if st.closed {
                        return Err(Closed(msg));
                    }
                    if flow_bytes(&st, class, &key) < self.shared.flow_limit {
                        break;
                    }
                }
                space.await;
            }
        }
        self.enqueue(msg, class, None)
    }

    /// Waits until fewer than `limit` data bytes are queued in all, so a
    /// sender with a large backlog reads its next piece only once the link
    /// takes the last. Err once the outbox closed.
    pub async fn room(&self, limit: usize) -> Result<(), Closed<()>> {
        loop {
            let mut space = pin!(self.shared.space.notified());
            space.as_mut().enable();
            {
                let st = self.shared.state.lock().unwrap();
                if st.closed {
                    return Err(Closed(()));
                }
                if st.data_bytes < limit {
                    return Ok(());
                }
            }
            space.await;
        }
    }

    pub fn try_send(&self, msg: T) -> Result<(), TrySendError<T>> {
        let class = msg.class();
        if class != Class::Control {
            let st = self.shared.state.lock().unwrap();
            if !st.closed && flow_bytes(&st, class, &msg.key()) >= self.shared.flow_limit {
                return Err(TrySendError::Full(msg));
            }
        }
        self.enqueue(msg, class, None).map_err(|Closed(m)| TrySendError::Closed(m))
    }

    fn enqueue(&self, msg: T, class: Class, coalesce: Option<&'static str>) -> Result<(), Closed<T>> {
        let mut st = self.shared.state.lock().unwrap();
        if st.closed {
            return Err(Closed(msg));
        }
        let len = msg.wire_len();
        let at = Instant::now();
        match class {
            Class::Control => {
                if let Some(kind) = coalesce
                    && let Some(old) = st.control.iter_mut().find(|i| i.coalesce == Some(kind))
                {
                    old.msg = msg;
                    old.len = len;
                } else {
                    st.control.push_back(Item { msg, len, at, coalesce });
                }
            }
            class => {
                let lane = lane_index(class);
                let key = msg.key();
                // Encode only what is too large to go whole.
                let whole = match st.chunk.filter(|max| len > *max) {
                    Some(max) => msg.encode_whole().map(|bytes| (max, bytes)),
                    None => None,
                };
                match whole {
                    Some((max, bytes)) => {
                        let stream_id = st.next_stream;
                        st.next_stream += 1;
                        let pieces: Vec<&[u8]> = bytes.chunks(max).collect();
                        let n = pieces.len();
                        for (i, piece) in pieces.into_iter().enumerate() {
                            let piece = T::from_chunk(LinkChunk { stream_id, last: i + 1 == n, data: piece.to_vec() });
                            let len = piece.wire_len();
                            st.data_bytes += len;
                            st.lanes[lane].push(key.clone(), Item { msg: piece, len, at, coalesce: None });
                        }
                    }
                    None => {
                        st.data_bytes += len;
                        st.lanes[lane].push(key, Item { msg, len, at, coalesce: None });
                    }
                }
            }
        }
        drop(st);
        self.shared.ready.notify_waiters();
        Ok(())
    }

    /// Splits data messages larger than `max` from now on (data_plane_v1 peers).
    pub fn set_chunking(&self, max: Option<usize>) {
        self.shared.state.lock().unwrap().chunk = max;
    }

    /// Limits data bytes in flight; `None` for no limit.
    pub fn set_window(&self, window: Option<u64>) {
        self.shared.state.lock().unwrap().window = window.unwrap_or(u64::MAX);
        self.shared.ready.notify_waiters();
    }

    /// The peer has received `received` data bytes in total.
    pub fn acknowledge(&self, received: u64) {
        let mut st = self.shared.state.lock().unwrap();
        st.acked = st.acked.max(received.min(st.sent));
        drop(st);
        self.shared.ready.notify_waiters();
    }

    pub fn is_closed(&self) -> bool {
        self.shared.state.lock().unwrap().closed
    }

    /// Waits until the receiving end is gone.
    pub async fn closed(&self) {
        loop {
            let mut space = pin!(self.shared.space.notified());
            space.as_mut().enable();
            if self.is_closed() {
                return;
            }
            space.await;
        }
    }

    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    pub fn downgrade(&self) -> WeakOutbox<T> {
        WeakOutbox { shared: Arc::downgrade(&self.shared) }
    }

    pub fn stats(&self) -> Stats {
        let st = self.shared.state.lock().unwrap();
        let now = Instant::now();
        Stats {
            control_queued: st.control.len(),
            data_queued_bytes: st.data_bytes,
            oldest_control: st.control.front().map(|i| now - i.at),
            oldest_data: st.lanes.iter().filter_map(Lane::oldest).min().map(|at| now - at),
            in_flight: st.sent - st.acked,
            window: (st.window != u64::MAX).then_some(st.window),
            sent: st.sent,
        }
    }
}

fn lane_index(class: Class) -> usize {
    match class {
        Class::Interactive => 0,
        Class::Durable => 1,
        Class::Bulk => 2,
        Class::Control => unreachable!("control has its own queue"),
    }
}

fn flow_bytes<T>(st: &State<T>, class: Class, key: &str) -> usize {
    st.lanes[lane_index(class)].flows.get(key).map_or(0, |f| f.bytes)
}

impl<T> State<T> {
    fn pop_control(&mut self) -> Option<T> {
        let item = self.control.pop_front()?;
        let waited = item.at.elapsed();
        if waited > CONTROL_WAIT_WARNING {
            tracing::warn!(waited_ms = waited.as_millis() as u64, "a control message waited to be sent");
        }
        Some(item.msg)
    }

    fn pop_data(&mut self) -> Option<T> {
        for _ in 0..6 {
            let i = self.cursor;
            if self.lanes[i].is_empty() {
                self.lanes[i].deficit = 0;
                self.cursor = (i + 1) % 3;
                continue;
            }
            if self.lanes[i].deficit <= 0 {
                self.lanes[i].deficit += WEIGHTS[i] * QUANTUM;
            }
            let len = self.lanes[i].select()? as u64;
            let in_flight = self.sent - self.acked;
            // One message always fits an empty window, however large.
            if in_flight > 0 && in_flight + len > self.window {
                return None;
            }
            let item = self.lanes[i].pop_selected();
            self.lanes[i].deficit -= item.len as i64;
            if self.lanes[i].deficit <= 0 {
                self.cursor = (i + 1) % 3;
            }
            self.sent += item.len as u64;
            self.data_bytes -= item.len;
            return Some(item.msg);
        }
        None
    }

    fn data_empty(&self) -> bool {
        self.lanes.iter().all(Lane::is_empty)
    }
}

struct ReceiverGuard<T>(Arc<Shared<T>>);

impl<T> Drop for ReceiverGuard<T> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().closed = true;
        self.0.space.notify_waiters();
        self.0.ready.notify_waiters();
    }
}

/// The receiving side: what the connection writes. Dropping it (every
/// clone) closes the outbox.
pub struct Receiver<T> {
    guard: Arc<ReceiverGuard<T>>,
}

impl<T> Clone for Receiver<T> {
    fn clone(&self) -> Self {
        Self { guard: self.guard.clone() }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Take {
    Control,
    Data,
    Any,
    /// The attach stream: everything until a control stream binds, then data.
    Attach,
}

/// Holds control traffic on a control stream; dropping it (the control
/// connection ended) sends control back over the attach stream.
pub struct ControlBinding<T> {
    shared: Arc<Shared<T>>,
}

impl<T> Drop for ControlBinding<T> {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().control_binds -= 1;
        self.shared.ready.notify_waiters();
    }
}

impl<T: Send + 'static> Receiver<T> {
    async fn take(&self, take: Take) -> Option<T> {
        let shared = &self.guard.0;
        loop {
            let mut ready = pin!(shared.ready.notified());
            ready.as_mut().enable();
            {
                let mut st = shared.state.lock().unwrap();
                let take = match take {
                    Take::Attach if st.control_binds > 0 => Take::Data,
                    Take::Attach => Take::Any,
                    take => take,
                };
                if take != Take::Data
                    && let Some(m) = st.pop_control()
                {
                    return Some(m);
                }
                if take != Take::Control
                    && let Some(m) = st.pop_data()
                {
                    drop(st);
                    shared.space.notify_waiters();
                    return Some(m);
                }
                let empty = match take {
                    Take::Control => st.control.is_empty(),
                    Take::Data => st.data_empty(),
                    Take::Any | Take::Attach => st.control.is_empty() && st.data_empty(),
                };
                if empty && shared.senders.load(Ordering::Acquire) == 0 {
                    return None;
                }
            }
            ready.await;
        }
    }

    /// The next message if one can go now: control first, then data.
    pub fn try_next(&self) -> Option<T> {
        let shared = &self.guard.0;
        let mut st = shared.state.lock().unwrap();
        if let Some(m) = st.pop_control() {
            return Some(m);
        }
        let m = st.pop_data()?;
        drop(st);
        shared.space.notify_waiters();
        Some(m)
    }

    /// `mpsc::Receiver::recv`'s shape, for code and tests written against it.
    pub async fn recv(&mut self) -> Option<T> {
        self.next().await
    }

    /// `mpsc::Receiver::try_recv`'s shape: `Err(())` when nothing can go now.
    #[allow(clippy::result_unit_err)]
    pub fn try_recv(&mut self) -> Result<T, ()> {
        self.try_next().ok_or(())
    }

    /// The next message: control first, then data.
    pub async fn next(&self) -> Option<T> {
        self.take(Take::Any).await
    }

    pub async fn next_control(&self) -> Option<T> {
        self.take(Take::Control).await
    }

    pub async fn next_data(&self) -> Option<T> {
        self.take(Take::Data).await
    }

    /// The attach stream: everything, control first, until a control stream
    /// binds; then only data (docs/control-plane.md §3).
    pub fn into_stream(self) -> impl Stream<Item = T> + Send + 'static {
        futures::stream::unfold(self, |rx| async move { rx.take(Take::Attach).await.map(|m| (m, rx)) })
    }

    /// Moves control traffic to a control stream for as long as the binding lives.
    pub fn bind_control(&self) -> ControlBinding<T> {
        let shared = self.guard.0.clone();
        shared.state.lock().unwrap().control_binds += 1;
        shared.ready.notify_waiters();
        ControlBinding { shared }
    }

    /// A control stream holding `binding`: it ends when every sender is gone,
    /// and dropping it releases the binding.
    pub fn control_stream(self, binding: ControlBinding<T>) -> impl Stream<Item = T> + Send + 'static {
        futures::stream::unfold((self, binding), |(rx, binding)| async move { rx.next_control().await.map(|m| (m, (rx, binding))) })
    }

    /// Control and data as separate streams (control_plane_v1).
    pub fn split(self) -> (impl Stream<Item = T> + Send + 'static, impl Stream<Item = T> + Send + 'static) {
        let data = self.clone();
        (
            futures::stream::unfold(self, |rx| async move { rx.next_control().await.map(|m| (m, rx)) }),
            futures::stream::unfold(data, |rx| async move { rx.next_data().await.map(|m| (m, rx)) }),
        )
    }
}

#[cfg(test)]
mod tests;
