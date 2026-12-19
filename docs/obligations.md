# Obligations — Implementation design

Status: implemented with the compatibility and display rules below. Implements [§2.1](obligations-principles-decisions.md#21-obligations-nothing-gets-lost).

## Reading the session strip

**Stuck** means an open promise has reached its deadline or escalated.
**Pending** means all other open promises. Neither includes **unknown**
(terminal source without proof) or finished history. A result whose delivery
or acknowledgment is still owed is open, even in the `finished` phase.
The session summary shows stuck first, then pending. Expand for the next
expected step, age, parties and authorized links. Unknown and history have
separate opt-ins (`unknown=true`, `history=true`). An unknown is not a
failure, an abandonment or permission to retry.

`counts` describes the requested session; `children` maps visible descendant
session IDs to independent counts. A row belongs to the visible owner, or
the visible session waiter when the owner is unavailable. `child_session`
identifies that group on the paginated items. Counts cover all pages, and
periodic snapshots use the same split. Project counts remain project-wide.

## Compatibility settlement

For inexact rows the head reconciles on ingest and sweep under the writer
lock, matching session, realm, owner epoch and source identity. User receipts
are durable in `notice_holds`; command completion requires a later turn end
or a done command outside a running session. A queued notice alone is not
consumption. For linked reports the head checks destination consumption or
the matching injected input and a turn boundary. A legacy reported wait
without a separate transport link uses its original settlement, including
local callbacks. Independent reports on the same child stay independent;
when a continuation shares the same report, the older promise is superseded.
Delegated inputs and inter-session notices do not also owe user replies.

`obligation_events.evidence_source` distinguishes legacy transitions from
exact and head evidence. Exact events have separate replay identities and
replace inferred timestamps without reopening completed work. No worker
receipt is manufactured. Migration 113 installs a once-only startup cleanup
after backfill. It recovers journal boundaries, settles provable rows, and
logs counts. Missing delegations without report links, archived sources and
failed/ended sources inactive for a day can become unknown. The display
disposition preserves the last evidenced phase. Age or idle status alone
never closes a promise; later exact acknowledgment resolves an unknown.

The head records what is owed, by whom, and what happened to it. The worker
journal still records actual execution. An obligation is not another command
queue, a replacement for liveness detection, or a reason to run a model.

## The head record

Add a SQLite migration in `crates/c6-head/migrations`. Keep these tables in the
head store; do not copy them to workers.

| `obligations` columns | Meaning |
|---|---|
| `realm`, `id`, `kind`, `idempotency_key` | Opaque ID and unique `(realm, kind, idempotency_key)`. Keys use stable source IDs, never delivery attempt or worker IDs. |
| `owner_session_id`, `owner_role`, `owner_epoch`, `waiter_type`, `waiter_id` | Current responsible session and saved role; a waiter is a session or user. A role-only hand-off names its topology instance and role until bound. |
| `project_id`, `work_id`, `subject_refs` | Indexed scope captured from the source, plus typed refs (call/task, command, watch, decision, report, or artifact/version). Set from authorized head data, not caller labels. |
| `state`, `outcome`, `created_at`, `started_at`, `finished_at`, `delivered_at`, `acknowledged_at`, `abandoned_at`, `state_since` | UTC head timestamps; null until evidenced. Outcome is separate from state: a failure or timeout can still be delivered and acknowledged. |
| `deadline_at`, `budget_ms`, `budget_basis`, `next_action_at` | Effective limit for the current stage, policy snapshot and sweep eligibility. Null deadline only for a deliberate hold or pending explicit resolution. |
| `episode`, `escalation_level`, `delivery_attempts`, `last_attempt_at`, `last_error`, `revision` | Durable retry and escalation state; error is classified and redacted. Revision fences concurrent updates. |

`obligation_events` stores append-only transitions and evidence refs, unique by
obligation and source event identity; preserve first timestamps on replay.
`obligation_outbox` holds delivery and escalation intents, with a unique key
per episode and audience for escalation, lease expiry, send state and receipt
ref. Index open rows by realm/owner, waiter and project, and actionable rows
by `next_action_at`. Create and update the row, record evidence, and enqueue
intents in one transaction. Dispatch only after commit.

## Transitions and evidence

| State entered | Evidence and driver |
|---|---|
| Created | Head admits the promise in the same transaction as the source write, or ingests a worker's journaled registration. A network write is not admission. |
| Started | Head ingests exact worker start evidence, or the head starts a watch or publishes a decision. Actor receipt, a running session, and an unrelated turn are not starts. |
| Finished | Worker reports the exact result or head records a decision, observation, cancellation with outcome, or timeout. Pin the result ref; queue delivery if needed. |
| Delivered | Destination journal or durable head inbox takes the result. A command sent over the hub or inserted into `commands` is not delivered. |
| Acknowledged | The waiter consumes or accepts it, evidenced by a bound receipt (e.g. report consumed, tool resumed, or user marks read). Where destination admission is the documented receipt, record both transitions from that evidence. Never infer acknowledgment from silence. |
| Abandoned | Authorized terminal disposition with actor, reason and evidence. Keep the record and outcome, including any unfinished delivery. |

When one fact proves adjacent stages, record each in order in the same
transaction. Missing historical evidence stays missing; don't synthesize a
start from a failure before start. A terminal outcome can skip unproven stages
with an explicit reason. Hold later evidence until it can be joined to the
source; a restart or opposite journal upload order must not create a second
obligation or lose a receipt. A rewind changes effective conversation, not
raw receipts or promises. Reconciliation is idempotent on indexed source IDs.

Use the existing owner fence in `store.rs` and worker `session.rs`: validate
worker, session, ownership epoch and the current hub connection on live
reports. On placement or explicit role reassignment, rebind under CAS and keep
the promise key, deadline and prior receipts. Already committed evidence from
the old epoch remains valid; late uncommitted evidence cannot advance the new
owner. Validate delivery receipts against the destination session's own epoch.
After head restart, recover outbox leases, reconcile from committed source
rows/journal cursors, and resume the sweep; do not regenerate IDs. After worker
restart, replay unacknowledged journal rows and reconstruct pending inputs and
report receipts before accepting retries. For non-resumable operations report
an explicit failure or uncertain outcome, not a new execution on replay.

Add typed, capability-gated journal evidence in `proto/carbon6/v1/session.proto`
and advertise support on the hub. Old workers keep current paths; if exact
evidence is unavailable, expose that fact and don't enforce the new start SLA
there. Incognito promises stay in the private in-memory path; no persisted
obligation, outbox, metrics, or user notification from it. A restart cannot
promise recovery for work that was never persisted.

## Adapters and first kinds

Start with a shadow projection and reconciliation, not two dispatchers. Seed
open records in bounded, resumable batches after migration, using the same keys
as live ingestion. Read old and new paths side by side for parity; no historical
notification bursts. Imported rows get a recorded rollout grace period and
unknown times remain unknown. Switch handling per kind, after parity; only one
path can retry or notify for a given obligation.

| Kind/source | Evidence and cutover |
|---|---|
| Subagent task and report | One task/report chain per owed call window (parent, call and child; fan-out is per child). The parent journals the local wait before handing off input. In worker `subagent.rs` / `session.rs`, follow delegation, `pending_local_reports`, `settle_delegations` and `record_remote_receipts`; foreground tool result or journaled background callback/notice receipt settles only the covered inputs. On the head, `store.rs` reconciles local waits in `remote_delegations`, even if the receipt uploads first. For remote work, `remote.rs` `for_session`, `turn_ended`, `background_ended` and `recover` supply admission/outcome, including counted background work; `store.rs` `enqueue_subagent_report` supplies delivery intent, not destination receipt. Keep the journal and report payload/relay; replace the head's waiting/reported bookkeeping with an obligation-backed read adapter, then drop the duplicate table when no readers or writers remain. |
| `SendMessage` continuation | New obligation per message, not per child lifetime or original `Task` group. Worker `subagent.rs` `send` / `link_continuation` records a new call and background task ID; preserve the new ID for `wait_for`, while older IDs still locate the child. Remote `session.subagent_message` admission and local pre-enqueue wait are authoritative; bind the exact delegated input to its report window, including steering an already-running child. Don't settle a newer input with an older report. |
| Accepted command | `sessions.rs` sends through `store.rs` `insert_command`; `hub.rs` replays; `sessions.rs` `ingest_batch` / `on_rejected` commit evidence. Keep `commands` (`held`, `pending`, `done`, `rejected`) as transport. For executable create/input commands, created is durable acceptance; arm the start clock when eligible for dispatch, not while deliberately held or queued behind a proven active turn. Worker `session.rs` emits a command-correlated actor/work start marker at the real execution boundary (for turns bind to `TurnStarted`, not just a durable `User` receipt); store the exact completion/result receipt too. Accepted-and-eligible without start within N seconds escalates, including an offline target; no start watchdog for refresh/control commands. |
| `wait_for` / external watch | `c6-tools/src/subscriptions.rs` `subscribe` owns registration, matching, timeout and message wake; include stable registration ID, target, condition and expiry in typed journal evidence rather than `WAIT_ACCEPTED` text parsing (`idle.rs` `subscribed`). Started requires an attached observer. Result is the matched observation, expiry, interruption or explicit observer-unavailable result (`session.rs` `unavailable_subscriptions`). Reattach only where the observer can resume the exact ID; otherwise deliver unavailable. External watches use the same interface with a pinned run/ref and head or worker observer; no agent polling. Progress may finish its own registration but not the underlying task. Keep subscription execution in the worker and replace head wait inference. |
| Decision card | Head `decisions.rs` `open`, `answer_locked`, and `sweep` remain authoritative for publication, snooze, answers, deadlines and defaults. Card publication starts the wait; answer/default records outcome; deliver to the originating waiter through the existing durable answer path. Head-native actions acknowledge by committing their effect. Withdrawals carry a disposition, not an inferred answer. The obligation projects the card; it does not run a second deadline/default handler or send a duplicate card notification. |
| Hand-off | Start with an explicit typed hand-off: issuing actor, receiving session or topology role, artifact/version, intended action and optional deadline. Resolve the role within the same topology instance and require a durable claim before started. Receiver completes with an outcome; issuer acknowledges it. Claim, decline and reassignment are explicit and fenced; unassigned work escalates to the lead. Use existing notice transport, not transcript phrases. |

`liveness.rs` `report` / `sweep_at` and its incidents remain diagnostic sources,
including process evidence from worker `process_liveness.rs` `Monitor::observe`.
A liveness wait on an already-tracked call or subscription links to that row,
not a second promise. A liveness recovery notice is not necessarily a terminal
report. `idle.rs` `blockers` switches wait predicates to the open-obligation
query only after parity, retaining other real activity checks. Keep
`session_updates` as schedule configuration: each actual tick/report is a
separate occurrence, not an open promise for every future tick. Cut over the
tick renderer in `status_updates.rs` `tick`, not the schedule or skip policy.

## Deadlines, retry and escalation

Choose the phase deadline from an explicit bounded source deadline first
(`wait_for` timeout, card deadline, or hand-off due date), then observed history
for comparable work, then realm/project defaults. Snapshot the basis when the
phase starts. For a first setting set, propose 30 s for eligible command start,
120 s for blocked delivery/receipt, and 30 min for work without a deadline.
Seed history budgets from successful same-kind/phase and role or task-class
samples (e.g. p95 after 20 samples, with configured floor/ceiling), following
the pattern of `process_liveness/budget.rs` `budget`; don't train on stalled
episodes or borrow another realm's samples. Back this with an indexed sweep
with a short configurable cadence (e.g. 5 s); start escalates by N plus at
most one healthy sweep interval, with ingest/connect also nudging the sweep.

At the missed bound, make the blocker visible and nudge the owner (or role
lead). If still stuck, notify the parent's session after one grace interval,
then surface one attention row and one notification to the user after the next.
Skip unavailable or identical recipients without multiplying notices. Key
each rung to the durable episode, and reuse existing incident/card notification
keys when an adapter shares that cause. A proven phase advance closes the
episode; retry, reconnect, or a new wording does not. The sweep rechecks
evidence and owner revision in its claim transaction. Outbox retries reuse the
notification key end to end; a channel without dedupe gets at most one push
attempt for that key if the outcome is ambiguous (the attention row is durable).

Extend `journal_watchdog.rs` `recoverable`, which only accepts known
pre-append failures; `hub.rs` currently defers those matching pending commands
until journal recovery. Retry known no-effect transient failures (offline,
degraded journal, SQLite busy or channel failure) with capped backoff and
health wake, same command/report identity, and a destination receipt lookup on
reconnect. Count dispatch attempts, not sweep passes. On ambiguous side effects,
reconcile first; never blindly resend a mutating operation. Terminal errors
(invalid destination, denied access, unsupported payload after negotiation)
stay open but blocked for authorized repair/reassignment or abandonment; they
do not spin. Move `remote.rs` `delivery_failed` / `rejected` and the store's
“Subagent report delivery failed” path to this outbox when the report kind
cuts over, preserving actionable failure details. The sweep never abandons
because of elapsed time or retry count. Allow explicit authorized cancellation
or abandonment, or a documented source policy such as observer expiry that
produces and delivers a result first. Archive alone is not abandonment.
Explicit privacy erasure purges associated data rather than retaining tombstones.

## Reads and presentation

Query realm-visible open rows (`state NOT IN ('acknowledged','abandoned')`),
where the session is owner, waiter, or in its delegated tree, or where the
captured project matches. Default to open, sort stuck first then deadline,
`state_since`, ID; use a stable cursor and aggregate counts without pagination.
Return owner, waiter, stage, age, due time, blocker/episode and authorized refs.
Apply existing visibility checks to both row and linked targets; no cross-realm
side chat or hidden-child leaks in counts. History is opt-in.

Add DTOs in `c6-api`, routes in head `api.rs`: `GET /api/v1/sessions/{id}/obligations`
and `GET /api/v1/projects/{id}/obligations`, and registered `catalog.rs` read
ops `sessions.obligations.list` / `projects.obligations.list`. Provide user-only
`obligations.abandon` (`POST /api/v1/obligations/{id}/abandon`, expected revision
and reason). `c6-tools` `obligations_list` uses session-bound head RPC to list
the caller's own open obligations as owner or waiter, not arbitrary sessions.

Render the same deterministic snapshot in each periodic update: pending and
stuck counts, oldest blockers with IDs/owners/since, deadlines and needs-user
items. Exclude the tick itself. Keep the editable `session.status_update`
prompt for optional narrative about what changed; the narrative cannot settle a
wait and is no longer the source of status. In `c6-ui/src/session.rs`, reuse the
existing session strip and waiting/detail rows: count and a compact expandable
list with links. No new page or component library; measure the existing Brotli
assets and report raw/Brotli deltas. Size is tracked, not gated; preserve the
shared-UI manifest/seal integrity checks.

## Tests and landing order

Use the worker/head `Env` harness, mock models, injected clocks and barriers
around journal/SQLite commits. Cover each tabled kind end to end (including a
handoff claim and decision default), and restart head and worker at every
lifecycle boundary, including commit-before-send and delivery-before-receipt.
Check opposite journal order, replay/rewind, local and remote continuation
IDs, observer loss, old-worker capability fallback, epoch moves, and incognito
non-persistence. Stall an eligible accepted command and show exactly one alert
per rung; held commands and unrelated turn starts are negative controls. Inject
journal recovery, orphan outbox lease, ambiguous and terminal delivery errors;
assert stable identities, eventual receipt and no duplicate effect. Check
adapter parity, authorization and redaction, idle/status behavior and UI size.

| Commit | Shippable boundary |
|---|---|
| 1. Add obligation records and shadow adapters | Add schema, backfill, query, parity tests; remove nothing. Roll back to the legacy readers without discarding evidence. |
| 2. Record exact start and report evidence | Add negotiated journal markers, match local/remote report and continuation receipts; turn on eligible-command deadline handling for capable workers. Keep legacy delivery and old-worker inference. |
| 3. Retry and escalate from the obligation | Switch task/report and continuation retry/alerting to the outbox; remove duplicate report-alert path for those rows. Keep journal health detection and transport replay. |
| 4. Switch remaining waits | Add typed subscription/observer and hand-off adapters; wire card and tick outcomes. Switch idle wait readers after parity; replace duplicated head waiting/report state with a compatibility adapter. Drop legacy storage in a later migration only after old readers and rollback window are gone. |
| 5. Show derived status | Ship API/catalog, tool and strip, render periodic snapshots and remove model-only status inference; expose latency, escalation, retry and abandonment counts for the scorecard. |

### Step 2 implementation boundary

`obligations_exact_v1` is negotiated in both directions. Native turn starts
name their exact admitted command IDs; confirmed joining inputs pin the open
turn. Claude Code's pre-launch ownership bundle names **pending** IDs, not
started IDs. A matching CLI UUID confirmation records `InputDelivered.started_turn`;
ordinary stdin/actor receipts never do. Initial commands therefore remain
eligible for start detection while their CLI input is unconfirmed. A failed
pre-start turn can supply an outcome without inventing a start.

Capability is captured at command admission and retained across disconnects.
Historical commands and admissions to old workers are never retroactively
given a start SLA. Slash controls have no execution-start SLA. Held commands
and inputs queued behind an unrelated open turn have no running start clock;
counted background tasks alone are not an open turn. Reassignment fences by
the current ownership epoch. Missing historical evidence remains missing.
An explicit negotiated `WorkStartGate` holds eligibility during a pending or
failed native rewind. It survives head/worker restart, is cleared only by its
own control or confirmed reset, and is not inferred from error prose. Confirmed
queue cancellation records a terminal cancellation outcome in the same head
transaction, without inventing a start or leaving a start timer behind.

The start budget snapshots a per-realm `obligations.start_ms` floor
(1 second–1 hour, default 30 seconds). Same-realm/action/role p95 after 20
successful, unstalled samples (up to 200 recent, capped at one hour) can
only lengthen that budget. Eligible time,
basis and budget are retained. A 5-second sweep first queues a durable owner
notice, then a distinct parent notice after the captured
`obligations.receipt_ms` grace (default 120 seconds), then one attention row
and one push attempt after another grace. `start_grace_ms` stores this
between-rung delay, not the start floor. When owner and waiter are the same
session, the first overdue sweep skips the owner and goes directly to the
parent, or to user attention if there is no distinct parent. A push without destination dedupe is
attempted at most once; its attention row remains durable. Only exact phase
advance resolves the episode; this does not abandon work or retry mutation.

Local report projection retains each raw matched receipt and its exact input
window, including continuation IDs and opposite child/parent upload order.
Remote report intent is committed with its legacy transport command; queue
insertion proves readiness only. Destination journal admission proves delivery;
the bound structured `SubagentReported.consumed` receipt, or exact execution
of its notice input, proves acknowledgment. Bound continuation acceptance
includes an exact background task's terminal notice, correlated by task,
child and invocation; this is the waiter adapter's receipt, not proof that
the model read it. Queuing an unbound fallback notice alone does not
acknowledge its report. A bare turn end
does not finish a subagent with outstanding counted work. Renamed delegation
commands retain their original obligation identity. Legacy report delivery,
retry and old-worker inference remain in place until step 3.

The existing session transcript displays a bounded accepted/not-started
summary, including deliberate queueing versus an active deadline. The user
attention list adds overdue start episodes. These are projections of the
same records, not the general obligations API/tool or the derived periodic
status promised in step 5.

### Step 3 implementation boundary

New durable task/continuation reports to a destination that negotiated
`obligations_exact_v1` register an outbox intent in the same transaction as
their stable transport command and covered input/report links. Both grouped
turn relays and individual reports use this registration. One outbox row owns
retry and escalation for a report, even when it covers several task inputs;
the original task/report chains retain their exact receipts. Call-less reports
without a task chain receive a report obligation, without inventing a start.
Historical reports and reports admitted to old workers retain the legacy path;
there is no historical notification burst or second dispatcher for those rows.

The command queue remains the only transport. Its lane records actual channel
dispatch attempts; sweep passes, offline waiting and health checks do not count
as attempts. A known pre-append journal admission failure or a channel refusal
before the actor took a report can be requeued with the **same ID and payload**,
capped exponential backoff (1–60 seconds) and fresh healthy journal evidence
from the live destination. Requeue moves only the transport sequence, so an
already-connected lane sees it. A dropped acknowledgment or terminal refusal
does not authorize requeue. Such a report stays blocked for reconciliation or
authorized repair, with no retry/abandon action on its status panel. A worker
downgrade after admission blocks rather than silently changing receipt rules.

Claims have a durable lease. Expiry reconciles to awaiting receipt, never to a
fresh operation. Existing reconnect replay retains the same command identity
and worker journal deduplication; it is not a new outbox mutation retry. Exact
destination receipts close delivery, then a bound consumption receipt closes
acknowledgment. Neither readiness nor channel enqueue proves either phase.
Only a proven phase advance starts a new receipt escalation episode. Each
episode queues at most one owner notice, one distinct waiter notice, then one
attention row and one non-deduplicating push attempt; the rung is committed
before push. Ambiguous push outcomes are not retried.

The existing transcript shows pending, pre-append retry, blocked and delivered
but unacknowledged reports, including stable identity and dispatch count.
Error classifications are static, without provider/error prose; detailed
refusals remain on the existing transport command. Cut-over report refusals do
not also create the legacy rejected-input report card or immediate failure
notification. Pre-intent failures and old-worker relay failures still use the
legacy recovery path. The general obligations API and explicit abandonment
remain step 5; remaining wait readers and compatibility storage remain step 4.

### Step 4 implementation boundary

`obligations_waits_v1` separately negotiates typed one-shot observer evidence.
Registration carries an immutable ID, input command, target, condition and
expiry. The existing worker task relay is fenced before the accepted tool
result and turn end are journaled. Replacement emits a quiet `superseded`
outcome; duplicate waits retain their original identity and deadline. Outcomes
include matched, task-ended, expired, interrupted and observer-unavailable.
They settle the registration, never the underlying task. Restart recovery uses
raw registration and receipt evidence, including across rewind; old journals
and capability downgrades retain the legacy reader.

The head projects registration, outcome, destination delivery and exact bound
consumption separately in the authenticated ingest transaction. The observer
owns its timer: the head does not poll its target or fabricate a timeout result.
After expiry plus the captured receipt grace, a bounded indexed sweep can
escalate missing evidence. Handoffs and started status-tick occurrences use the
same three-rung missing-evidence escalation: current responsible session or
unassigned role's lead, distinct lead/parent, then durable attention and one
persisted push attempt. Episodes reset only on evidenced phase advance or an
explicit assignment change. Notices reuse the command transport; a missed
bound never authorizes retry, cancellation or abandonment.

The `handoff`/`Handoff` tool admits an explicit artifact/version and intended
action. Version 1 accepts an existing document history revision or an issuer's
own published Output journal sequence, not arbitrary paths, Git labels or
unverified external versions. A direct receiver must be available in the same
realm. A role is resolved only in the issuer's original topology instance;
side chats, standalone templates and another instance cannot claim it. Create
does not start work: claim, decline, reassignment, completion and issuer
acknowledgment are explicit revision-fenced transitions. Reassignment notifies
the former owner that its assignment was withdrawn. Completion delivery is
journal-evidenced, not acknowledgment; only the issuer's explicit acceptance
settles the outcome. The tool adds no build, push, document-write or other
authority. Worker-local actors without an independent head session and
incognito sessions are not offered this persistent tool. Hand-off notices
and overdue attention use the existing UI; generic listing and lifecycle
controls remain step 5.

Cards keep their sole existing deadline/default/effect driver. Their committed
disposition projects an outcome; session answers bind the existing transport
before dispatch and require exact destination receipts. Explicit reopening
starts a new episode. Failed default effects remain unconfirmed. Migration of
closed shadow cards does not replay effects, infer historical default success
or mint missing session receipts. Historical source-session closures without
answer bindings remain finished with unknown delivery.

Only an actually fired periodic tick admits a status occurrence, in the same
transaction as its command. Schedule configuration and skipped ticks do not.
Exact starts and public text/narration reports are evidence; private thinking
and a bare turn end are not. Older workers without correlated starts retain
unknown evidence rather than an inferred report. Cadence, recent-message skip
policy and pending-tick suppression are unchanged. The deterministic renderer
still cuts over separately in step 5.

Idle reads typed subscriptions when available, with the capability-downgrade
fallback. Delegation waiting reads the existing `obligation_waits` compatibility
view, preserving legacy queue-completion semantics without calling it model
consumption. Actual running sessions/tasks, held commands and open decision
checks stay independent. Legacy delegation storage and its compatibility view
remain for old readers and rollback; they are not dropped in this release.
The session transcript's read-only observer evidence is exact owner-, realm-
and epoch-scoped and does not enumerate hidden children.

### Step 5 implementation boundary

Session and captured-project reads use the same authorization/redaction path as
the bound `obligations_list` tool and deterministic periodic snapshots. Session
reads traverse only delegated children, not side chats, external template roots
or cross-realm links; the tool is owner/waiter-only for the actual calling
session. Aggregate counts precede pagination. Open rows are the default;
history is opt-in. A cursor carries the full stuck/deadline/since/ID ordering
tuple. Raw subject metadata, summaries and provider errors are not returned.
Document links require a readable actual version, Output links require a
visible session and the exact published journal entry, and unavailable targets
are redacted. Historical rendered snapshots are hidden when their captured
session visibility scope no longer matches.

An actual fired tick atomically captures and publishes its head-derived
snapshot and queues the existing optional narrative wake. The native effect
is the committed snapshot available through the read API and session strip;
it can finish, deliver and acknowledge that occurrence without model output.
It does not mint an execution start or claim model consumption. Older
model-driven occurrences retain their original evidence policy. Cadence,
recent-public-reply skip and pending-command suppression remain unchanged.
Snapshots exclude their own occurrence and show counts plus the oldest
blockers, owners, evidence times and due times. Editable narrative guidance
cannot settle an observer or change another obligation's state.

The existing session detail strip provides an expandable list, authorized
links, cursor navigation, opt-in history and scorecard counts/latency totals
with sample counts. Explicit abandonment is human-only both at the API and
catalog-agent boundary, requires the expected revision and a nonempty reason,
and records the actor/reason/version as an event. It closes evidence reminders
without altering source commands, cancellation state or start/result/receipt
timestamps. Source outcomes such as observer expiry remain separate from
user abandonment. Legacy storage and old-worker fallback are retained.
