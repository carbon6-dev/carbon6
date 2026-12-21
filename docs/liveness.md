# Session liveness

The head checks whether work is in flight without calling a model. Worker health reports describe
the actual session actor, not just the last durable turn status. A periodic
sweep (30 seconds by default) also checks disconnected workers and silence.
Every wait must either have live work behind it or produce a visible reason.

## Idle with work left

The editable `session.stopping` prompt tells top-level agents to work until
the objective is met, a decision or review is needed, or a registered wait
will wake them. A subagent ends its turn to report to its parent.
[Periodic updates](status-updates.md) report progress. Only an explicit
[goal](goals.md) adds a model check for whether the objective is met.

`system.liveness` reports recent idle intervals and a miss count per session.
A miss means you sent a message during an attached work item's open period
after a normally completed turn, with no queued input, running subagents,
counted tasks, waits or pending decisions in the session tree. This is a
proxy for unfinished work, not a judgment about the answer. Measurement
neither calls a model nor starts a turn.

## Evidence and bounds

Workers report actor state (running, idle, recovering, stopped), its reason,
activity and held-process health over additive worker-link fields. Reports
are connection-scoped: an old connection cannot certify a replacement's work.
Disconnected workers get a short configurable grace; reconnecting within it
does not lose work. Model silence and non-resource recovery have separate bounds. A live
tool is not model silence, however long the tool takes. Missing reports from
older workers are unknown, never evidence that their actors died.

### Worker journal health

Event replication has its own deadline (`C6_UPLINK_STALL_SECONDS` on the
worker, default 60, range 1–86400). An empty pending scan or an advance of
a committed, epoch-matched acknowledgment resets it. A blocked scan is not
evidence of an empty journal. Expiry or an uploader/ack-recorder exit triggers
reattach, not a process restart. The replacement Hello reports the incident;
the first confirmed progress or empty scan reports recovery via Ping. The head
sends machine notifications once per episode and transition. If reattachment
is impossible the worker logs the failure locally until it can report it.

An attached worker can still be unable to write its journal. A watchdog
runs independently of the link and attempts a bounded write in the same
durable SQLite pool used by sessions. A separate connection could succeed
even when all of the worker's normal pool connections are stuck. A failed
probe starts a degraded episode; a successful probe clears it. Slow holds
and acquisition timeouts log the static operation names and checkout ages,
not journal data. A worker can reconnect without cursor acknowledgments
while the journal is stalled; unacknowledged events replay in sequence.

Machines and `GET /api/v1/liveness` report the episode start, last error,
pool holders, last watchdog restart and whether the restart guard is active.
Missing telemetry means unknown, not healthy. The head sends a notification
on degradation, after a watchdog restart is reported on reattach, and when
the restart guard engages. It keeps commands rejected because of journal
pool unavailability pending for re-delivery after a healthy report. The
same durable command IDs are used so a replay does not duplicate input.

Set overrides in `journal-watchdog.json` in the worker state directory and
restart the worker to apply them. Omitted keys use these defaults:

| Setting | Default |
| --- | ---: |
| `journal_hold_warn_seconds` | 60 |
| `journal_probe_seconds` | 15 |
| `journal_stall_restart_seconds` | 120 |
| `journal_restart_max_per_hour` | 3 |
| `journal_restart_enabled` | `true` |

The time settings must be positive. Disabling automatic restart leaves
diagnostics, probes and degraded notifications on. See [restarts](restarts.md#journal-watchdog-restart)
for the service-manager exit and loop guard.

### Head and update reconnects

A head restart is not a worker restart. Active worker actors, model streams,
tools and the journal keep running; no turn or completed tool is replayed.
Before this head has seen a worker attach, its disconnect clock starts at
head startup, never counting head downtime. The configurable grace (three
minutes by default) and the two-minute startup minimum run concurrently.
After a successful attachment the normal configurable worker grace applies.

A head update persists a five-minute restart expectation **before installing**
(a package installer may restart the service itself), and sends an additive
`RestartExpected` advisory to attached workers. The replacement head reads the
persisted expectation. A worker update's acknowledged `installing`/`restarting`
status is likewise a planned disconnect; its latest persisted update status
gives it up to five minutes to reattach. `done`, `failed` and rollback supersede
the expectation. Draining/downloading alone do not postpone loss detection.
The windows are bounded: an expected reconnect is not proof that a disconnected
process is still alive. A worker that never returns is still reported lost;
affirmative stopped-actor evidence on a live connection is never hidden by an
update marker. No parent failure report is manufactured during these windows.

Model credential transport has its own reconnect-aware wait: two minutes
normally, up to five when a head update was announced. Backoff grows from one
to thirty seconds and a new attachment wakes it immediately. A 15-second
unanswered request is retried, including on the same healthy stream, rather
than failing the model turn. Each attempt has a fresh request id; cancellation,
timeout and disconnect remove its old waiter. Explicit authorization refusals
still fail promptly. Valid cached grants bridge an outage; reattachment still
invalidates session model grants so current authorization is checked again.

Credentials are control traffic, independent of ordered journal ingestion,
initial spec refresh and command replay. A session committed just before
shutdown can authorize from its durable row immediately after reconnect;
there is no new-stream session-registration prerequisite. Local subagents ask
as their root session, so credential logs under the root id do **not** mean the
child's request was unanswered. Grant logs include the requested session,
authorization root and request id for correlation.

### Actor evidence

The worker sends evidence on its 10-second heartbeat, independently of the
actor mailbox and journal writes. The head fences it by worker connection and
ownership epoch. Tool activity tracks outstanding tool-call ids, so the first
result of parallel calls cannot turn a still-live tool into model silence.
Loss commits are ordered against replacement connections, newer health
reports and progress. The incident and any orphan/goal projection change
commit together, conditional on the observed owner and journal sequence.
Queuing a parent report rechecks that generation in the same transaction
that retires its waiters.
One nonblocking mailbox probe per actor distinguishes an open mailbox from a
responsive actor: an unanswered probe after 30 seconds reports unresponsive.
The probe never waits in the heartbeat path; recovery has its own state and
bound rather than inheriting a stale probe deadline.
Heartbeats themselves are not progress. Durable events and streamed activity
are progress; repeated recovery diagnostics do not restart the recovery bound.
Held Claude Code adoption uses the same recovery budget: queued input stays
unsent while ownership is uncertain, the first failure is recorded visibly,
and bounded retries do not need another mailbox event. Exhaustion exposes the
existing Retry/Restart recovery controls without bypassing ownership checks.

The realm's subagent settings expose these bounds:

| Setting | Default |
| --- | ---: |
| `liveness_sweep_seconds` | 30 s |
| `liveness_worker_grace_seconds` | 180 s |
| `liveness_model_silence_seconds` | 600 s |
| `session_recovery_seconds` (existing worker recovery bound) | 180 s |
| `liveness_tree_silence_seconds` | 1800 s |
| `liveness_process_sample_seconds` | 30 s |
| `liveness_process_stall_seconds` (minimum wait budget; `liveness_process_min_budget_seconds` is an input alias) | 600 s |
| `background_progress.max_expected_seconds` (cap on declared wait durations only) | 21600 s (6 h) |
| `liveness_escalate_seconds` | 900 s |

Reports and worker-link changes also trigger sweeps. Thus disconnection and
affirmative actor death normally become visible within a minute; model and
recovery waits and the startup/planned-restart exceptions above use their
separate bounds. Older workers without
actor evidence still get worker-disconnection monitoring, but cannot prove
actor death while connected. Upgrade those workers for actor-level coverage.

The head records a loss with its actual cause and the observation time. A
running turn with an explicitly stopped/idle actor is ended visibly rather
than left running forever. It never fabricates an event sequence on the
worker's journal. Recovery and process cancellation remain the worker's
responsibility; declaring a loss is not authorization to launch a duplicate.
An orphan's head projection becomes idle with an error, not startup-failed, so
SendMessage can resume it. Active goals move to `needs_you` under their normal
error policy. Silence alone never cancels an in-flight model request.

## Parents and notices

A new connection generation resets disconnect grace even if no sweep saw
the link live between two drops. Reattachment clears a disconnect incident
without waiting for a heartbeat or a new journal entry. If the loss was
already delivered, the parent gets one `recovered` correction per incident
(`session.liveness_recovered`), not a completion or a restored waiter.
This says only that the worker returned, not that its actor survived.

A lost child yields a failure notice through the existing durable notice path.
The notice carries its session id, last message and progress, and the editable
prompt tells the parent to continue it with SendMessage or restart, not wait.
Failures bypass merge/group delays, not the adaptive repetition guard
(docs/runaway-guards.md). A lost-child notification remains visible even when
its parent's wake is held. Repeated equivalent failures first warn the agent,
then back off, and only persistent repetition pauses for the user.
Continuation starts a new observation generation; stale reports must
not immediately lose a newly resumed child.

Incidents and report command ids are durable and idempotent across sweeps and
head restarts. A loss also sends a user notification, even when the parent's
notice wake is guarded or offline. Repeated losses of the same normalized task
description and error contribute evidence to the adaptive loop guard; multiple
waiters on one incident count only once. Success, genuinely new reports or direct
user input clear the streak. There is no default spending pause or fixed
second-loss stop; an explicitly enabled hourly spending cap still applies.

Before enqueueing a local delegated input, the parent journals its exact
wait record. The head can therefore identify the waiting call even if
the child's actor wedges before journaling that input. Normal foreground
results and terminal background callbacks retire their respective delivery records.
The child's durable local-report receipt also retires the exact consumed input
delivery records covered by that report. This includes SendMessage continuations
and reports after the child's own background work wakes it again, even if the
parent's original detached callback is no longer available. Report-window
membership comes from the worker's shared replay logic, not idle/completed
status, reused tool-call ids or the latest report's sequence alone. An unrelated
earlier report and a queued later input remain pending. Reconciliation is
transactional in either journal replication order and repairs saved outstanding
delivery records when the head opens its database.
A marker that syncs after an earlier loss starts a new observation requiring
fresh evidence, rather than leaving its waiter behind an already-delivered
incident.

A child whose turn ended with background work still running is waiting on
that work, not finished. Its parent must retain the outstanding dependency.
Before a delegated foreground turn journals its end, an actor fence journals
the background callbacks already submitted by its tools. Thus the head cannot
mistake a delayed task-start callback for quiescence. Local settlement also
checks live counted work, and both local and remote reports wait for an idle
foreground and the final terminal background event. Uncounted servers and
watchers do not hold a delegation open.
The sweep covers background work as well as foreground actors. A parent with
pending descendants gets a pending-work summary, with ids and since times,
only after 30 minutes with no recorded progress and no live tool or non-stalled
counted background work anywhere in its tree (including the parent and idle
intermediates). Worker evidence for this exemption must match the live worker
connection and ownership epoch and follow the latest progress. A tool call
or progressing background process can run longer than the silence window without
producing a false alarm; stale evidence, exited processes and stopped actors
cannot exempt the tree. Heartbeats alone still do not reset the progress clock.
The worker separately reports counted background processes and tools waiting
only on subagents: a parent's Task/SendMessage dependency is not itself live
process work and cannot mask a silent child. The existing total background-task
count remains available for actor-loss checks. These distinctions use additive
worker-link fields; upgrade workers for background-process tree coverage.

## Progress of background work

1. **Ownership and exact completion.** A task exit, subagent turn end, or
   answered decision resolves its corresponding wait; a liveness notice does
   not fabricate a terminal event. Linux surveys worker-owned processes for
   inherited `C6_TASK_INSPECTION` markers. A live process with a marker whose
   owning task is no longer live generates an `orphan` incident for that
   session, with the PID, command, start time and task ID. A local foreground
   shell also reports marked processes that escaped its group rather than
   claiming it stopped them. Unknown ownership isn't an orphan observation.
2. **Structural hangs.** A counted local shell with an active `wait_for` is
   `hung` only after every live process is observed in `S` twice in succession
   and the snapshot shows a lock self-deadlock or cycle, a blocked pipe read
   with no observable live writer, a wait on an unreaped zombie, a follower on
   a missing file, or only sleeping leaves and waiting parents without sockets
   or writable regular files other than inherited stdout/stderr capture files.
   Linux uses `/proc` (not kernel stacks); where
   facts cannot be verified they do not imply a hang. CPU, I/O, and output
   counters are evidence only. A running process or a network wait is not by
   itself a hang. macOS may report structural and orphan observations as
   unknown. Remote and opaque native jobs aren't sampled as local process trees.
3. **Wait budgets.** A counted local shell wait gets the larger of the realm's
   minimum budget and twice the nearest-rank p95 of the last 20 completed local
   tasks of the same command class on this worker. Without history it gets the
   minimum. For steps separated by `;`, `&&`, or newlines, the wait gets the
   largest budget among the individual steps and the ordered chain. One
   completion is enough for history. The worker records the whole duration
   under both the first program's class and the chain key. It skips shell
   setup, common launch wrappers and leading assignments, and stops at `||`,
   pipes or background `&`. Dynamic arguments such as `$(git rev-parse HEAD)`
   don't obscure a literal command, verb or interpreter script basename.

   For CI watches and long builds, set `expected_seconds` on the background
   shell launch (applies to each wait on that task) or on `wait_for` (just
   that wait). The larger declaration, capped by `background_progress.max_expected_seconds`
   (at most six hours; a realm may lower it),
   can raise but never shorten the history-based budget. For example, use
   `expected_seconds: 2400` and `timeout: 3600` for a 40-minute CI watch.
   The declaration does not change the timeout or suppress hang detection.
   Expiry produces a `budget` incident with the capped declaration, elapsed
   time, classes, selected history key, budget, sample count, p95 (if known),
   and the available tree. This doesn't stop the task. Repeated budget wakes
   are spaced by at least twice the base budget and require an active wait.

The waking notices `session.liveness_orphan`, `session.liveness_hung`, and
`session.liveness_budget` are editable. An orphan wakes its owner; a hang or
budget notice can end the matching wait. One notice is issued per episode. If
an incident remains open one escalation interval after the wake is queued,
`session.liveness_escalate` wakes the owner's parent, then one ancestor per
interval, then the user. A terminal event or verified recovery ends escalation.
Known incidents don't count as healthy work for tree-silence accounting;
an unobservable task isn't a hang. A `wait_for` call isn't independent live work.

The worker link and `GET /api/v1/liveness` include active process incidents.
Incident and wake IDs are stable across head retries; workers checkpoint active
episodes, marker ownership and duration history in `process-liveness.json`.
The [liveness fault suite](testing.md#process-liveness-faults) supplies synthetic
process snapshots and an injected clock.

## Visibility and tests

Disk exhaustion is an automatic resource wait, not a stuck or lost session.
The worker reports `waiting_for_disk` with the state filesystem's mount and
available bytes, independently of the failing journal. It retries beyond the
normal 180-second recovery budget, with a 5-second initial delay doubling to
5 minutes, and samples free space once a second to wake sooner when 16 MiB
returns. Corruption (`SQLITE_CORRUPT`, `SQLITE_NOTADB`, failed integrity check)
still escalates through the bounded Retry/Restart lane. User notifications and
editable parent notices distinguish the automatic wait from a terminal stop.

Early warnings sample the state directory, worker worktrees and temporary
directory filesystems on the heartbeat tick. Each filesystem warns once below
the larger of 10% free and 20 GiB; a healthy sample clears and rearms it.
`disk_warning_percent` and `disk_warning_bytes` configure the threshold;
`disk_recovery_initial_seconds` and `disk_recovery_max_seconds` configure the
retry cap. New sessions carry these settings and local children inherit them.
The warning uses the existing `failed` notification event until the general
machine notification event is available. Neither sampling nor warnings writes
to the worker journal.

The read-only liveness operation lists evidence and current losses. Activity
includes recent incidents; session/subagent views retain the loss cause until
work resumes. Liveness settings are durable realm settings, with defaults for
older saved settings. Agent-facing prose lives in editable prompts.
`GET /api/v1/liveness` (`system.liveness` in the operation catalog) returns
current evidence and up to 200 recent incidents, restricted to the caller's
realm. Real journal progress or a newly registered local continuation resolves
an earlier loss; metadata edits and heartbeats cannot erase it. The editable
prompts are `session.liveness_lost`, `session.liveness_silence`, and
`session.liveness_notification`.

Tests invoke a sweep with an explicit observation time, or advance a paused
clock; no assertion waits for real grace/model/silence windows. Integration
tests use the Env harness and inject actor death, disconnected workers and
gated model responses. Live tools and grace-period reconnects are negative
controls. Assertions wait for observable conditions rather than sleeping.
Tree regressions advance the observation past the silence window with a live
tool or counted background process, then remove that evidence and require a
single silence notice. Local receipt tests cover background continuations,
self-woken completion, independent out-of-order reports, reused call ids,
either journal replication order, same-batch ingestion, and restart repair.
