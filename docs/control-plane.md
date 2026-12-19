# A control plane sessions cannot block

Status: built (2026-11-28); §12 lists where the build differs from this
design and what is left. Supersedes the "control lane" claim in
docs/restarts.md §1 and, for lazy_specs_v1 workers, the attach/broadcast
delivery in docs/session-specs.md §Delivery.

Two promises:
1. **Control messages are never behind session work.** Pings, credentials, restart notices,
   configuration invalidations and session interrupts reach the other side
   within one network round trip plus milliseconds. This holds whatever any
   session is uploading, restoring or refreshing, and however slow the link.
2. **Session state transfer scales with activity, not inventory.** Attaching,
   restarting or editing a setting costs work in proportion to the sessions
   that actually run. It does not grow with the number of journals a worker
   holds; thousands of idle sessions cost nothing.

## 1. Why: the 2026-11-28 incident

The `dev` worker (691 unarchived sessions) dropped its head link every ~5
minutes for hours. Each drop failed model calls with "timed out waiting for
credentials from the head", killed the head's sync kit jobs, and reconnected
into the same state. The head logged `secret given` within a second of each
request; the worker re-asked every 15 s and never saw an answer. Both
processes were idle. The link was the Mac on a remote network: direct
Tailscale, ~30 ms RTT, a few hundred KB/s. On c6h, up to 1 MB sat in the head's
socket toward `tailscaled` and another ~400 KB inside `tailscaled`.

The design has head-of-line blocking at every layer. Each item below is
enough on its own to delay control traffic behind session traffic:

| Layer | Where | What blocks |
| --- | --- | --- |
| Head outbound queue | `hub.rs` `mpsc::channel(OUTBOUND_CAPACITY=1024)` | Pongs (`try_send`, **dropped** when full) and credential grants (`send().await`) share one FIFO with spec refreshes, notice-limit updates, replayed commands, restores and acks. |
| Head reader | `serve_worker` awaits `work.send(m)` (capacity 4) | While `ordered_work` is still inside `refresh_attached_specs`, four uploaded batches stop the head reading the stream at all, so pings and credential requests go unread. |
| Head attach | `refresh_attached_specs`, `refresh_notice_limits` | Every attach builds and sends a full `CreateSession` for **every** unarchived session (691), plus an `UpdateNoticeLimits` for each, all before replay. Every settings mutation (`refresh_specs`) does the same for every session on every worker. |
| Worker outbound queue | `conn.rs` `mpsc::channel(64)` | Credential requests `send().await` behind upload batches of up to 32 MB (`UPLOAD_BYTES`). Pings, ephemeral events and **rejections** use `try_send` and are silently dropped when full. |
| Worker read loop | Ack arm awaits `journal.set_acked_owned` | It shares the journal's single SQLite connection (`max_connections(1)`) with uploads (1–2.5 s reads) and actor loads. |
| Worker attach | `refresh_spec_for` → `self.actor(id).await` | Each refresh **loads an actor**: the full event history from the 1.5 GB journal, plus tools, for every one of 691 sessions, serially in the command task. |
| Transport | One TCP connection through `tailscale serve` | Kernel send buffers and `tailscaled`'s per-flow buffer hold hundreds of KB to MB of bulk bytes ahead of any control frame, whatever the application does. |

Prioritising "pong and grant" inside the existing queue fixes one row.
This design fixes all of them structurally.

## 2. Principles

1. **Separate the planes physically.** Control and session data never share a
   queue, a reader loop, a writer, a TCP connection, a SQLite connection or a
   lock. Prioritising within a shared queue is not enough: bytes already in a
   socket or a proxy cannot be reordered.
2. **Readers never wait.** A reader loop only decodes and dispatches. Anything
   that can wait (database, actor mailbox, bounded queue, global lock) runs
   elsewhere. Backpressure is explicit flow control, never a stalled reader.
3. **Bounded bytes in flight.** Each side controls how much session data is
   queued in the network. Keeping that near the bandwidth-delay product keeps
   path queues short, so control round trips stay near base RTT even on a
   saturated link.
4. **Fairness across sessions.** One session's restore, history or upload
   cannot delay another session's input or interrupt.
5. **Lazy, revisioned state.** The head sends tiny invalidations; workers pull
   what a session needs at the moment it needs it. Nothing is pushed for
   sessions that are not running.
6. **Measured.** Every queue reports depth in bytes and the age of its oldest
   item. A stalled lane is a visible metric, not an inference from timeouts.

## 3. Transport: two connections

Each worker holds two mTLS HTTP/2 connections to the same worker port. Both
present the same certificate, and the head binds them by worker id and the
link epoch issued in `Welcome`.

- **Control connection**: one bidirectional `Control` stream. Every message on
  it is at most 64 KiB, enforced by the codec on both sides; a larger message
  is a bug, not a slow path. It carries nothing whose size grows with session
  count or session history.
- **Data connection**: one bidirectional `Sessions` stream carrying all session
  traffic, scheduled as described in §4. It also carries the existing `Pty`
  RPC, which stays a separate HTTP/2 stream for now.

Why two TCP connections rather than two streams on one: HTTP/2 isolates
per-stream windows, but every stream shares the kernel's send buffer and
`tailscaled`'s per-flow buffer. A second connection is a second flow, so
control bytes never queue behind data bytes in either. The only queue they
still share is the tunnel/path bottleneck itself; §4.3 keeps that short.

Socket options on data connections: `TCP_NOTSENT_LOWAT` at about 64 KiB on
Linux and macOS, so unsent bytes stay in the application scheduler, where
they can be reordered, instead of in the kernel. Control connections set
`TCP_NODELAY`.

### 3.1 What is control

| Direction | Message | Notes |
| --- | --- | --- |
| W→H | `Hello` (lean, §5.1), `Ping` | A ping carries a liveness delta, not the full report (§6.2). |
| H→W | `Welcome`, `Pong` | The reader answers pongs inline through the control writer, never via a queue that can fill. |
| W→H / H→W | `CredentialRequest` / `CredentialGrant` | In flight is capped at 64 per worker, as today. |
| H→W | `RestartExpected`, `ConfigChanged { rev }` | Invalidation only, coalesced to at most one per second (§5.2). |
| H→W | `SessionSignal { session, epoch, command_id, kind }` for today's `Interrupt` and `StopTask` commands | Applied immediately via the actor's cancellation token. Idempotent, fenced by epoch and command id. The same command still flows through the data plane in order as the durable record; the worker applies whichever copy arrives first and ignores the other. |
| W→H / H→W | `HeadCall` / `HeadCallReply` for a declared control set | `update.status`, `disk.pressure`, `session.guard`, `session.recovery_status`. The set is a static table in `c6-proto`, not decided per call. |
| H→W | `RpcRequest` for `kit.cancel`, `kit.status` | Replies are small. |
| both | `LaneStatus` | Data-plane credits and health (§4.3, §6.3). |

Everything else is data: events, acks, commands, restores, spec snapshots,
RPCs such as `fs.*`, `git.*`, `kit.job` and `imports.append`, and ephemeral
streaming output.

### 3.2 Control handling rules

- Head and worker control readers never await anything but the socket.
  Handlers either run synchronously in memory, or are spawned with their own
  timeout and reply through the control writer.
- Control handlers never touch the worker journal, actor mailboxes (a signal
  uses a cancellation token held in the session registry), or head database
  writes.
- Head control reads (credential authorization, guard) use a **reserved read
  connection** in the head's SQLite pool (`max_connections(8)` today). That
  way ingest, refresh and delivery can never use all eight connections while
  a credential waits.
- The head's `liveness::report` moves off the reader. The reader stores the
  latest report in a per-worker slot (latest wins), and a task applies it
  under `liveness_commit`.
- The control writer is a small priority queue. Pongs and grants are never
  dropped. Liveness deltas are coalescible: a newer one replaces an unsent one.

## 4. Data plane: scheduled, chunked, credit-based

Transport credit and control pongs do not prove event persistence. The worker
supervises both replication tasks per attach and independently bounds time
without journal ack progress (see [liveness](liveness.md#worker-journal-health)).
It retries scans even without another append. On reconnect only durable
positions survive: the per-epoch sent cursor is discarded. Uploads pipeline
up to 1,024 events per session per pass, subject to the encoded byte bound
(one oversized event goes alone). The head acknowledges each committed batch
cumulatively; the worker coalesces queued acks into a single transaction.

An unregistered local child can still reach the head for configuration. A
failed pull gates further requests for 5, 10, 20, then 30 seconds, even on
mailbox activity. A new configuration generation can retry immediately.
TaskOutput explains when the child's registration is waiting on event upload.

### 4.1 Framing

Data-plane messages larger than 256 KiB are split into `Chunk { stream_id,
seq, last, bytes }` frames by the sender and reassembled by the receiver. A
32 MB upload batch or a large restore occupies the wire one chunk at a time
and can be preempted between chunks. `UPLOAD_BYTES` drops to 1 MiB per batch.
Batching remains, but big transfers no longer move as one indivisible message.

### 4.2 Scheduler

Each side runs one sender task for the `Sessions` stream with three classes:

| Class | Contents | Policy |
| --- | --- | --- |
| Interactive | Session input commands, spec pulls blocking a turn (§5.3), replies to UI RPCs (`fs.*`, `git.*`), ephemeral output | Strict priority, limited by a token bucket (by default at most 70% of credit) so it cannot starve the others. |
| Durable | Event uploads, acks, other commands, rejections | Deficit round robin with Bulk, weight 3. |
| Bulk | Restores, background spec revalidation, history/imports, `kit.job` files, large RPC results | Weight 1. |

Within a class, deficit round robin runs over **sessions**: the key is the
session id, or the purpose for non-session traffic. A session with a 200 MB
restore gets its fair share, not the wire. Ephemeral events coalesce per
session: unsent text deltas merge, and nothing is silently dropped. Rejections
become Durable and are never dropped. Today both use `try_send` and are lost
when the queue is full.

Ordering guarantee: per session and per class, FIFO; across sessions, none.
Durable messages for one session never overtake each other, and a session's
Interactive input is fenced by the command seq it carries, as today.

### 4.3 Flow control

Application-level credits replace "the reader stops reading":

- The receiver grants byte credits per class over the control connection
  (`LaneStatus.credits`) as it drains its queues. The sender never has more
  unacknowledged bytes in flight than granted.
- **Per-session windows** inside Durable and Bulk work like HTTP/2 stream
  windows. If the head's ingest queue for session X is full (a slow
  transaction, a busy database), it withholds X's window. The worker
  scheduler skips X and keeps serving everyone else.
- The total window is sized from measured control-lane RTT and data-lane
  goodput: about 2× the bandwidth-delay product, with a minimum of 256 KiB and
  a maximum of 8 MiB. On the Mac's link (30 ms, ~400 KB/s) that is about
  256 KiB in flight instead of megabytes. Path queues stay short, and control
  RTT on the shared tunnel stays near the base RTT.

## 5. Lazy, revisioned session state

### 5.1 Lean attach

`Hello` today lists a cursor for every journal (691) and `Welcome` returns acks
for each. Instead:

- `Hello.sessions` lists only journals with **unacked events**, the uploader's
  real work list.
- `Hello.inventory { count, digest }`: an order-independent hash of (session
  id, epoch, last seq) over all journals. If the head's view differs, it asks
  for the full inventory in pages on the Bulk class, in the background.
  Nothing waits on it. A lost cache is still caught when a command is
  rejected as "unknown session on this worker", as today.
- `Hello.applied_command_seq`: the highest command seq the worker durably
  applied. Replay starts there instead of at 0 on every connection.

### 5.2 Configuration revisions instead of snapshot floods

Head:
- A persisted monotonic `config_rev`. Every mutation hook that calls
  `refresh_specs` today bumps it instead. The hooks are settings, prompts,
  secrets, connections, memories, app lifecycle, realms/grants, labels and
  collections.
- On a bump, the head sends `ConfigChanged { rev }` on every control
  connection: one tiny message per worker, coalesced. It computes nothing per
  session.
- `refresh_attached_specs`, the attach call to `refresh_notice_limits`, and the
  inline refresh of `Input`, `DelegationEnded` and `ReleaseNotices` in
  `deliver_pending` are removed. Notice limits are already derived spec
  fields (tags 23–24, 37–44, 51–52) and arrive with the spec.
  `Create`/`Restore` keep their inline full spec.

Worker, per session:
- `spec_digest`: a hash of the canonical encoding of the installed derived
  snapshot (the `apply_derived` allowlist).
- `validated: (link_epoch, rev)`.
- The session **needs validation** if `validated.link_epoch` is not the current
  link epoch, or if `validated.rev` is below the newest `config_rev` it has heard.

### 5.3 Pull before a turn, never before need

- Before an actor starts a turn, including a recovered turn, notice release,
  delegation result or queued input, it checks whether it needs validation. If
  so, it sends `SpecPull { session, epoch, have_digest }` on the
  **Interactive** class and waits. Only that session waits. The worker-wide
  `SpecsReady` gate and `config_generation` release are replaced by this
  per-session gate.
- The head answers `SpecCurrent { rev }` if the digest matches, or `SpecSnapshot
  { rev, derived }`. It caches digests by (session id, rev, session-row
  version), so a hit costs no `session_config` build. The **first pull per
  link epoch** bypasses the cache, which keeps today's guarantee that
  reattaching observes direct database writes.
- An unknown or owner/epoch-unroutable session returns a retryable error, not
  a successful empty snapshot. A worker-local child's interactive pull can
  overtake admission of its `Started` journal record; its first turn must wait
  for the saved identity and its own authorized policy. Intentionally excluded
  observed/head-assistant conversations retain their no-refresh behavior.
- Background revalidation: only **loaded actors** pull, at quiet boundaries, on
  the Bulk class, a few at a time. This is what keeps Claude Code's quiet
  relaunch (session-specs §Claude Code) prompt for warm sessions.
- **Dormant sessions are never loaded for configuration.** `refresh_spec_for`
  no longer calls `actor()`. A dormant session validates when it next runs.
  This removes the 691 full-history loads at every restart.
- Offline: a session that needs validation waits, as recovered turns wait
  today. Liveness reports it as `WaitingForConfiguration` rather than
  Recovering. Any bound on that wait is a setting, not a constant.

Resulting costs, with N journals and A active sessions:

| Event | Today | Proposed |
| --- | --- | --- |
| Attach | N snapshots + N notice commands + N cursors, plus up to N actor loads on the worker | Unacked cursors + one digest; A pulls as sessions run |
| Settings edit | N snapshots across all workers | One `ConfigChanged` per worker; pulls by loaded actors |
| Worker restart | N actor loads (full history each) | Loads only for open turns, held processes and open tasks (as `recover()` already does) |
| Delivering an input | One `session_config` build on the head | None if the worker is current |

### 5.4 Uploads and acks

- Head ingest becomes **per session**: one ordered queue and task per
  uploading session, reaped when idle, behind the per-session window of §4.3.
  This replaces the single per-worker `ordered_work` lane. **Open question to
  verify before building:** no head ingest effect depends on another session's
  earlier events. Subagent reports already flow as head commands after the
  child's ingest commits, which suggests per-session ordering is enough.
- On the worker, acks update an in-memory high-water mark per session. A
  flusher writes them in one transaction every 250 ms, or before the
  uploader rereads. The read loop never touches SQLite.
- The worker journal opens **one writer connection and a small read pool**
  (WAL permits concurrent readers). Upload reads and actor loads stop
  serialising behind, and ahead of, writes.

## 6. Liveness and reconnection

1. **The worker is attached exactly when its control connection is up.** Kit-job
   dispatch and session commands additionally require the data connection.
   The head registry tracks the two separately.
2. **Liveness snapshots run in the background.** A worker task recomputes the
   liveness report (including the `held_liveness` filesystem probe) every few
   seconds. A ping sends only changed entries plus a sequence number, and the
   head requests a full report when it detects a gap. Ping size stops
   growing with resident actors.
3. **Data-plane watchdog.** If the data connection has granted credit and
   queued work but no progress for a configured period while control is
   healthy, only the data connection reconnects. Credentials, signals and
   liveness are untouched; sessions see a transport stall, not "head
   unreachable".
4. **Separate deadlines.** Control keeps a short read deadline (a pong is due
   every ping interval). The data plane has no idle deadline; it has the
   progress watchdog.

## 7. Observability

Both processes export, per connection and per class:
- queued bytes, oldest queued age, credits granted/used, goodput;
- control RTT (p50/p99), and time from enqueue to write for control messages.

A warning is logged when a control message waits more than 1 s anywhere, or
control RTT exceeds 2 s. The head's Activity page and worker liveness show
these. The 2026-11-28 diagnosis took hours of `ss`, `sample` and log
correlation; with these numbers it is one glance.

## 8. Compatibility and rollout

- Capability `link_planes_v1`, two-sided like `session_spec_refresh_v1`. A new
  worker with a new head uses both connections and lazy state. Any old peer
  falls back to today's single `Attach` stream. `PROTOCOL_VERSION` is
  unchanged; all messages are additive.
- **The legacy path also gets the cheap fixes (milestone 1)**, so mixed fleets
  and the current incident improve immediately:
  - head: a separate priority queue for pongs and grants ahead of the bulk
    queue; the reader hands non-control messages to an unbounded ingest queue
    and never awaits the ordered lane. Memory stays bounded by the worker's
    unacked journal, since the worker sends each batch once per connection.
    Liveness moves off the reader. The attach refresh covers only sessions
    with loaded actors on the worker (reported in `Hello`), not every journal;
  - worker: priority queue for pings and credential requests; acks off the
    read loop and coalesced; rejections never dropped; `refresh_spec_for`
    stops loading dormant actors; `UPLOAD_BYTES` drops to 1 MiB.
- Self-update moves every worker within minutes of a green main commit
  (docs/updates.md), so the legacy path can be removed one release after all
  connected workers advertise `link_planes_v1`.

## 9. Milestones

1. **Legacy hotfixes and metrics.** The items in §8, plus control RTT and queue
   age logging. This alone ends the `dev` incident.
2. **Control connection.** The second connection, the §3.1 message set, the
   §3.2 handler rules, and the reserved head read connection.
3. **Data-plane scheduler.** Chunking, classes, per-session deficit round
   robin, credits, per-session windows, `TCP_NOTSENT_LOWAT`, per-session head
   ingest, worker journal read pool.
4. **Lazy state.** `config_rev`, `ConfigChanged`, `SpecPull`, the per-session
   validation gate, lean `Hello`, `applied_command_seq`. Remove attach and
   mutation floods. Update docs/session-specs.md §Delivery.
5. **Watchdog and liveness deltas.** §6.2 and §6.3, plus Activity page
   surfaces.

## 10. Tests

These follow docs/testing.md: no time-based waits. Every link test drives an
in-memory transport whose pump the test steps by hand.

- **Control is never behind data:**
  - queue 100 MB of Bulk and Durable traffic with the pump paused, enqueue a
    grant, pump one quantum, and assert the grant is delivered before the next
    data chunk;
  - the same on the head with `ordered_work` blocked;
  - the same with every head SQLite connection held, using the reserved reader.
- **Readers never stall:** fill one session's ingest window, then assert pings,
  credentials and another session's input still flow. Assert that session's
  window is withheld and the others are not.
- **Scale, by counts not timing:**
  - with 5,000 journals and 3 active sessions, attach and assert:
    - `Hello` bytes stay below a bound;
    - zero snapshots are sent;
    - zero actors are loaded beyond `recover()`'s set;
    - exactly 3 `SpecPull`s happen once those sessions run;
  - a settings edit sends one `ConfigChanged` per worker.
- **Correctness carried over:** the session_specs integration suite (offline
  edits seen after reattach, revocation, mid-turn quiet application, Claude
  Code quiet relaunch) passes unchanged on the pull path. A direct database
  write is seen on the first pull of a new link epoch.
- **Faults:**
  - a stalled data connection with healthy control: no credential timeout, and
    only the data connection reconnects;
  - a dropped `ConfigChanged`: the next link epoch revalidates;
  - a duplicate or reordered `SessionSignal`: applied once.
- **Mixed versions:** new↔old in both directions on the legacy path, over
  mTLS, as the existing `session_specs` compatibility test does.

## 11. Open questions

1. Is per-session ingest ordering on the head sufficient (§5.4)? Audit
   `sessions::ingest`'s post-commit effects for cross-session reads before
   milestone 3.
2. Should `SessionSignal` also cover `Approve` and `Answer`? A session blocked
   on an approval is user-visible latency too. What about "send now", which
   interacts with the input ordering fence?
3. Should PTY move into the Interactive class (one scheduler) or stay a
   separate HTTP/2 stream on the data connection? Measure terminal echo latency
   under bulk load after milestone 3.
4. Should the default class weights and window bounds (§4.2, §4.3) be settings?
   They are transport tuning, not agent behaviour, but should be overridable for
   unusual links.

## 12. As built

The queues are the `c6-link` crate, shared by head and worker: `Outbox`
(control lane, weighted deficit round robin over classes and flows, chunking,
credit window, control binding), `Reassembler`, `Window`, and the lane
classification of every wire message. Its unit tests are deterministic: they
check what leaves the queue in which order, never timing.

Capabilities, all two-sided and additive: `control_plane_v1`,
`data_plane_v1`, `lazy_specs_v1`, `liveness_delta_v1`. A peer without one
gets today's behaviour for that part, but every upgraded endpoint already
puts control ahead of data on its own stream, and its reader never waits.

Where the build differs from §3–§7:

- **Interrupts.** No separate `SessionSignal`: `Interrupt` and `StopTask` stay
  session commands. All of a session's commands share one flow in the
  Interactive class, which keeps them in order. Other sessions' traffic
  cannot delay them by more than one scheduling round inside a bounded
  window.
- **Classes.** Weighted deficit round robin 6:3:1 (Interactive, Durable,
  Bulk), with no strict priority. Ephemeral output rides its session's
  Durable flow, because the last streamed delta must never arrive after the
  event that records it.
- **Per-session windows.** These are sender-side flow limits: a sender waits
  once its flow holds 4 MiB, and other flows go on. There are no
  receiver-granted per-session windows.
- **Head ingest.** It remains one ordered lane per worker. The reader hands
  messages to it without waiting, so it never blocks control. Per-session
  ingest (§5.4) waits on the open question in §11.1.
- **Worker commands.** These run per session when the head is
  `lazy_specs_v1`. Legacy heads keep the serial order their `SpecsReady`
  marker needs.
- **Not built:**
  - `TCP_NOTSENT_LOWAT`: tonic does not expose the socket, and on c6h the
    head's socket is a loopback leg to `tailscaled` anyway. The separate
    connection and the credit window do the work.
  - The head's reserved SQLite read connection for control handlers.
  - The worker journal's read pool.
- **Attach inventory.** `Hello` still lists every journal, and `Welcome`'s
  acknowledgments are written in one transaction instead of one per session.
  The inventory digest and `applied_command_seq` were dropped as
  unnecessary: lost caches are still found by command rejection.
- **Configuration revision.** It lives in memory and starts at the head's
  boot time in milliseconds, so it never goes backwards across restarts.
  There is no snapshot cache: the head builds a session's snapshot when that
  session pulls, which happens only for live sessions about to run or after
  a change. Dormant sessions are never loaded for configuration. A legacy
  head's attach snapshots for them are held in memory and handed over if
  something loads them.
- **The data-plane watchdog** re-attaches the whole link: the control
  connection belongs to its attach.
- **Liveness deltas** are computed when the ping is sent, not by a
  background task.
- **Observability.** A control message that waited over 1 s is logged, and so
  is a control round trip over 2 s; `Outbox::stats` holds queue depths and
  ages. Activity-page surfaces are still to do.

