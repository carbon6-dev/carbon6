# Background work and session messages — Design

Status: built (2026-10-31), steps 1–4; §9 lists what each leaves to later. S3's merged session-sheet jobs and producer identity links are implemented (2026-11-07); see §4 and docs/session-header.md §3.

The main agent stays free to talk while its work runs in the background. A background task that ends always reaches its session, whether the session is mid-turn, idle or reloaded after a restart. Sessions can also message each other within a realm, across workers, fire and forget.

Background output also supports configurable phase and silence observations.
Use `wait_for` to end the current turn until a task
condition holds, instead of tailing logs or running a shell sleep loop. Its
one-shot outcome uses the same notice scheduler; keep-warm treats the
subscription as a background wait. See [Subscriptions](subscriptions.md) for
settings, native hooks and observer recovery.

### Shell completion and final output

Pipe-backed background shells publish their terminal event only after both
stdout and stderr readers have stored their final bytes. Foreground Bash and
SSH shells use the same EOF drain. A command exiting is not itself proof that
its pipes are empty: a descendant may still own a writer. On exit, carbon6
kills remaining members of the command's local process group, then drains the
pipes. On Linux and macOS, a local foreground Bash result reports the observed
survivors when cleanup kills the group, listing up to five PIDs and commands.
If it finds descendants carrying the launch marker outside the group, it
reports them separately as still running outside carbon6's control.
Launch long-running work with `run_in_background` rather than leaving it behind
with shell `&`, so carbon6 can track it.

There is no scheduling grace period for normal output. Pipe hangup proves all
writers are closed even when unread bytes remain; draining those bytes has no
deadline. If a child escaped the process group and keeps a writer open, the
drain has a one-second detached-writer deadline (including continuously writing
children). That exceptional terminal result explicitly says **output may be
incomplete: output may continue from a detached child**, in the event, retained
output and inspection view. Capture-size limits still apply independently.

Restartable held shells use regular output files rather than pipes. Their exit
file is atomically published and defines a final file-size snapshot; carbon6
waits for both file followers to consume it before publishing, without a reader
scheduling deadline. A
surviving process group is killed and the result marked possibly incomplete.
Regular-file snapshots cannot establish pipe EOF or capture subsequent writes
by descendants that escaped the group.

## 1. Where things stand

- **Claude Code ran one process per turn** (before step 1). carbon6 started `claude -p`, wrote the prompt to stdin and closed it. The CLI does not exit at its first `result`. It waits for its background tasks, takes each `task_notification` and starts a turn of its own on it. It exits when none are left, or when `CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS` runs out (default 10 minutes), killing the tasks still running. carbon6 read until the process exited, so one carbon6 turn stayed running for as long as any background task did. As a result:
  - Your messages wait in the inbox until the process exits ("inputs that arrive mid-turn are left in the inbox and start the next turn").
  - Esc kills the process group, background tasks included. They are marked lost.
  - A background task that never ends, such as a server, keeps the turn open for good.
- **carbon6's `Task` and `SendMessage` for Claude Code were foreground only** (before step 2), because nothing could deliver their notices.
- **Originally, notices lived in memory until a turn took them.** §5 now records notices before delivery and rebuilds the held batch and guard state from the journal. After a journal failure the actor also retains its mailbox, inbox and tool sinks while rebuilding its conversation, so callbacks already in flight and inputs not yet recorded do not depend on head redelivery.
- **Sessions cannot message each other.** `SendMessage` reaches only the caller's own subagents, in process, on the same worker (`subagent.rs:424-452`). The head can put a user message into any session on any worker, durably (`sessions::send_input`). It cannot send a notice, and no tool asks it to message another session.

### What streaming input does (tested 2026-10-30, CLI 2.1.311)

`claude -p --input-format stream-json --output-format stream-json --verbose --replay-user-messages`:

- **The process stays up between turns.** Closing stdin makes it exit 0.
- **Each turn runs from `system/init` to `result`.**
- **Narration before tools stays visible as a summarized update.** Claude Code 2.1.311 sends some visible updates as `thinking` blocks, identified by zero-based `narration_block_indexes` on the assistant frame. The worker preserves those indexed blocks as Narration, for both the parent and mirrored subagents; genuine reasoning remains Thinking. Indexes refer to the original content array, before empty or unsupported blocks are removed. Narration travels through the durable protocol and HTTP API as its own block, rendered as a quiet, visible **Summarized update** item regardless of **Show thinking**, not as ordinary reply text. Each summary retains its own item boundary for a possible later action; no full-text request action is implemented.
  - The local Claude JSONL's `thinkingDisplay: "updates"` is not the classifier; the SDK derives the indexes from the signature's `block_kind`. Partial `thinking_delta` events still use Thinking until the durable assistant event identifies and replaces them. The recorded Coordinator fixture `recorded_coordinator_summary_keeps_narration_provenance` covers an empty thinking block, a non-empty narration block and two tools in the same Claude message, both split into frames and combined.
  - Historical events retain their original Text/Thinking classification; no wording-based backfill or DB migration is performed. New summaries remain searchable and keep their label in Markdown exports and textual handoff context. Actual replies, tool cards and icons keep their existing rendering. Summaries are not counted as ordinary replies or agent steps.
- **It wakes itself.** A background task that ends while the process is idle gets a `task_notification`, and the CLI starts a turn of its own on it. That turn has no echoed user message.
- **A message written mid-turn joins the running turn** at its next model call. With `--replay-user-messages` it is echoed back when the CLI takes it, not when it was written.
  - Waiting messages appear at the end of the scrolling transcript, directly after its last item (including a streaming reply), not pinned above the composer. Short or empty transcripts leave them high in the pane; scrolling up leaves them behind, and following the latest keeps the trailing waiting rows in view as the agent writes. There is no separate waiting-area scroller. Each row keeps its right-aligned × take-back and, when with the agent, **Send now** actions. Failed deliveries remain in their existing **Not delivered** transcript rows; the status row and held-notices pill are unchanged.
- **`{"type":"control_request","request_id":…,"request":{"subtype":"interrupt"}}` stops the running turn.** The CLI answers `control_response` success, then sends `result` with `error_during_execution`. Background commands keep running and still wake the agent later. A queued message becomes the next turn.
- **But an interrupt also ends Claude Code's own background agents** (tested 2026-11-01, CLI 2.1.311). An Agent-tool subagent started with `run_in_background` (`task_type: local_agent`, `is_backgrounded: true`) was still working when an interrupt arrived during a later turn. The CLI then sent `task_updated` with `patch.status: "killed"` and `task_notification` with `status: "stopped"` for it, and for the agent's own command, and `background_tasks_changed` listed no tasks. A background command (`local_bash`) survives an interrupt (tested 2026-10-30). A plain interrupt can't spare them; **Send now** (next) can.
- **Send now interrupts only the main turn** (tested 2026-11-02, CLI 2.1.311). The interrupt request takes more fields: `send_now` (bool), `message_uuid`, `cancel_queued`, `for_user_message_uuids` and `worker_epoch`. With `send_now: true` and `message_uuid` naming a user message already written to stdin (and `cancel_queued` unset), the CLI takes a path that never stops background agents. Its `control_response` says how in `response.send_now`:
  - `"delivering"`: it moves whatever holds the turn (a foreground command, a foreground subagent, an MCP call) to the background, sends `task_updated` with `patch.is_backgrounded: true` for it, and delivers the message into the **same** turn, which ends `success`. Nothing is stopped: the moved command and the background agents finished normally.
  - `"stopped"`: it stops only the current turn (`result` with `error_during_execution`, the foreground command `stopped`), and the message starts the next turn. Background agents run on.
  - `"nothing_waiting"`: the message had been taken already.

  `"delivering"` needs the message to be a person's: `"origin": {"kind": "human"}` on the user line, beside its `uuid`. Without it the answer is `"stopped"`, which still spares the agents. Remote flags gate the path; they default on. An older CLI answers without `send_now` (and may have taken it as a plain interrupt).
- **The echo carries the `uuid` we sent** (`isReplay: true`). `result` also lists the inputs that turn took (`user_message_uuids`). Rechecked 2026-11-22 with the real CLI 2.1.314 against an isolated loopback mock API (dummy key, temporary home/config/cwd; no user sign-in): inputs written during a blocked model request and a blocked Bash tool were not echoed while blocked. After the tool finished, stdout ordered its tool result, both inputs' replay echoes in stdin order, then the next assistant response. The next API request contained both inputs alongside that tool result. A no-tool control took the waiting input in a new turn instead. The `user` tool-result frame has its own UUID and no `isReplay`; it is not an input acknowledgement. The worker matches the replay UUID to the pending input and logs its `User` at that exact stream position, once. A result's UUID list remains a fallback for an input not echoed; a later assistant frame alone does not place it.
- **`set_model` switches the model in place.** It answers with the new model and echoes a local command, with a `uuid` of its own.
- **`stop_task` with the CLI's `task_id` stops one background task.** Its `task_notification` says `stopped`.
- **Closing stdin while a task runs:** the CLI waits for the task, takes its notification in a turn of its own, then exits.
- **An unknown control request** gets `control_response` with `subtype: "error"`.

## 2. Goals

1. Messaging a Claude Code session while it works reaches it at its next step, as in carbon6's own sessions.
2. Esc stops the turn, not its background work. (Claude Code's own background agents stop with it, which carbon6 can't prevent, so Stop and Esc ask first while any run; Send now spares them. See §1 and §4.)
3. Every background task that asked to notify reaches its session, through restarts and guard pauses.
4. carbon6's `Task` and `SendMessage` run in the background under Claude Code too.
5. A session can send a message to another session in its realm, on any worker.

Not goals:
- Background tasks that survive a worker restart (shells run detached, then reattached). That is later work.
- Messages across realms (grants). That is later work too.
- Ask-and-wait messages between sessions.

## 3. Words

- **Notice:** input the agent did not get from you: a background task's end, a subagent's report, or a session message. It joins a running turn at its next step. In an idle session it either starts a turn (**wakes** it) or is **held** for your next message.
- **Self-started turn:** a turn the Claude Code CLI starts on its own `task_notification`.
- **Session message:** a notice sent by another session's agent with `message_session`.

## 4. A long-lived Claude Code process

### Lifecycle

- **Start.** A Claude Code session's actor starts its process with the first input that needs it. It passes `--input-format stream-json --replay-user-messages`, plus today's flags (`--resume` or `--session-id`, model, effort, settings and `--mcp-config`). A new conversation's preamble goes in front of its first message, as now.
- **Transport and exit.** In-turn held FIFO writes stay cancellable under backpressure, including an initial report delivered between turns. Stop retires a runtime with a partially written input; the next turn never appends to that partial JSON line. The output follower observes wrapper exit even without a `code` file, drains final output and reaps its child. A running turn that loses its process ends with an error instead of holding the update drain indefinitely (docs/restarts.md).
- **Keep it up** while any of these holds:
  - a turn is running;
  - a native background task is running (`Background::list`, kind `claude_code`);
  - a carbon6 background subagent of the session is running;
  - the last turn ended, or Claude Code last wrote between-turn output (including task lifecycle updates), less than `claude_code_idle_minutes` ago (default 15).
- **Close it** by closing stdin, and kill the process group if it hasn't exited within 10 s. The next input starts a new process with `--resume`.
- **The model is switched in place** with `set_model` at the next turn, so a switch keeps the process and its tasks.
- **Restart it** when what it was started with changes and no background task would be lost: its conversation, its effort or its hooks (`claude_code::Launch`). While tasks run, the old process carries on.
- **A handoff to carbon6's own loop** waits while Claude Code's own tasks run (§8), then stops the process (`Process::stop`).
- **The CLI's own wait limit** (`CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS`) applies only once its input is closed (tested 2026-10-31: with input open, a task outlived a 15-second limit and woke the agent). carbon6 closes it only when idle with no tasks, or when the worker is gone, so the limit is set to 5 seconds: a process whose worker crashed stops its tasks and exits instead of working on unread.
- **The idle time** is the `claude_code_idle_minutes` setting (default 15). Between-turn output refreshes this clock before the actor rechecks it: when a long-running task completes, fails or stops, its notification starts a fresh idle interval, not the already-expired interval from the last foreground turn. Otherwise the actor could close stdin before Claude Code's self-started reply arrives; shutdown waits for exit but does not map output into turns. A self-started assistant message (even without a new `system/init`) opens a recorded task-notification turn, including its tool calls, and cancels any pending fallback wake (§5).
- **A self-started turn ends** on its top-level `result`, or on the CLI's authoritative `system/session_state_changed` with `state: idle` when no native tasks remain. This does not confirm delivery of inputs whose receipts are still missing. The worker requests these edges with `CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS=1`; older CLIs still use `result`. A trailing result after an idle edge does not start another turn. Silence, `status: null` (compaction ended), and an empty background-task snapshot are not proof that a turn ended. If neither end arrives, the update drain deadline still caps how long the turn can hold an update.

### Session sheet and job identity (S3)

Implemented November 7, 2026, from the settled session-sheet design
doc:01a1b213-b669-724c-aa62-8e56284126f3:

- **Phone:** the ring opens Changes and Terminal only, then Running now, History and Session details. Files stays in Actions on phone and desktop, omitted over SSH; there is no Files/Outputs button row. Only when outputs exist, the glance/Details shows Newest outputs (up to three) and Show all, even for a single output. Nothing is shown for an empty outputs list; the existing pane routes remain.
- **Desktop:** wide tiles keep expanded metadata and conditional recent outputs above one merged Running now list, then History and Usage & configuration. Do not repeat that live-work list above the composer. A narrow tile keeps quick access in the ring popover (Running now, compact Session details, History) and retains its existing background-work entry above the composer. See docs/session-header.md §3 for metadata and empty-state rules.
- **Status route unchanged:** phones retain the conditional whole-row opener above the still-mounted composer for working, waiting, last-turn errors and positive background counts, including subagent waits and held notices. An otherwise idle session has no status row. **1 background task / N background tasks** is positive-only and independent of the main agent's Working state. Foreground-only work is excluded; a linked native mirror never adds another job. Approvals/questions/errors still use their existing status/card routes.
- **Rows and drill-ins:** the job's title opens Inspect. When the job list itself has at least 20rem of room (not a viewport breakpoint), drawn Inspect and, only for stoppable jobs, Stop icon buttons replace ⋯. Narrower lists keep ⋯. Row controls retain at least 44px touch targets. Stop opens the labelled actions drill-in without sending a request: choose Stop this agent/command there to confirm, or Back to cancel. Inspect also links to Actions, so every action remains reachable even for ended jobs with no row Stop. Inspect is read-only, with full name/state, elapsed, visible-only refresh, known run outcomes/raw IDs and Open thread for linked children. Stop targets only the selected job, reports errors, disappears when it ends, and is disabled both in the row and in Actions when the worker is offline or current session state is unavailable; the row tooltip explains why, and known offline state is labelled stale. Inspect and Actions remain reachable. The observed mirror is not itself stoppable, but its real native task retains Stop. Back returns through the drill-ins and restores landing scroll. A quiet live list says Nothing running now.
- **History:** only ended identities appear there, newest first. Its row adds positive counts of the distinct jobs' **latest** failed/interrupted outcomes, not accumulated attempts; a resumed job's earlier failure remains in Inspect, not its current problem count. All / Failed / Interrupted filters and 30-row Show more increments provide client-side pagination over known history; ended jobs do not expand landing.

**On-demand shell inspection.** `GET /api/v1/sessions/{id}/tasks/{task}`
checks the caller's session visibility. Without query options it returns the
same status and retained streams as before. For a local shell task, opt in to
`processes=true` (a best-effort process tree with elapsed time, lifetime-average
CPU and RSS) or `files=true` (regular files discovered from writable descriptors or
literal output names; a name alone does not prove a write). To read a bounded
tail, use the exact displayed file path with `tail[path]` and optional
`tail[lines]`, or `tail_path` and `tail_lines`. The catalog takes a
`tail: {path, lines}` object. Each tail is restricted to files discovered for
that task at request time, not an arbitrary path or a directory scan. It reads
at most 64 KiB and returns the requested last lines (default 200); `truncated` says
whether older content was omitted. An invalid or unavailable tail is an error,
not a metadata-only success. Nonlocal and nonshell tasks do not expose local
processes or files this way. After a restart or disconnect the head can still
return lifecycle metadata, but cannot supply introspection from the event log.
These reads do not wake the model, consume the output cursor, or add worker-side
polling, background sampling, durable storage, or events. The Inspect panel
requests a snapshot when opened, then at most once every three seconds while
visible, with no overlapping requests. Only an opened file tail is refreshed;
closing the tail removes it from requests, and closing or hiding Inspect stops
refreshes and aborts its pending request. This visible-only refresh replaces
the task inspector's manual Refresh button. Command lines and tails use the
same session secret redaction as captured task output.
Live discovery also verifies an inherited launch marker before trusting a
numeric process group, so a recycled PGID cannot expose an unrelated task.
Held tasks preserve that launch identity across worker restarts; legacy tasks
without it can expose only literal named-file hints, not live group members.

**Producer links, not names.** `tasks.rs::jobs` joins a child to its task IDs
through `SubagentSpawned.background_task_id`, retaining distinct same-title
jobs. A background `SendMessage` continuation records another
`SubagentSpawned` for the **same child**, with its new call/task IDs and
original delegation metadata (`subagent.rs::link_continuation`). Earlier links
remain valid; no new child is created. The UI selects the latest run by start
event sequence (including timestamp ties), uses that run's elapsed time, and
prefers the child's human title over the original description and Background
agent fallback, never the raw `continue …` task description. A child-only
fallback without run-start evidence says Elapsed unknown rather than using
the child's lifetime as this run's duration. Local idle continuations write
the link before delegation; remote idle continuations write it after the
head accepts the input. The remote head enqueues before replying, so the
remote link is not guaranteed to precede execution.

For native Claude tasks, `claude_code.rs::Mapper` retains the exact registry
ID returned by `start_native`, keyed by explicit `tool_use_id`. If the native
task starts before the agent mirror exists, the initial spawn carries the
link. If it starts after the mirror, another spawn record preserves the same
child/call/original metadata and adds the link to that child's existing parent
log. Replaying the same start adds no duplicate link. Native `foreground`
remains authoritative: a nonempty link does not promote a foreground task
into Running now; the native lifecycle must move it to the background first.
Joining a mirror preserves `claude_code` kind and native outcome/Stop semantics,
not fabricated process exit codes.

**Compatibility:** S3 adds no public API endpoints or event/protobuf fields,
and requires no schema migration. It reuses existing `SubagentSpawned`, `BackgroundTask`, child
sessions and inspection/output routes. Unlinked native registry runs can
still group by the encoded `[scope, task]` identity, preserving scope while
dropping the run discriminator. An explicit link for any run joins the other
runs with that same scope/task; the latest explicit link selects their mirror
if it changed. No mirror thread link is inferred by name. Historical unlinked
`continue …` task records cannot be retroactively
joined reliably: they remain separate jobs rather than inferring provenance
from titles or raw description text. New producer links do not rewrite old
logs.

### Inputs

- The actor writes each input to stdin as soon as it has expanded it: commands, mentions and `UserPromptSubmit` hooks run as today. It no longer waits for the turn to end.
- **Inputs that start a turn** are logged with `TurnStarted` when they are written, as before.
- **Inputs written during a turn** wait in an `unconfirmed` list. Each is written with a `uuid`; its echo, or the `result` listing it, confirms it. On confirmation the turn appends that input's `UserMessage`, so the log holds what the model saw, in the order it saw it. The head's command row becomes done then, as now.
- **Background work keeps a session showing as running.** A session's displayed status already counts its running side chats and subagents (docs/activity.md, "Session indicators"); it counts its running background tasks too. The head keeps them in `running_tasks` (migration 0059) from the `BackgroundTask` events it ingests, and `Session.tasks_running` counts those that tell the agent when they end plus all of Claude Code's own, which carry no such flag; `Session.servers_running` counts servers and watchers (`notify: false`), which don't keep it running. `display_status` and the finished notification follow `tasks_running`. Narrow desktop tiles retain the quiet background-work entry above the message box; wide tiles omit it while Running now is beside the transcript, and phones use their conditional status opener. These open the merged jobs overview described above, not a second history-heavy task list. Task-only counts read "1 background task" / "2 background tasks", without the redundant "running". Task-ending transcript lines retain both the task icon and success, failure, stop or lost-state icon. Use drawn SVG icons instead of emoji; don't drop icons when changing their artwork.
- **With the agent, not yet taken in.** Once an input reaches the agent while it works (written to the Claude Code process, or pushed into a running carbon6 turn's inbox), the worker logs `InputDelivered{command_id}`. The head sets the command's `with_agent` (migration 0058), and the queue API's `QueuedInput.with_agent` says so. This is not yet a placed transcript message. Waiting bubbles use the ordinary solid message outline. Below each is **× Take this back**, followed by a compact **Send now** only when the worker already has the input. These controls share one right-aligned row on desktop and phones; phone touch padding does not enlarge their visible size. There is no separate Edit, Cancel or bulk queue editor. Send now acts on a worker-held input; it cannot dispatch an input still held at the head. An ordinary Send normally waits for the agent's next step; see the Claude Code exception below. "Queued" means only that the head holds it (the worker is offline, or it waits for the session's turn to start).
  - **Taken in means placed, during the turn.** Claude Code's matching replay echo logs `User{command_id}` between the tool result and the next reply; carbon6's own loop logs inbox messages at its next step boundary, after the tool results and before its next model call. The head marks that command done (delivered), removing it from the queue. The UI also removes the matching waiting bubble as soon as the durable User arrives (live or replayed), without waiting for a queue snapshot or `TurnEnded`. A delayed snapshot cannot restore a message already in the loaded transcript. This matters on WebSocket lag recovery: durable events can be caught up while a queue broadcast is missed. Only untaken inputs retain **Take this back** and **Send now**; after placement they are ordinary transcript messages. If the CLI provides neither a matching replay nor a result UUID, the input stays waiting rather than being guessed taken from the next assistant message.
- **Send and Send now.** While the agent works, the message box has one **Send ▾** button. **Send** (Enter, or ⌘/Ctrl+Enter, the only key that sends on a touch screen) gives the message to the agent for its next step. **Send now** (⌘/Ctrl+Shift+Enter, or from ▾) gives it to the agent at once: it is sent with `send_now` (`SendMessage.send_now`, `UserInput.send_now` field 14). **⏵ Send now** on a message already with the agent does the same for it (`POST /api/v1/sessions/{id}/queue/{command_id}/now`: an `Interrupt` with `send_now` set to its command id, sent like any interrupt, not queued). While the agent is idle, a message sent now is an ordinary message.
  - **Claude Code:** the turn writes the message (with its `uuid` and `origin: human`), then an interrupt with `send_now: true` and `message_uuid` (§1; `Process::deliver_now`). "delivering": the turn goes on with the message and isn't marked interrupted; what held it is a background task now (below). "stopped": the turn ends Interrupted, not failed, and the message starts the next. "nothing_waiting": nothing to do. Each is logged. A turn that ends `error_during_execution` before the answer comes counts as stopped too. An answer without `send_now` (an older Claude Code, which may have taken it as Stop) ends the turn Interrupted, and the transcript says so once per process in a quiet notice: its background agents may have stopped too, and updating Claude Code fixes it. Background agents run on in every other case.
  - **Automatic Send now in Claude Code:** an ordinary **Send** from you that joins the turn is promoted if it is still waiting and the main turn is blocked only on carbon6's foreground `Task` or `wait_for`. Other tools (including native Claude Code tools), background launches, and messages from APIs, other sessions or automation do not trigger it. The message still counts as taken only when Claude Code confirms it. Automatic promotion is disabled once the process is known not to support Send now; explicit **Send now** keeps its existing behavior.
  - **carbon6's own loop:** as before, the step stops and the message starts the next turn (an interrupted turn takes no waiting input into itself; `Turn::run`). Its background subagents aren't affected. The head's assistant conversations do the same.
  - **Older workers** (no `send_now` in their capabilities): the head sends an interrupt before the message, the old Send now. On an older worker ⏵ Send now is a plain interrupt.
  - A message sent now that can't join the running turn (it switches the model, or is `/compact`) waits for the turn to end, like Send.
- **Your messages are a person's.** Each message of yours the worker writes to Claude Code carries `"origin": {"kind": "human"}`; carbon6's notices (task-notification, session-message) don't (`claude_code::is_yours`).
- **Inputs that may join a turn** are those `Inbox::join` gives. A `/compact` or a model switch next in line waits for a turn of its own.
- **If the process exits** with inputs it never took, they go back to the front of the inbox for the next process.
- **Images** go to Claude Code as image blocks; before, they were replaced by a note.

### Turns

- **`system/init`** → `TurnStarted`; the session is running.
- **`result`** → `TurnEnded`:
  - `success` → Completed;
  - `error_during_execution` after our interrupt → Interrupted;
  - anything else → Error.
- **A turn with no confirmed input before it** is self-started. Before its `TurnStarted`, the actor appends a `UserMessage` with `command: "task-notification"`. Its text is the summaries of the `task_notification`s seen since the last `result`, so the transcript shows why the agent woke. The UI describes structured task/report metadata when supplied, or labels an older unstructured event neutrally as "Background notice" (§5).
- **The mapper** keeps its per-process state (calls, mirrored subagents, native tasks) across turns. It closes mirrored subagents at their call's result, as now, and at process exit.
- **Self-started turns** do not run through carbon6's notice scheduler. carbon6 can't prevent them without killing the process; it only shows them, except the one right after you stop the agent, which it stops (Stopping, below).

### Stopping

- **Esc** sends the interrupt request. If no `result` arrives within 5 s, the turn falls back to SIGINT, then SIGKILL, of the process group, and marks the native tasks lost. Background commands survive the interrupt request; Claude Code's own background agents don't: the CLI stops them with the turn, and they're recorded as stopped (§1). Stop sends the same request. Send now doesn't (above), and never falls back to killing the process. carbon6's own background subagents (`mcp__carbon6__Task` with `run_in_background`) run in carbon6's loop and aren't affected.
- **Stop and Esc ask first while Claude Code's background agents run.** A popover by the Stop button says "This also stops N background agents. Stop anyway?", with Stop anyway, Cancel and, when the box has text, **Send at the next step instead** (an ordinary Send). Esc twice (the Stop button reads "Esc" after the first) opens it instead of stopping, and Esc closes it. N counts the session's running Claude Code tasks with `task_type: local_agent` that don't hold the turn: the worker records the CLI's `task_type` from `task_started`, and whether the task is in the foreground (`is_backgrounded: false`), on each `BackgroundTask` (`native_type`, field 9; `foreground`, field 10), which the events API carries (`tasks::background_agents`). A side chat's box doesn't ask (its session is another).
- **A command or subagent the CLI moves to the background** (Send now's "delivering") arrived as a foreground `task_started` (`is_backgrounded: false`). Its `task_updated` with `patch.is_backgrounded: true` records it as a background task: a `BackgroundTask` `started` again with `foreground: false` (the merged job retains that run's original start; `Background::background_native`). A subagent moved so isn't ended by its call's result, which comes then; it ends with its task (docs/subagents.md §8).
- **What ends because you stopped the agent doesn't wake it.** On 2026-11-02 a Stop (with "This also stops 1 background agent") ended the turn Interrupted, and at once a turn began by itself ("▶ the agent was told", "A background task ended.") in which the agent asked what to do. It was Claude Code's (2.1.311): its transcript shows the notification of a background agent that had finished during the turn (queued, `queue-operation enqueue`), dequeued 3 ms after the interrupted result as a turn of its own (`turnOrigin: task_notification`); the journal holds no `NoticeQueued`, so neither carbon6's wake (`WAKE_GRACE`) nor its lost-task notice played a part. So:
  - **The stop's doing** is what ends or starts from your Stop or Esc (the interrupt request) until 5 seconds after the turn ends (`claude_code::STOP_QUIET`). Claude Code reports what the interrupt stopped as `stopped` or `killed`, and flushes its queue at once, so 5 seconds is ample; a task that *completes* or *fails* ended on its own, and from then on what follows is news again.
  - **A turn Claude Code starts by itself in that time** for what it had queued (nothing of yours waiting, and none of its tasks completed or failed since the stop) is stopped as it begins: the worker sends the interrupt on its `system/init` (`Process::turn`, `quiet`), and the turn takes no input of yours (that waits for a turn of its own). If it ends before the model says anything, as it does in practice, it logs no turn (its number is used again: `Process::take_unshown`); if the model got to say something first (an `assistant` message; Claude Code's own "[Request interrupted by user]" line doesn't count), it shows, ending Interrupted. carbon6 can't keep Claude Code from starting it: the CLI dequeues its queue as soon as the result is out, before anything carbon6 writes could reach it.
  - **The notices it was started for stay in Claude Code's conversation**, so the agent reads them with your next message, and the transcript shows them word for word: each as "↳ the agent was told" (a `UserMessage` with `command: "task-notification"`), then a quiet line, "Stopped before replying" (a `Notice` with `quiet`), saying the agent reads it with your next message. Their text is only in Claude Code's transcript (tested 2026-11-02 with 2.1.311: the stream shows the turn's `system/init` and nothing of what started it; `--replay-user-messages` leaves out task notifications, and `task_notification` carries a summary, not the `<task-notification>` text with its note and result). So the worker reads `$CLAUDE_CONFIG_DIR/projects` (else `~/.claude/projects`), `<cwd with each character but a letter or digit as ->/<conversation>.jsonl` (else any folder's file of that name): the main conversation's `user` messages from a task notification (`origin.kind: task-notification`) after the stopped turn's last message, matched by its `uuid` (the stream's uuids are the transcript's), else written since the turn ended, up to whatever follows them (`claude_code::queued_in`). The CLI writes them before it asks the model; the worker waits up to 2 s for them. It never makes the text up: when they can't be read, the transcript says "Claude Code queued a notice we couldn't read" and names the tasks Claude Code reported ended in the turn you stopped.
  - **Tasks lost with the process** because Claude Code didn't stop within 5 s (so its process was stopped) are told to the agent with your next message (`NoticeQueued` with `wake: false`, held like a report without *Wake the parent*; the waiting-notices pill can deliver them sooner).
  - **Unchanged:** a task that completes or fails after the stop wakes the agent as before (Claude Code's own turn for it shows, and `WAKE_GRACE` still applies); Send now stops no agents and isn't a stop here; carbon6's own background subagents and its own loop are as they were.
- **Stopping one task.** A job's actions-menu Stop works for Claude Code's tasks too: the worker sends `stop_task` with the CLI's id, and the task reads "stopped by you". This replaces the planned Stop all; the linked observed mirror is still read-only.
- **Worker restart.** Ordinary held processes survive in `<state>/claude/held/<conversation>/` and are taken up only for the journal-selected confirmed branch (docs/restarts.md §7); dropping their worker does not kill their group. Nonheld processes retain the `<state>/claude/<conversation>.pid` orphan cleanup, with freshly checked ownership rather than trusting a reused PID. A pending Rewind owns cleanup of its old or interrupted-reset keeper before the durable absence barrier; it cannot adopt that runtime for ordinary input. Native tasks whose process cannot be taken up are recorded lost and the agent is told (below). Explicit stopping still cleans the entire group, including descendants that outlive the leader.
- **Replacement waits are not journal failures.** An ordinary group-absence refusal preserves the in-memory turn and cancellable inbox until tracked groups confirm absence. A held `retiring` marker forbids adopting the old runtime for input, including after worker restart. Resumed initial writes are serialized with explicit Rewind publication, not with the full model reply. Tracking/metadata failures still stop the actor; restart does not introduce automatic signal retries for a marked live runtime.
- **A finished task Claude Code doesn't wake for is told to the agent.** Claude Code usually starts a turn of its own when one of its tasks ends while it waits, but not always: a 20-minute build that ended at 02:12 on 2026-11-02 got its `task_notification` and no turn, and the agent waited until you wrote "continue" (other sessions showed the same, up to 25 minutes). So when one of the session's own tasks completes or fails while no turn runs (not one its subagents own: `task_started.owned_by_subagent`), and Claude Code hasn't started a turn for it within 10 seconds (`claude_code::WAKE_GRACE`), the actor queues a `task-notification` naming the task, with its status and output file, using the notice scheduler (§5). If Claude Code wakes by itself, nothing is sent.
- **Lost Claude Code tasks are told to the agent.** Claude Code delivers its own tasks' notices, except for a task lost with its process (a worker restart, a crash of the CLI, a handoff). Then carbon6 queues a notice naming the task, saying that files it changed stay and that it may need redoing. The notice can wake an idle session (§5), unless the process was stopped because you stopped the agent (above): then it waits for your next message.

### Claude Code's own tools

Built 2026-11-03 (design: carbon6 doc "Claude Code sessions: default-deny tool whitelist"). Calls of carbon6's tools over the bridge are checked against carbon6's policies; calls of Claude Code's own tools are not, and before this a session had all of them: its subagents (`Agent`, `SendMessage`, `ListAgents`, `TaskStop`), web search and fetch, schedules (`Cron*`, `ScheduleWakeup`, `RemoteTrigger`), `Monitor`, `Workflow`, artifacts, notifications, plus every MCP server of your settings, the repository's `.mcp.json` and claude.ai's connectors (mail and Slack among them), and skills, plugins and hooks from settings files. Now a session keeps only Claude Code's **coding tools**, and carbon6's tools come over MCP for the rest.

- **The whitelist** is `Bash`, `Read`, `Write`, `Edit` and `ToolSearch` (`session::CLAUDE_CODE_NATIVE_TOOLS`), narrowed by a routing rule's tool list like carbon6's tools are (any profile's naming: a rule without `shell` gives no `Bash`; `ToolSearch` always, since it only finds carbon6's tools). `session::claude_code_native` gives the list, or none for the escape hatch below; it goes into the process's `Launch` (`native`), so a change starts the process again at its next quiet turn.
- **Default-deny, in four layers** (`claude_code::Process::spawn`):
  1. `--tools <the list>` and `--disable-slash-commands`: Claude Code's other tools, skills and commands are never offered to the model.
  2. `--strict-mcp-config` with carbon6's `--mcp-config`, and `ENABLE_CLAUDEAI_MCP_SERVERS=false`: no MCP server but carbon6's.
  3. `--setting-sources ""`: no settings file (user, project or local), so neither your settings nor a repository's bring hooks, plugins, skills, agents or MCP servers. What carbon6 needs comes in its own `--settings` (`session::claude_code_settings`): the extra settings below, the head's hooks, and the built-in plugins `telemetry` and `plugin-authoring` turned off (`enabledPlugins`; `agents-md` stays, since it gives a project without CLAUDE.md its AGENTS.md, and carbon6 leaves project instructions to Claude Code). Auto-memory and CLAUDE.md still load (tested 2026-11-03).
  4. A `PreToolUse` hook on every tool (matcher `*`, first in `--settings`) runs `c6w claude-guard <the list>` (`claude_code::guard`): a call of a tool on the list or of carbon6's (`mcp__carbon6__*`) runs; any other is refused with exit 2 and a reason the model sees. Claude Code lets a call through when a hook fails, so the guard refuses whatever it cannot read rather than failing open. It catches what gets past 1–3: a tool a later Claude Code adds, or a server that connects mid-session.
- **Extra Claude Code settings** (Settings → Agents → Tools in Claude Code sessions; `settings` in the setting, `ClaudeCodeToolChoice.settings_json`, field 6): a JSON object merged into carbon6's `--settings`, in either mode, since with coding tools only Claude Code reads no settings files of its own. The default, when none are set, is `{"includeCoAuthoredBy": false, "gitAttribution": false}`: no Claude co-author or attribution lines in commits and pull requests (`c6_api::CLAUDE_CODE_SETTINGS_DEFAULT`); an empty object means none. Keys carbon6 sets itself or that would undo the lockdown are refused on save and dropped by the worker (`c6_api::CLAUDE_CODE_SETTINGS_PROTECTED`: `hooks`, `disableAllHooks`, `allowManagedHooksOnly`, `enabledPlugins`, `extraKnownMarketplaces`, `env`, `mcpServers` and the project MCP server switches).
- **The startup check.** The first `system/init` of each process (`Process::check_init`) is logged (version, tools, MCP servers, plugins). If a locked-down process has anything beyond its list, carbon6's tools, carbon6's server and `agents-md`, the transcript says so once (a quiet `Notice`): a sign that a Claude Code no longer honours a flag.
- **Web.** With Claude Code's own web tools off, carbon6's come over MCP: `WebFetch` always, `WebSearch` where a search provider is set up (Settings → web search) and, for Brave and Tavily, the session has its key secret (`session::claude_code_extras`). Calls go through carbon6's policies.
- **The escape hatch, for now:** Settings → Agents → "Tools in Claude Code sessions" → Claude Code's own tools → **All, as without carbon6** (`native_all` in the setting and in `ClaudeCodeToolChoice`, field 5): none of the above, as before, except that carbon6 now always passes `--settings` with the extra settings (and the head's hooks). It travels with every message like the rest of the setting. To be removed once coding tools only has been verified in use.
- **Not a sandbox.** `Bash` can still reach the network, run scripts or another agent CLI; this limits which tools the model is offered and which calls go through carbon6, not what a shell command can do.
- **Older workers** ignore field 5 and the whitelist: their sessions keep all of Claude Code's tools until the worker is updated. An older head sends no `native_all`, so a new worker locks down.

### carbon6's tools and notices

- **Which of carbon6's tools Claude Code gets** is a setting: Settings → Agents → "Tools in Claude Code sessions" (`claude-code-tools`, per realm). Since 2026-11-02 it is **automatic** by default: every carbon6 tool the session has in carbon6's own loop, without those Claude Code keeps its own of (files, shell, plan, skills, its own background tasks; web too when it keeps all its tools): the subagent tools (`Task`, `SendMessage`, `TaskOutput`, `TaskStop`), `doc`, `MessageSession`, `ListSessions`, `PublishFile`, `Remember`, `Forget`, `Notify`, `TodoAdd`, decisions, task cards, kits, templates, apps, `Work`, series and records, the API reference, and the memex, mail, calendar and chat tools where the session has them (`session::claude_code_tool_names`). **Chosen by hand** offers only those named (any profile's naming; an empty choice means none); a list saved before automatic existed reads as chosen by hand. A routing rule's tool list narrows either, except the subagent tools and `doc`, which it never narrowed. The choice travels as `ClaudeCodeToolChoice` (`automatic`, `tools`, `core`, `core_chosen`, `native_all`) in `CreateSession.claude_code` (field 35) and in **every message's** `UserInput.claude_code` (13), so a running session takes a change up with its next message; the head also fills fields 33 and 34 (automatic: every tool) for older workers.
- **Some tools are loaded up front; the rest wait behind Claude Code's tool search.** Claude Code defers MCP tools: it shows the model their names and loads one when the model searches for it, which keeps each turn's prompt small. The bridge marks the **core set** with `_meta: {"anthropic/alwaysLoad": true}` in `tools/list` (Claude Code 2.1.314 honours it per tool), so those are in the prompt from the start. The core set is part of the setting ("up front" in its UI); by default `Task`, `SendMessage`, `doc`, `Work`, `Remember`, `Forget`, `TaskPropose` and `TaskWithdraw` (`session::CLAUDE_CODE_CORE_TOOLS`). carbon6 doesn't turn tool search off (`ENABLE_TOOL_SEARCH`): loading every tool would add tens of thousands of tokens to each turn's context.
- **carbon6's guidance is in Claude Code's system prompt** (`--append-system-prompt`), where carbon6's loop has it, instead of only the MCP server's instructions (which Claude Code weighs less; they keep one line about the tools). It is the editable prompt **`session.claude_code`** (Settings → Prompts: that the tools are `mcp__carbon6__<Name>`, what they cover, and to find those not loaded with tool search), then the guidance for the tools the session got: the memory section with your notes with `Remember` or `Forget`, the task-card guidance (`session.task_cards`) with both task-card tools, the memex brief with the memex tools (`session::claude_code_system_prompt`). It stays the same for the life of a process, so it is cached.
- **A running session takes up changes at its next quiet turn.** What a process was started with is its `Launch`: its conversation, effort, hooks (`--settings`), the system prompt above, the bridge's tools with those up front, Claude Code's own tools it keeps, and the worker's build. When a turn needs a different one (a change of the setting, of your memory notes or of the prompts, or a new worker), the process is closed and started again with `--resume`, so the conversation continues, and the transcript says "Claude Code started again" (a `Notice` with `quiet`: shown, never sent as a notification). Never mid-turn, and never while the process has background tasks or agents of its own running (a restart would end them): it keeps the old settings until a turn starts with nothing running (`Process::idle_until`).
- **carbon6's policies apply to the bridge.** Claude Code runs the head's command hooks itself (`--settings`), and they see `mcp__carbon6__*` calls too, but it doesn't know carbon6's policies (Settings → Policies). So the bridge checks each call against the session's policies before running it (`Policies::check`), under both the tool's own name (`doc`) and the name Claude Code knows it by (`mcp__carbon6__doc`). A deny rule refuses the call; an ask rule holds it, logged as an approval at the Claude Code call it belongs to, until you answer in the UI (an interrupt ends the wait). Tools exposed over the bridge from now on get this for free.
- **The MCP bridge registration lasts as long as the process,** not one turn (built in step 1). Its `Entry` holds the running turn's cancel token, set at each turn's start (`Registration::set_cancel`), so stopping a turn still stops its foreground subagents.
- **`Task` can run in the background; `SendMessage` always does.** `SendMessage` returns a task ID immediately; use `wait_for` on that ID to wait for the report. The bridge also serves `TaskOutput` and `TaskStop` (`mcp__carbon6__…`): carbon6's `bash_output` and `kill_shell`, for carbon6's subagents only, since Claude Code's own tools don't know carbon6's ids. `Task` names `mcp__carbon6__TaskStop` as what stops one. A report reaches the process as described next: it joins a running turn or starts one, and if the process has closed in the meantime, the next one resumes the conversation and takes it.
- **A carbon6 notice for a Claude Code session** (a background subagent's report, a session message) follows the usual rule:
  - written to stdin now if a turn is running;
  - written now if the session is idle and wakes;
  - held otherwise.
  It is wrapped as `<task-notification>` or `<session-message>`, as in carbon6's own sessions.

## 5. Notices that are never lost

### Input provenance in subagent reports

- A subagent's unasked report names the input's known source: a session message, its own resume, an API caller, or the browser page's human input. API input names only the token's display name (`api_origin`), never its secret. Catalog/CLI `sessions.send` and direct HTTP sends retain the same provenance.
- Only the server's browser page path sets `UserInput.human_origin` (field 16): the UI supplies `X-C6-Realm` (`c6_realm=` for requests without headers), plus a verified cookie when sign-in is required. With sign-in off, the page marker alone represents the person. API tokens take precedence over page context and cookies in either mode; request bodies and internal/agent execution cannot claim human origin. Workers retain it as `UserMessage.human_origin` (13), including edits to queued input. Authority to act on your behalf is not evidence that you typed the input.
- Unknown and older input stays neutral in the updated reporters: **Sent to subagent …**, not **The user messaged …**. No history migration guesses who sent an old message. The additive fields work head-first during an update: old workers ignore the new input field, so a new head treats their events as unknown for remote reports and Watchers; updated workers preserve the bit, and an older head's input remains unknown. An old worker's own preformatted local report keeps that binary's old wording until the worker is upgraded. API provenance, when present, takes precedence over a human bit.

### Direct message attribution

- The HTTP transcript's optional `origin` describes `human`, `api` (only
  `token_name`, never a credential), `session`, `task_card`, `task_card_answer`, or
  `unknown`. Task-card provenance is recorded only for new card starts/answers
  (docs/task-cards.md §4), not inferred from historical text or session labels. Catalog sends and
  direct sends use the same authenticated caller, as do initial prompts for
  sessions, Ask and side chats; request bodies cannot supply provenance. Acting
  with the user's authority is not evidence they typed it.
- API and unknown/internal inputs reuse the other-session card, labelled
  **Sent via the API · token c6-cli-zmbp** or neutrally **Message · origin unknown**. An API
  caller without a display name says **Sent via the API**. Cards retain content,
  attachments, expansion/hook context and Ask on desktop and phone. Edit and
  Rewind are unavailable only for positive nonhuman provenance: API, another
  session, delegation or agent notices. Unknown alone never bars those actions,
  but is not relabelled human. Folded turns and catch-up summaries preserve the
  distinction too. Browser-page input keeps the user's bubble and actions with
  sign-in off or a valid sign-in cookie. The head and worker use the same rewind rule.
- New task-card initial prompts say **From a task card**, and button answers
  say **Answer to a task card**. Their Edit/Rewind eligibility remains exactly
  that of unknown input, including the existing delegation and notice guards;
  this attribution does not add an action restriction. Folded turns and catch-up
  retain neutral automation attribution rather than calling these human input.
- `UserMessage.origin_recorded` (15) distinguishes explicitly unknown input
  from legacy records. The head marks newly ingested old-worker messages, so
  missing origin is neutral during head-first upgrades. Already stored events
  without provenance and legacy HTTP events with no `origin` retain their existing
  presentation; they are not backfilled with a guessed human identity. Replay does not rewrite
  those records. No database migration is needed.
- Updated native and Claude Code workers label API and automation input before
  the model sees it, including mid-turn input and history replay. The transcript
  keeps the original text. An old worker still has its binary's old model-input
  behavior until upgraded; the updated head's transcript is neutral meanwhile.

### Record before deliver

- When a notice is queued for a session, its actor first appends `NoticeQueued{command_id, text, command, wake}` to that session's log (`Actor::notice`). Then it delivers it: into the inbox, or held (`deliver_notice`). Scheduling can append a new record with the same `command_id` to update its `reason`; this still represents one input. The head leaves the queue records out of the transcript, which shows the notice when a turn takes it.
- Its `command_id`:
  - a background task's end: `task:<task_id>:<state>`, so the same end cannot queue two inputs;
  - a local subagent's report: `subagent:local:<child>:<turn-end-seq>`, stable across retries; the child records its receipt only after the parent durably queued the notice (or its waiting call's result/background notice was recorded);
  - a remote subagent's report ([remote-subagents.md](remote-subagents.md)), which the head sends until the parent logs `SubagentReported`: `subagent:<the head's command id>`, so one sent again is not told twice;
  - for a session message (step 4), the head's command id, which also gains `from_session_id`.
- **When a turn takes the notice,** its `UserMessage` has the same `command_id`.
- **Readable transcript rows.** Optional `task_notice` metadata (`kind`, `title`, `session_id`, `status`, `markdown`) travels with the queued notice, its delivered `UserMessage`, and remote `DelegationEnded` reports. The closed row keeps its corner-arrow icon and one small line: for example, "Report from zmbp ops · finished" or "Background command finished: Run all checks". Long titles truncate rather than widen a tile; the full description remains in the summary's tooltip. Expanding shows the readable Markdown report first, a link to its session when present, then a separately folded "Raw text the agent received". The model's original text is unchanged. Labels never infer a sender by parsing that text. Older workers/events without metadata show "Background notice" and an explanation above the raw-text disclosure, not a claim that a person sent it. These are additive protocol/API fields; no database migration or historical rewrite is needed.
- **On load** (`SessionManager::load`, `notices_of`), the actor restores pending notices by `command_id`. A `UserMessage` with that ID marks the notice as taken. This covers worker restarts and actors that stopped mid-turn. A Claude Code session's notice counts as taken once the CLI echoes it.
- **A failed journal write keeps the actor's delivery ownership.** Its supervisor retains the mailbox, extracted but unrecorded inputs, the current background callback and notices whose first queue write failed. It retries those writes before taking more work; subagent handoffs remain unreceipted until the parent actually records the result or fallback notice. An unrecorded local callback cannot survive a simultaneous worker-process crash: there is no durable copy yet. Startup task loss says the worker restarted; ordinary session recovery does not invent a restart, and journal-failed child reports include the editable failure cause.
- **Recovery replaces the connection, not the journal.** Before rebuilding a
  failed actor, the worker closes its single pooled SQLite connection and
  opens a fresh one with the same WAL/FULL options. It never deletes WAL or
  shared-memory files, nor blindly repeats a write whose commit is uncertain.
  Reload checks the durable receipts before delivering the retained notices.
  See docs/restarts.md for the distinction between SQLite SHMSIZE and SHMMAP
  errors and the limits of diagnosing the November 21 incident.
- **Recovery cannot stay silently blocked.** `session_recovery_seconds` in
  Agents' limits sets the automatic recovery budget recorded when the head
  creates a session (default **180 seconds**, allowed **1–3600 seconds**).
  Local subagents inherit their parent's recorded budget, including children
  created after the setting changes; existing sessions are not updated.
  Older sessions with no recorded value use the default. Disk exhaustion is
  exempt from this bound: `SQLITE_FULL`, `ENOSPC`, and write I/O failures while
  the state filesystem is full keep retrying automatically. The session shows
  **Waiting for disk space on <mount>: <free bytes> free**, as proceeding by
  itself, without Retry/Restart controls. A user notification and a subagent's
  parent notice explain that no action is needed to resume after space returns.
  The worker checks free space once per second during its capped exponential
  backoff (defaults 5 seconds to 5 minutes), waking recovery immediately on
  the next tick when at least 16 MiB becomes available. The retry delay and
  disk warning thresholds are settings. Corruption, a failed integrity check,
  and other non-resource failures still use the bounded recovery lane. If the
  actor is still unable to recover, the session shows **Session recovery is stuck**
  with the reason, **Retry**, and **Restart this session agent**. The head
  sends a user notification and, for a subagent, a failure notice to its
  parent using the editable recovery prompt. This reporting/control lane
  does not use the failing worker journal or the blocked actor mailbox.
  Live status is scoped to the owning worker and epoch. Parent warnings use
  a stable command ID; user-notification deduplication is live head state,
  so restarting the head can repeat an alert for the same incident.
  Retry attempts recovery once; Restart renews the bounded automatic
  recovery window and rechecks retirement from scratch. Neither action
  discards notices, bypasses ownership checks, or authorizes signaling an
  unidentified process group. An attempt already retiring a process or
  rebuilding state is allowed to finish safely; controls report busy until
  it reaches the manual-action boundary. Held notices are delivered after recovery.
  `task-notices.cjs --recovery` exercises the production UI's reason, both
  actions, a refused retry, disabled in-flight controls, and clearing the
  banner after recovery on a private mocked head.
- **Later (step 4):** the head treats `NoticeQueued{command_id}` as a command applied, so it doesn't resend a session message the worker has already recorded.
- **Waiting notices are shown.** The events API carries `NoticeQueued` (not drawn in the transcript), including an explicit `hold` kind. Collecting reports or waiting for the agent's group is a quiet neutral status: the agent wakes automatically, no action is needed, and **Deliver now anyway** is optional. A needs-you hold is amber, names why automatic delivery cannot proceed, and offers **Deliver now** or **Continue** (and **Raise limit** for spending). The shared classification, pending member descriptions and examples are in [Notice scheduling](notices.md). The display grace is separate from the scheduling window and only prevents promptly delivered notices from flashing. A guard pause also emits a user notification. Delivery sends `ReleaseNotices` via `POST /api/v1/sessions/{id}/notices/deliver` and starts one turn with the held notices.
- **Restart order.** Recovery first takes up held shell commands and held Claude Code processes that are still valid for the session's confirmed branch (docs/restarts.md). Tasks that cannot be taken up are recorded `lost`, and those ends go through the same path. A pending Rewind owns its old process cleanup instead of adopting it for ordinary work.
- **A task ending does not end its child's report ownership.** Later child turns, including its own task-notification turns and parent steers, still report to the recorded parent. With no waiting call, those automatic/delegated reports can wake it. Local unreceipted turn reports and the head's remote delivery records survive restart independently of the old background task; see subagents.md §6 and remote-subagents.md §12. Explicit quiet user reports remain quiet.

Local reports use the child's recorded title (seeded from the delegation
description); remote reports use its title on the head. Command metadata comes
from task description, state and captured output; a nonzero exit is displayed
as failed. Claude Code live SDK notices use structured task descriptions,
types, statuses and summaries. SDK task ids are not session ids and are never
used as links or display titles. Transcript-only notices recovered after Stop
may have no structured identity; they retain the neutral fallback rather than
parsing their XML-like text. Historical descriptions above quote the old row
wording; new rows use the descriptions in §5.

### Batching, guards, and recovery

- An idle session merges waking notices after **3 seconds of quiet**, at most **30 seconds from the first eligible arrival**. Grouped task reports can wait for a fan-in threshold; failures and lost children bypass batching, not guards. A running turn still takes notices at its next step.
- Each session has two automatic turn allowances (`subagent_limits.automatic_turns`): results and session messages start with 80 turns and earn 20/hour, other wakes start with 40 and earn 12/hour. Empty allowances queue input until refill. Direct messages always go through, even with notices attached. A mixed automatic batch costs one result turn. Worker restart reconstructs spending from the journal.
- Independently, unattended notice turns can pause after repeated failed relaunches, a lack of progress, or reaching the configured rolling-hour token guard (for example **5,000,000 tokens**; zero disables it). **Continue** acknowledges the spending so far and resets the progress chain; your next direct message also takes the held notices. See [Notice scheduling](notices.md) for eligibility and the guard rules.
- Startup restores actors for cached sessions with undelivered waking notices active within the last **24 hours**, even if they have no unfinished background tasks. The journal filters `sessions.last_activity` in SQL (`NOTICE_RECOVERY_WINDOW_MS`), so older sessions' logs aren't read and days-old notices don't cause an upgrade burst. Older notices wait for your next message or **Deliver now**; using the session again loads its actor. Recovery reconstructs the pending batch, groups and guard state from the log. Automatic delivery waits for the head connection and model credentials instead of consuming notices in a failed offline turn.
- Held without `wake` (a subagent's report on a turn you started without *Wake the parent*) still means "with your next input", as in subagents.md §6. The report is durable across restart.

## 6. Session messages

### Tools

- **`message_session`** (`MessageSession` in the Claude tool set, `mcp__carbon6__MessageSession` for Claude Code) takes `to` (a session id) and `message`. It returns at once:
  - "sent";
  - "queued: its worker is offline";
  - or why it was refused.
- **`list_sessions`** (`ListSessions`, `mcp__carbon6__ListSessions`) lists the realm's top-level sessions, so the agent can find a target, most recently active first, at most 50, each followed by its side chats ("side chat of *X*"), without the caller. It takes an optional `query` (matched against title, labels and folder) and returns each session's id, title, state (running, idle or offline), worker and labels. Archived sessions are not listed.
- Both are built-in tools in every carbon6 profile (`c6_tools::messages`), so they are valid names in routing rules' tool lists and named agents' tool lists. A Claude Code session gets them over the MCP bridge on any connection, as its tool list allows.
- `message_session` is a separate tool from `SendMessage`. `SendMessage` delegates to the caller's own subagent and returns a task ID for its report; `message_session` only delivers the message.

### Path

```
message_session ─► HeadCall session.message {session_id, to, message, hops}
                   head: checks (below) ─► an input from that session ─► commands table ─► target's worker
                                                       (durable; redelivered on reconnect)
```

- **Proto.**
  - `UserInput` gains `from_session_id` (10), `from_title` (11) and `hops` (12); `UserMessage` the same fields as 9–11. An input with `from_session_id` is a notice, not your message: no commands, mentions or prompt hooks.
  - `UserMessage` carries the same fields; `NoticeQueued` carries them and the prompt.
- **The target's worker** appends `NoticeQueued` and queues it with `wake: true`, subject to the notice scheduler (§5). The head marks the command done when it ingests that `NoticeQueued`, so a held message isn't sent again on reconnect.
- **The recipient sees** `<session-message from="<id>" title="<title>">…</session-message>`, followed by the realm's `session.message_received` prompt (Settings → Prompts). The prompt says how to reply with `message_session` and to reply only when an answer is needed.
- **The sender is the calling session itself,** a side chat included, so replies go to it. Subagents don't get the tools (`messages::is_message_tool`, as task cards): their head calls go in their top-level session's name, and what they find goes to their parent. Its realm decides what it may reach.

### Head checks

`sessions::message_from`:

- The target exists and is in the sender's realm. Other realms are refused until grants cover messaging.
- The target is not the sender, not archived, not `observed`, not a subagent and not failed. A subagent's turns report to its parent, which would be told about work it never asked for. Side chats may be messaged.
- **Hops.** A session's hop count is that of the last session message delivered to it (`SessionTools::message_hops`), even if delivered during a running turn; a message it sends carries one more. Your next direct message resets it to 0 (direct HTTP API input does too). The default `max_message_hops` is **50**, a last-resort chain ceiling. Actual repeated exchanges are warned, slowed and eventually paused by the adaptive guard (docs/runaway-guards.md).
- **Rate.** There is no hourly message cap by default (`messages_per_hour: 0`). An explicit legacy cap still applies per sending session in the last hour. The head keeps that live window in memory and rebuilds it from durable commands on startup. Queued/offline, delivered, rejected and withdrawn sends count; replaying an input after restoring a worker's session does not count again. The text is capped at 20,000 characters.

### UI

- **Recipient:** the message shows as a bubble with "✉ from *title*" above it, which opens that session. Its prompt (with the wrapper) is under the bubble, as for an expanded command.
- **Sender:** the call's card reads "→ sent to *title* ↗" (the title from its result), which opens the session; the message is in the card.
- **Attributed, never yours:** the activity preview ("✉ *title*: …"), a subagent's peek, the Markdown export ("## ✉ From *title*"), search (its own kind, "message from a session"), suggested next messages (not counted as yours) and the memex's reading of the session ("a message from session *title*").

## 7. Settings (no new strings in code)

| Where | Name | Default |
|---|---|---|
| Settings → Agents → Limits (built) | `claude_code_idle_minutes` | 15 |
| Settings → Agents → Limits | `notice_quiet_seconds` | 3 |
| Settings → Agents → Limits | `notice_max_wait_seconds` | 30 |
| Settings → Agents → Limits | `notice_no_progress_limit` (repeated evidence before warning) | 5 |
| Settings → Agents → Limits | `notice_failure_relaunch_limit` (same-failure evidence before warning) | 3 |
| Settings → Agents → Limits | `notice_loop_backoff_rounds` | 3 |
| Settings → Agents → Limits | `notice_loop_backoff_max_seconds` | 900 |
| Settings → Agents → Limits | `notice_tokens_per_hour` (optional hard cap) | 0 (off) |
| Settings → Agents → Limits (built) | `max_message_hops` | 50 |
| Legacy explicit setting | `messages_per_hour` | 0 (off) |
| Settings → Prompts (built) | `session.message_received` | that it comes from another agent, and to reply only when needed |
| Settings → Agents → Tools in Claude Code sessions (built) | `claude-code-tools.native_all` | off: Claude Code keeps only its coding tools (§4) |

## 8. Edge cases

- **Old shell callbacks after confirmation.** Every worker turn registers its cancellation token before exposing tools. Rewind cancels all prior contexts before cleanup, and actor exit cancels them even on an unrelated failure. Shell launch checks that token both before reserving ownership and after the reservation await, immediately before spawn. Thus confirming the reset does not reopen an old callback's admission; a later turn has a new token. Idle descendants cancel their old contexts as part of their quiescence acknowledgement. This is local tool-launch ordering, not a head/worker connection-generation fence.
- **Rewind and carbon6 shell writers.** Worker migration0005's `shell_writers` is independent of the asynchronous `Started`/completion notices: worker-owned shell launch awaits a durable reservation (owner, tree root, task ID, unknown identity) before creating any process, then records its local PGID. Persisting a pending Claude rewind closes admission atomically against that reservation for both the owner and its tree root, so an in-flight launch is either visible as a barrier or rejected before spawn. Reset captures these durable source IDs before fallible cleanup, checks root/descendant writers even without raw task events, and fails closed before restoring files or confirming `Rewound`. A shell's `Finished`, exited leader, or `running=false` is not group-death proof: only local `ESRCH` marks ownership absent. Source IDs survive that transition for late-notice suppression and task-ID reservation after actor reload. Neither an incomplete/aborted launch with unknown identity nor an SSH writer is cleared by local process checks; SSH proxy exit cannot prove remote writers stopped. Such unknown reservations require independently verified cleanup/reconciliation; they deliberately block retry rather than guess. These worker-local ownership rows are not task-output reattachment or a sandbox against commands that deliberately escape their process group.
- **Held shell writers use the same barrier.** A detached launch checks cancellation both before reserving and after the awaited reservation, immediately before spawn. Failed spawn or prelaunch cancellation releases the reservation; failed registration after spawn does not. Adoption after a worker restart follows the existing output files and retains the original writer ownership and task ID. Reattaching output is not proof that a writer or its descendants stopped.
- **The target is rewound past a session message.** The message stays in the log, folded with the rewound events. The sender is not told.
- **A Claude Code target before §4 ships.** A session message starts a turn between turns, as head input does today. §4 is built first.
- **The CLI exits on its own** (a crash, or a sign-in that ran out). Unconfirmed inputs go back to the inbox, any open turn ends Error, and the next input starts a new process.
- **A handoff while background tasks run.** A switch away from Claude Code waits while Claude Code's own tasks run (`Actor::handoff_waits`), since they would stop with its process; the log says so once, and messages after the switch wait with it. Claude Code may still wake for its tasks meanwhile. When they end, or you stop them in the Tasks list, the switch goes ahead. carbon6 background tasks continue in either runtime.
- **Two sessions message each other at once.** Each gets the other's message as a notice. The hop count stops a loop of replies.

## 9. Steps

1. **Long-lived Claude Code process (§4 lifecycle, inputs, turns, stopping).** Built 2026-10-30: `claude_code::Process`, `session::claude_turn` and the actor's idle branches. The fake `claude` in the tests reads stream-json from stdin. Tests: one process serves every turn; a message sent mid-turn joins the turn; Esc leaves a background task running and the turn Claude Code starts when it ends is logged as woken. Cleanup after a worker crash, and notices for lost Claude Code tasks, followed on 2026-10-31. (The idle time became a setting in step 3.)
2. **carbon6's notices and background tools under Claude Code (§4).** Built 2026-10-31: bridge registration per process (in step 1); background `Task` and `SendMessage`, plus `TaskOutput` and `TaskStop`. Test: a background subagent's call returns at once, its report reaches the same process as a message, and that message's turn is logged as a `task-notification`.
3. **Notices that are never lost (§5).** `NoticeQueued`, re-delivery on load, and the waiting-notices pill with Deliver now were built on 2026-10-31. The head treating `NoticeQueued` as applied came with step 4. For the batching and guard rules that replaced the old turn-count limit, see [Notice scheduling](notices.md).
4. **Session messages (§6).** Built 2026-10-31: the proto fields, `session.message` and `session.sessions` in `fabric.rs`, the tools (also over the MCP bridge), the head's checks, the prompt and the recipient's bubble. Test (`it/messages.rs`): a session lists the realm's sessions and messages one on another worker, which wakes with it as a message from that session; its reply, beyond a chain limit of 1, is refused. The sender's card and attribution followed on 2026-10-31. Left for later: grants for other realms.

## 10. Decisions (settled 2026-10-30)

1. Claude Code sessions come first; they are what the main agent mostly runs on.
2. Session messages are fire and forget, within a realm. Grants for other realms are deferred.
3. An idle Claude Code process closes after 15 minutes, never while a background task runs.
4. Esc interrupts only the turn. Background work is stopped task by task (Claude Code's tasks too, with `stop_task`), rather than by the planned Stop all. Exception, found 2026-11-01: the CLI's interrupt also stops its own background agents (§1). Follow-ups: ask before an interrupt while background agents run, which needs the native `task_type` recorded (built 2026-11-02, with Send now as the CLI's `send_now` interrupt, which spares them: §4); and steer long background work to carbon6's subagents.
5. Session messages get their own tool, `message_session`, rather than a wider `SendMessage`.
6. The CLI's self-started turns are not carbon6-scheduled wakes; carbon6 only shows them.

## 11. Open

Settled 2026-10-31: side chats are listed under their sessions; subagents don't get the messaging tools.
