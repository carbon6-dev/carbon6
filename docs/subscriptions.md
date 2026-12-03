# Subscriptions instead of polling

Long-running work is observed by state changes, not by model turns spent
reading the same status. A shell command's tool result and background task
record describe its start. Output matching a configured pattern produces a
phase notice; silence while the observer still reports it running produces a
stall notice. Completion retains the existing exit code and bounded output
summary. Native background tasks feed the same observer from upstream progress
summaries and captured output.

## Waiting

Continue independent work before waiting. Then call, for example:

```json
{"task":"bg1","until":"finished","timeout":900}
```

`wait_for` accepts exactly one of `task` or `capability_run`, an `until` of
`finished`, `failure`, `progress`, or `phase:<name>`, and a timeout in **seconds** (1–86400).
For a subagent, `progress` opts in to its next substantive progress update;
use its observed background-task ID. Earlier progress does not satisfy a new
wait, and contentless updates do not resolve it. Ordinary subagent progress is
otherwise quiet; see [Notice scheduling](notices.md#quiet-subagent-progress).
There is one active wait per session. An unknown observer is an explicit error,
not permission to start a polling loop. A successful subscription ends the
current turn, including when its condition was already observed.
Registering the same target and condition again succeeds without extending the
original deadline or creating a second notice. A different valid wait replaces
the old one and says so in the tool result; it does not stop the work the old
wait was observing. If the observer is unavailable, reattach first and then
register the wait with the observed ID. Do not retry or poll in the meantime.
Native task IDs from tool results are resolved to their observed conversation
and run. Ambiguous IDs require a fully qualified background-task ID; the
subscriber never guesses between two live native runs.

Registration, condition evaluation and timeout resolution share one lock. The
condition cannot be lost between inspecting state and registering a wait, and
its timeout cannot publish a second wait result. Other progress notices for
that target are non-waking while subscribed. The matching ordinary completion
is also non-waking: the one-shot subscription result is the waking input.
If the task ends without reaching the requested condition, the wait reports
that and clears. Timeout does **not** kill or declare failure of the underlying
work. After a timeout, later ordinary task completion can still report a new
outcome.

A user message, decision answer sent as a message, session message, or
delegation (`SendMessage`, local or remote) also clears the wait. The agent
receives the message and a result explaining what woke the wait; the observed
task continues. This applies to a wait on a running or queued background
command as well as to a capability run. The message supplies the wake, so the
wait result does not trigger an extra turn. Task progress and stop-hook
notifications are not messages for this purpose. To keep waiting after reading
the message, register a fresh wait.

An accepted wait leaves concurrent inputs in the inbox for the next turn; it
must not consume a condition notice and then end without letting the model
read it. Calls after `wait_for` in the same tool batch are not executed.

The bridge advertises `wait_for` as a core tool. A separate successful-wait
post-tool hook ends the native agentic loop without issuing an interrupt to
its background agents. A failed subscription does not end that loop. Native
upstream task notifications remain owned by the native runtime; integration
must also verify its self-started notification behavior, not just the number
of carbon6-scheduled wakes.

## Progress settings

Agents' persisted limits include `background_progress`. Null uses defaults.
An explicit object is decoded as:

```json
{
  "stall_seconds": 300,
  "phases": [
    {"pattern":"Compiling", "phase":"compile"},
    {"pattern":"Running tests", "phase":"test"},
    {"pattern":"Blocking waiting for file lock", "phase":"lock-wait"},
    {"pattern":"test result:", "phase":"test-summary"}
  ]
}
```

Patterns are case-insensitive **literal substrings**, not regular expressions
or provider-specific rules. Projects can replace them. Matches split across
pipe reads are retained in a bounded suffix; all phase transitions in a shared
read remain observable, so a subscriber cannot miss a short-lived phase.
Repeating the same phase is not another notice. Native captured tails are
aligned before feeding the observer so retained output is not replayed as new
progress. Phase notices contain the phase name, not raw log excerpts.

`stall_seconds: 0` disables silence notices. A silence episode produces at most
one stall notice; fresh output resets its deadline. Stalled does not mean
failed, stopped, or dead. Terminal tasks do not produce stall notices. Output
observation and timers do not call a model. Settings refresh on running sessions
and are inherited by local subagents. Keep-warm continues to classify an active
subscription as a background wait even if its condition outlives the process.

## Capability observers

The generic adapter is `Background::observe_capability`. A capability runner
supplies its run ID, description, structured lifecycle, optional phase, exit
code and summary **on state changes**. The adapter namespaces IDs separately
from shell tasks and uses the same one-shot registry, notices and keep-warm
liveness. `wait_for {"capability_run":"run-a", ...}` uses the unprefixed run ID.
No project-specific status command, service, endpoint or capability name is
built in. The project capability executor wires queued tool responses and the
head's durable child start/end transitions into this adapter. Structured
statuses (including `running`, `succeeded` and `product-failed`) are phases;
terminal results are validated against the accepted capability result schema.
The head forwards changes to the current parent owner, without polling or a
model call. These live observations are advisory; after recovery an unrestored
wait reports observer unavailable. The adapter is not a remote status scraper.
Mirrored capability lifecycle events are non-waking: the capability's existing
child-report path remains responsible for ordinary completion, while an
explicit subscription owns its one-shot condition notice. Registering a
queued run does not start an unsolicited model turn.

## Polling feedback and editable prompts

`session.background_wait` provides the subscription guidance and tool
description. `session.polling_detected` provides the one-time feedback note.
Both are editable in the prompt catalog. The base prompt also steers background
work toward subscriptions.

The shell detector recognizes a loop containing a status check and `sleep`,
and adjacent identical read-only status commands (including across consecutive
turns). A single status check is allowed; mutating commands and ordinary loops
are not repeated-status reads. It returns feedback once per turn, not a
permanent permission denial. This is deliberately conservative token-shape
detection, not a shell parser or security boundary.

The native polling hook is its own Bash pre-tool entry and hidden worker
command. It detects loop-shaped polling, reads the editable note from the
process's private directory and uses an atomic create-new marker for once-per-
turn feedback. It neither rewrites commands nor replaces other preflight hooks.
The successful-wait post-tool entry is independent of that feedback marker.
Ordinary filesystem/FIFO gate loops are not status-service polling and remain
allowed; a shell `test` or `[` alone is not evidence of a status query.

## Notices and recovery

Progress, stall and subscription outcomes enter the existing notice path. They
do not invent terminal background-task records or bypass notice merge windows,
spending controls or runaway detection. Once queued, they are durable inputs
with the normal consumed-once semantics. A wait's notice identity comes from
its tool-call ID.

Observer state and its timers are worker-local, not a durable remote
subscription service. Recovery checks the latest registration, ignoring
idempotent repeats and superseded waits. If it has no queued or consumed result,
recovery emits **observer unavailable** once under the original call identity.
The agent can reattach and register a fresh wait; recovery does not pretend
that the condition held or silently leave the session waiting.
An already queued or consumed result is never replaced by this recovery note.

## Verification

Deterministic tests cover phase text, split patterns, silence episodes, continued
output, already-finished targets, structured capability phases, exactly-once
condition/timeout resolution, idempotent and replacing waits, message wakes,
loop and repeated-status feedback, native hook composition/reset, notice batching
and recovery. Mock-model tests check that
waiting records the tool result and ends without another model call or draining
a concurrent notice, and that each mailbox route joins the message and wake
result in one turn without stopping the observed run. Timers use paused or explicitly injected clocks; no test
waits for elapsed wall-clock time to prove a subscription deadline.
