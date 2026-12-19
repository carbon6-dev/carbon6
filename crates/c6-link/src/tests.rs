use std::time::{Duration, Instant};

use c6_proto::{EphemeralEvent, SessionEventBatch, WorkerMsg, worker_msg};
use futures::FutureExt;
use prost::Message as _;

use super::*;

/// A message with a chosen class, key and size.
#[derive(Clone, Debug, PartialEq)]
struct M {
    class: Class,
    key: &'static str,
    len: usize,
    tag: u32,
    chunk: Option<LinkChunk>,
}

fn m(class: Class, key: &'static str, len: usize, tag: u32) -> M {
    M { class, key, len, tag, chunk: None }
}

impl Message for M {
    fn class(&self) -> Class {
        self.class
    }
    fn key(&self) -> String {
        self.key.into()
    }
    fn wire_len(&self) -> usize {
        self.chunk.as_ref().map_or(self.len, |c| c.data.len())
    }
    fn encode_whole(&self) -> Option<Vec<u8>> {
        Some(vec![self.tag as u8; self.len])
    }
    fn from_chunk(chunk: LinkChunk) -> Self {
        M { class: Class::Bulk, key: "", len: 0, tag: 0, chunk: Some(chunk) }
    }
}

fn pop<T: Send + 'static>(rx: &Receiver<T>) -> Option<T> {
    rx.next().now_or_never().flatten()
}

#[test]
fn control_goes_before_any_queued_data() {
    let (tx, rx) = Outbox::new();
    for i in 0..200 {
        tx.push(m(Class::Bulk, "restore", 64 * 1024, i)).unwrap();
    }
    for i in 0..200 {
        tx.push(m(Class::Durable, "upload", 64 * 1024, i)).unwrap();
    }
    tx.push(m(Class::Control, "", 10, 999)).unwrap();
    assert_eq!(pop(&rx).unwrap().tag, 999, "the control message overtakes 25 MB of data");
}

#[test]
fn guardian_rpc_can_overtake_earlier_machine_telemetry() {
    let (tx, rx) = Outbox::new();
    tx.try_send(WorkerMsg { msg: Some(worker_msg::Msg::MachineSample(c6_proto::MachineSample { sample_json: b"{}".to_vec() })) }).unwrap();
    tx.push(WorkerMsg {
        msg: Some(worker_msg::Msg::HeadCall(c6_proto::HeadCall { method: "build_folders.context".into(), ..Default::default() })),
    })
    .unwrap();
    assert!(matches!(pop(&rx).unwrap().msg, Some(worker_msg::Msg::HeadCall(_))));
    assert!(matches!(pop(&rx).unwrap().msg, Some(worker_msg::Msg::MachineSample(_))));
}

#[test]
fn one_sessions_backlog_does_not_delay_another_session() {
    let (tx, rx) = Outbox::new();
    for i in 0..1000 {
        tx.push(m(Class::Durable, "busy", 64 * 1024, i)).unwrap();
    }
    tx.push(m(Class::Durable, "quiet", 100, 7)).unwrap();
    let first: Vec<_> = (0..3).map(|_| pop(&rx).unwrap()).collect();
    assert!(first.iter().any(|x| x.key == "quiet"), "the quiet session goes out within one round: {first:?}");
}

#[test]
fn interactive_gets_most_of_the_link_but_bulk_still_moves() {
    let (tx, rx) = Outbox::new();
    for i in 0..100 {
        tx.push(m(Class::Bulk, "bulk", 64 * 1024, i)).unwrap();
        tx.push(m(Class::Interactive, "input", 64 * 1024, i)).unwrap();
    }
    let sent: Vec<_> = (0..70).map(|_| pop(&rx).unwrap().class).collect();
    let interactive = sent.iter().filter(|c| **c == Class::Interactive).count();
    let bulk = sent.iter().filter(|c| **c == Class::Bulk).count();
    assert_eq!(interactive + bulk, 70);
    assert!(interactive >= 50 && bulk >= 7, "6:1 weights: {interactive} interactive, {bulk} bulk");
}

#[test]
fn a_flow_keeps_its_order() {
    let (tx, rx) = Outbox::new();
    for i in 0..50 {
        tx.push(m(Class::Durable, "a", 1000 + i as usize * 3000, i)).unwrap();
        tx.push(m(Class::Durable, "b", 500, i)).unwrap();
    }
    let mut next = std::collections::HashMap::new();
    while let Some(x) = pop(&rx) {
        let n = next.entry(x.key).or_insert(0);
        assert_eq!(x.tag, *n, "flow {} out of order", x.key);
        *n += 1;
    }
    assert_eq!(next["a"], 50);
    assert_eq!(next["b"], 50);
}

#[test]
fn large_messages_go_in_pieces_that_interleave_with_other_flows() {
    let (tx, rx) = Outbox::new();
    tx.set_chunking(Some(CHUNK_BYTES));
    tx.push(m(Class::Bulk, "restore", 10 * CHUNK_BYTES + 5, 3)).unwrap();
    tx.push(m(Class::Bulk, "other", 10, 4)).unwrap();
    let mut asm = Reassembler::new(64 * 1024 * 1024);
    let mut whole = None;
    let mut other_at = None;
    let mut n = 0;
    while let Some(x) = pop(&rx) {
        n += 1;
        match x.chunk {
            Some(c) => {
                assert!(c.data.len() <= CHUNK_BYTES);
                if let Some(bytes) = asm.push(c).unwrap() {
                    whole = Some(bytes);
                }
            }
            None => other_at = Some(n),
        }
    }
    assert_eq!(whole.unwrap(), vec![3u8; 10 * CHUNK_BYTES + 5]);
    assert!(other_at.unwrap() <= 6, "the small message did not wait for all eleven pieces: {other_at:?}");
}

#[test]
fn data_in_flight_stays_within_the_window_until_credit_arrives() {
    let (tx, rx) = Outbox::new();
    tx.set_window(Some(256 * 1024));
    for i in 0..10 {
        tx.push(m(Class::Durable, "a", 64 * 1024, i)).unwrap();
    }
    let sent = std::iter::from_fn(|| pop(&rx)).count();
    assert_eq!(sent, 4, "four 64 KiB messages fill a 256 KiB window");
    tx.push(m(Class::Control, "", 1, 99)).unwrap();
    assert_eq!(pop(&rx).unwrap().tag, 99, "control ignores the data window");
    tx.acknowledge(128 * 1024);
    assert_eq!(std::iter::from_fn(|| pop(&rx)).count(), 2);
    tx.acknowledge(u64::MAX);
    assert_eq!(std::iter::from_fn(|| pop(&rx)).count(), 4);
    assert_eq!(tx.stats().in_flight, 4 * 64 * 1024, "credit cannot cover bytes not yet sent");
    tx.acknowledge(u64::MAX);
    assert_eq!(tx.stats().in_flight, 0);
}

#[test]
fn one_oversized_message_still_fits_an_empty_window() {
    let (tx, rx) = Outbox::new();
    tx.set_window(Some(1024));
    tx.push(m(Class::Bulk, "a", 1 << 20, 1)).unwrap();
    tx.push(m(Class::Bulk, "a", 10, 2)).unwrap();
    assert_eq!(pop(&rx).unwrap().tag, 1);
    assert!(pop(&rx).is_none(), "the next one waits for credit");
    tx.acknowledge(1 << 20);
    assert_eq!(pop(&rx).unwrap().tag, 2);
}

#[tokio::test]
async fn a_full_flow_makes_only_its_own_sender_wait() {
    let (tx, rx) = Outbox::new();
    for i in 0..(FLOW_LIMIT / (1024 * 1024)) as u32 {
        tx.send(m(Class::Durable, "full", 1024 * 1024, i)).await.unwrap();
    }
    let mut blocked = Box::pin(tx.send(m(Class::Durable, "full", 10, 100)));
    assert!(blocked.as_mut().now_or_never().is_none(), "the full flow's sender waits");
    assert!(tx.send(m(Class::Durable, "other", 10, 1)).now_or_never().is_some(), "another flow does not");
    assert!(tx.send(m(Class::Control, "", 10, 2)).now_or_never().is_some(), "control never waits");
    assert!(matches!(tx.try_send(m(Class::Durable, "full", 1, 3)), Err(TrySendError::Full(_))));
    while pop(&rx).is_some_and(|x| x.key != "full") {}
    assert!(blocked.as_mut().now_or_never().is_some(), "room in the flow lets it go");
}

#[tokio::test]
async fn room_waits_for_the_whole_data_queue_to_drain_below_a_limit() {
    let (tx, rx) = Outbox::new();
    for (i, key) in ["a", "b", "c"].into_iter().enumerate() {
        tx.send(m(Class::Durable, key, 1000, i as u32)).await.unwrap();
    }
    tx.push(m(Class::Control, "", 5000, 9)).unwrap();
    assert!(tx.room(3001).now_or_never().is_some(), "control does not count");
    let mut waiting = Box::pin(tx.room(2500));
    assert!(waiting.as_mut().now_or_never().is_none(), "separate flows add up");
    while pop(&rx).is_some_and(|x| x.class == Class::Control) {}
    assert!(waiting.as_mut().now_or_never().is_some(), "taking data makes room");
    let mut closing = Box::pin(tx.room(1));
    assert!(closing.as_mut().now_or_never().is_none());
    drop(rx);
    assert!(closing.now_or_never().is_some_and(|r| r.is_err()), "a closed outbox has no room");
}

#[tokio::test]
async fn dropping_the_receiver_closes_the_outbox() {
    let (tx, rx) = Outbox::<M>::new();
    let mut closed = Box::pin(tx.closed());
    assert!(closed.as_mut().now_or_never().is_none());
    drop(rx);
    assert!(closed.now_or_never().is_some());
    assert!(tx.is_closed());
    assert!(tx.push(m(Class::Control, "", 1, 1)).is_err());
    assert!(tx.send(m(Class::Durable, "a", 1, 1)).await.is_err());
}

#[tokio::test]
async fn the_receiver_ends_once_every_sender_is_gone_and_the_queue_is_drained() {
    let (tx, rx) = Outbox::new();
    let tx2 = tx.clone();
    tx.push(m(Class::Durable, "a", 1, 1)).unwrap();
    drop(tx);
    tx2.push(m(Class::Control, "", 1, 2)).unwrap();
    let weak = tx2.downgrade();
    drop(tx2);
    assert!(weak.upgrade().is_none(), "a weak handle does not reopen a finished outbox");
    assert_eq!(rx.next().await.unwrap().tag, 2);
    assert_eq!(rx.next().await.unwrap().tag, 1);
    assert!(rx.next().await.is_none());
}

#[test]
fn coalesced_control_messages_keep_only_the_newest() {
    let (tx, rx) = Outbox::new();
    tx.push_coalesced("credit", m(Class::Control, "", 1, 1)).unwrap();
    tx.push(m(Class::Control, "", 1, 50)).unwrap();
    tx.push_coalesced("credit", m(Class::Control, "", 1, 2)).unwrap();
    assert_eq!(pop(&rx).unwrap().tag, 2, "the newer credit took the older one's place");
    assert_eq!(pop(&rx).unwrap().tag, 50);
    assert!(pop(&rx).is_none());
}

#[tokio::test]
async fn split_streams_carry_control_and_data_separately() {
    use futures::StreamExt;
    let (tx, rx) = Outbox::new();
    tx.push(m(Class::Bulk, "a", 10, 1)).unwrap();
    tx.push(m(Class::Control, "", 10, 2)).unwrap();
    let (control, data) = rx.split();
    let (mut control, mut data) = (Box::pin(control), Box::pin(data));
    assert_eq!(control.next().await.unwrap().tag, 2);
    assert_eq!(data.next().await.unwrap().tag, 1);
    assert!(control.next().now_or_never().is_none(), "nothing more for control");
    drop(tx);
    assert!(control.next().await.is_none());
    assert!(data.next().await.is_none());
}

#[test]
fn wire_messages_take_the_lanes_the_design_gives_them() {
    let ping = WorkerMsg { msg: Some(worker_msg::Msg::Ping(Default::default())) };
    let events = WorkerMsg { msg: Some(worker_msg::Msg::Events(SessionEventBatch { session_id: "s1".into(), ..Default::default() })) };
    let delta = WorkerMsg { msg: Some(worker_msg::Msg::Ephemeral(EphemeralEvent { session_id: "s2".into(), ..Default::default() })) };
    let status =
        WorkerMsg { msg: Some(worker_msg::Msg::HeadCall(c6_proto::HeadCall { method: "update.status".into(), ..Default::default() })) };
    let tool =
        WorkerMsg { msg: Some(worker_msg::Msg::HeadCall(c6_proto::HeadCall { method: "memex.search".into(), ..Default::default() })) };
    assert_eq!(ping.class(), Class::Control);
    assert_eq!(status.class(), Class::Control);
    assert_eq!((events.class(), events.key()), (Class::Durable, "s1".into()));
    assert_eq!((delta.class(), delta.key()), (Class::Durable, "s2".into()), "deltas stay ordered with their events");
    assert_eq!(tool.class(), Class::Interactive);

    use c6_proto::{HeadMsg, head_msg};
    let grant: Result<HeadMsg, tonic::Status> = Ok(HeadMsg { msg: Some(head_msg::Msg::Credential(Default::default())) });
    let command: Result<HeadMsg, tonic::Status> =
        Ok(HeadMsg { msg: Some(head_msg::Msg::Command(c6_proto::SessionCommand { session_id: "s3".into(), ..Default::default() })) });
    let end: Result<HeadMsg, tonic::Status> = Err(tonic::Status::aborted("replaced"));
    assert_eq!(grant.class(), Class::Control);
    assert_eq!(end.class(), Class::Control);
    assert_eq!((command.class(), command.key()), (Class::Interactive, "s3".into()));
}

#[test]
fn chunked_wire_messages_reassemble_to_the_original() {
    let big = WorkerMsg {
        msg: Some(worker_msg::Msg::Events(SessionEventBatch {
            session_id: "s".into(),
            events: (0..64)
                .map(|seq| c6_proto::SessionEvent {
                    seq,
                    kind: Some(c6_proto::session_event::Kind::User(c6_proto::UserMessage {
                        text: "x".repeat(20_000),
                        ..Default::default()
                    })),
                    ..Default::default()
                })
                .collect(),
            ownership_epoch: 3,
        })),
    };
    let (tx, rx) = Outbox::new();
    tx.set_chunking(Some(CHUNK_BYTES));
    tx.push(big.clone()).unwrap();
    let mut asm = Reassembler::new(64 * 1024 * 1024);
    let mut out = None;
    while let Some(WorkerMsg { msg: Some(worker_msg::Msg::Chunk(c)) }) = pop(&rx) {
        out = asm.push(c).unwrap().or(out);
    }
    assert_eq!(WorkerMsg::decode(out.unwrap().as_slice()).unwrap(), big);
}

#[test]
fn reassembly_refuses_more_partial_data_than_the_limit() {
    let mut asm = Reassembler::new(100);
    assert!(asm.push(LinkChunk { stream_id: 1, last: false, data: vec![0; 60] }).unwrap().is_none());
    assert!(asm.push(LinkChunk { stream_id: 2, last: false, data: vec![0; 60] }).is_err());
}

#[test]
fn the_window_follows_the_link_not_the_sender() {
    let t0 = Instant::now();
    let mut w = Window::new();
    assert_eq!(w.bytes(), window::INITIAL_WINDOW);
    w.rtt(Duration::from_millis(30));
    // A link carrying 400 KB/s: 2 × BDP is 24 KB, so the floor applies.
    let mut acked = 0;
    for i in 1..=20 {
        acked += 80_000;
        w.acked(t0 + Duration::from_millis(200 * i), acked);
    }
    assert_eq!(w.bytes(), window::MIN_WINDOW);
    // A fast link: 200 MB/s at 30 ms keeps the window at its ceiling.
    let mut w = Window::new();
    w.rtt(Duration::from_millis(30));
    let mut acked = 0;
    for i in 1..=20 {
        acked += 40_000_000;
        w.acked(t0 + Duration::from_millis(200 * i), acked);
    }
    assert_eq!(w.bytes(), window::MAX_WINDOW);
    // In between: 10 MB/s at 100 ms, 2 MB in flight.
    let mut w = Window::new();
    w.rtt(Duration::from_millis(100));
    let mut acked = 0;
    for i in 1..=40 {
        acked += 2_000_000;
        w.acked(t0 + Duration::from_millis(200 * i), acked);
    }
    let bytes = w.bytes();
    assert!((1_900_000..=2_100_000).contains(&bytes), "{bytes}");
}

#[tokio::test]
async fn control_moves_to_a_bound_control_stream_and_back_when_it_ends() {
    use futures::StreamExt;
    let (tx, rx) = Outbox::new();
    let mut attach = Box::pin(rx.clone().into_stream());
    tx.push(m(Class::Control, "", 1, 1)).unwrap();
    assert_eq!(attach.next().await.unwrap().tag, 1, "unbound: control goes on the attach stream");

    let binding = rx.bind_control();
    let mut control = Box::pin(rx.clone().control_stream(binding));
    tx.push(m(Class::Control, "", 1, 2)).unwrap();
    tx.push(m(Class::Durable, "a", 1, 3)).unwrap();
    assert_eq!(attach.next().await.unwrap().tag, 3, "bound: the attach stream carries data alone");
    assert!(attach.next().now_or_never().is_none());
    assert_eq!(control.next().await.unwrap().tag, 2);

    drop(control);
    tx.push(m(Class::Control, "", 1, 4)).unwrap();
    assert_eq!(attach.next().await.unwrap().tag, 4, "the control connection ended: control falls back");
}
