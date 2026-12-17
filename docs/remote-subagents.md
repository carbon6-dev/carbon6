# Remote subagents — Design

A session on one worker can start a session somewhere else and treat it as its subagent. "Somewhere else" can be another worker, or another folder, repo or connection on the same worker. The config comes from a template you made beforehand: worker, folder, worktree, connection, model, effort and labels, the same choices as the new-session dialog. The parent waits for the child's report, or lets it run in the background. It can continue the child with `SendMessage`, and you can watch the child as a thread in the parent's transcript. This is the subagent model of docs/subagents.md, stretched across workers, with the head connecting the two ends.

## 1. Where things stand

Two existing pieces each cover half of this:

- **Subagents** (docs/subagents.md) have the relationship: `SubagentSpawned`, waiting calls, reports, partial digests, `SendMessage`, interrupts that cascade, threads, tree-wide cost. But a subagent is an actor on its **parent's worker**, in the parent's work tree, with the parent's tools and hooks. §14 lets it use another connection and model, never another machine or folder.
- **`template_start`** (docs/packages.md §6, `c6-tools/src/templates.rs` → `fabric::handle` `session.template_start` → `templates::start`) has the placement. A session can start a template, and with a `workers`/`start` grant (`grants::may_reach`) that template can run on other workers, hosts or SSH targets. But it is fire-and-forget. The tool returns session ids. The new session gets only a `started-by:<id>` label, with no parent link, no report back, no `SendMessage`, no thread and no shared stop. Claude Code sessions don't get it at all: the MCP bridge serves only `Task`, `SendMessage` and `doc`.

Templates (`c6_api::Template`) already hold most of the dialog's choices: `workers`, `ssh`, `hosts`, `cwd`, `connection`, `model`, `effort`, `labels`, `prompt`. They're missing `worktree`, a title and a way to mark a template for use by agents.

## 2. Goals

1. An agent starts a pre-made template as a subagent on whatever worker the template names, and gets its report back as if it were a local `Task`.
2. It works from any session on any worker, Claude Code sessions included (through `mcp__carbon6__Task`).
3. Everything a subagent has keeps working across workers: foreground and background runs, reports, partial digests on interrupt/failure/loss, `SendMessage` to continue or steer, your reply box and Resume, Stop cascading down, the violet thread and ◆ strip, tree-wide cost.
4. Either worker can restart or go offline without losing the link. A report that can't be delivered waits on the head.
5. You decide ahead of time what agents may reach: which templates, and so which workers and folders. An agent can't make up a worker and folder.

Not goals (v1): an agent choosing a worker or folder freely (no template), moving files between the two machines, fleet fan-out as one subagent call (`template_start` still does fleets).

### Stopping and moving a parent

`kill_shell` and `TaskStop` can stop a remote child by session id or by any of its background task ids, including one from an earlier turn. The head checks the parent link before forwarding the interrupt. A successful send is not proof of a stop.

Changing place (including moving workers) checks every child in the history. File-restoring rewind does too; conversation-only rewind checks the withdrawn children. For a remote child the head requires an idle session with an ended turn, no running tasks, pending or held commands, or open delegation waits. Its current worker must independently confirm the actor, journal, shell writers and Claude Code runtimes are quiet, following local and remote descendants in turn. An offline worker, missing evidence or timeout blocks the operation. The realm's subagent setting `remote_quiescence_timeout_seconds` defaults to 10 (1–55 seconds, below the head-link deadline).

Pass `stop_children: true` on a place change or rewind to interrupt affected direct remote children first. The head listens for a running turn to end; the same confirmation is still required. If work or reports are still draining, retry once they settle. Stops are not undone if the requested operation fails.

## 3. Words

- **Remote subagent:** a subagent whose session the head created from a template, rather than one the parent's worker created as an actor. It's "remote" even when the template puts it on the same worker. What matters is that it's a full session of its own, with its own folder, config and tools.
- **Subagent template:** a template with **Agents may start it** ticked (§4).
- **Link:** the head's record that a parent call is waiting on, or owns, a remote child (§5).

## 4. Templates

New `Template` fields, editable in **Settings → Templates** and through `settings.templates.put`:

| Field | Meaning |
|---|---|
| `worktree: bool` | Run in a new git worktree of `cwd` on a new `c6/…` branch, as the dialog's checkbox does. Its branch, base, fetching, tracking, setup commands and what happens when the work ends are `worktree_options`, and a template may pick one worker from a labelled pool (`pick`, `worker_labels`): docs/dev-starts.md. |
| `agents: bool` | **Agents may start it.** The template shows up in `Task`'s list for sessions in its realm (§6). Off: only `template_start`, runs, triggers and automations can use it. |
| `title: String` | Optional title for its sessions; `{{input}}`-style fields allowed. Empty: the template's name, as today. |

**Prompt.** The `Task` call's `prompt` fills `{{input}}`. If the template's prompt is empty, the call's prompt is the first message. A template prompt with no `{{input}}` gets the call's prompt after it, separated by a blank line. That way the template can carry standing instructions ("You work in the infra repo on worker-b; run `make plan`, never `apply`") and each call adds the task.

**Targets.** A subagent template must resolve to **one** session. One worker, one SSH target or one host works as is. A template with several targets (`*`, a list, host labels) is allowed only if the call picks one with `on` (§6). Otherwise the call is refused with the list of choices.

**"New template from this session".** The session details page already has "New session like this one". Next to it goes **Save as template**, which opens the template editor filled from the session: worker, folder, worktree, connection, model, effort, labels. This makes "pre-create a template" a one-click step from a session that's already set up the way you want.

### Permission

Ticking **Agents may start it** is your decision, made in Settings, so it acts as the grant. Saving a template with `agents: true` that names workers, hosts or SSH targets also writes the `workers`/`start` grant for that template in its realm, and unticking it revokes that grant. `templates::start`'s own-worker rule stays as it is for everything else. An agent can still ask for a grant with `grant_request` for a template you didn't tick, and the template only appears in its list once you allow it.

Cross-realm templates follow `template_start`'s rules (exported by the realm's app, plus a grant). The report goes back to the caller, as a template operation's result already does (docs/apps.md §7).

## 5. Data model

### The parent's worker

`Task` takes a new `template` argument (§6). When it's set, the subagent runner doesn't create a local actor. Instead it:

1. writes `SubagentSpawned` with a new `remote` field (`worker`, `template`, `target`) before anything starts, like a local spawn;
2. calls the head with `session.subagent_start` (`session_id`, `call_id`, `template`, `on`, `prompt`, `description`, `background`, the parent's `depth` and root);
3. foreground: waits on a oneshot keyed by `call_id`. Background: registers a background task as today, and the same oneshot finishes it;
4. on its cancel token firing, calls `session.subagent_interrupt` (`call_id`) instead of interrupting a local actor.

The oneshot is fulfilled by a new head→worker `SessionCommand`, **`DelegationEnded`** (`call_id`, `child_session_id`, outcome, report, digest). The runner turns it into the same tool result or `task-notification` a local subagent produces. The text is identical, so models and prompts need no changes.

`SendMessage` and `bash_output` look up the target's `SubagentSpawned`. If it's `remote`, they call `session.subagent_message` / `session.subagent_peek` on the head instead of a local actor. `SendMessage` does the lookup and delivery in the background, returns a task ID immediately, and reports by notice. Use `wait_for` with that ID to wait for the report.

### The head

- **`session.subagent_start`** (in `fabric::handle`, next to `template_start`): resolves the template as `templates::start` does (one target), checks `agents` or a grant, then checks the depth and running limits for the tree (§7). It creates the session through `sessions::create_as` with three new `CreateSession` fields: `parent` (`session_id`, `call_id`), `root` and `depth`. The child row gets `parent_id`, `parent_call_id`, `root_id` and `agent = "template:<name>"`, so everything that already follows trees (cost, archiving, `children?tree=1`, find in session, search links) treats it as a subagent. The new worker gets a `Delegation` with `remote: true`. It runs as a normal session with **its own** tools, hooks, skills and MCP servers from its realm and labels, not its parent's. It replies at once with the child's id. Waiting happens through the link, not by holding the head call open for hours.
- **`delegations` table** (migration): `child_id`, `parent_id`, `call_id`, `background`, `state` (`waiting` | `owned` | `ended`), `pending_report` (JSON or null), `delivered_at`. This is the link.
- **At ingest**, a `TurnEnded` in a child with a link builds the outcome. For `completed` that's the report; otherwise it's the digest of docs/subagents.md §5. The head builds the digest from the child's events, which it already has, so the digest code moves from `c6-worker` into a shared crate. The head then sends `DelegationEnded` to the parent's worker. If that worker is offline, or the command is rejected, it stays `pending_report` and is sent again when the worker says `Hello`. Delivery is acked, so it's at-least-once, and the runner ignores a `call_id` it has already resolved.
- **Turns you start** in the child (reply box, Resume) mark the link `owned` by you, following docs/subagents.md §6. When such a turn ends, the head sends the report as a `task-notification` notice to the parent, with `wake` as you ticked it. It's the same rule, carried by the head instead of the worker.
- **Report attribution** follows the recorded input: a direct user message, a resume request, or a named sending session (including the child messaging itself). The head preserves that attribution in `DelegationEnded.said`; the parent's worker no longer calls every unasked input a user message.
- **`session.subagent_interrupt`** sends `Interrupt` to the child's worker. **`session.subagent_message`** is the existing message path with `delegated_by` set, which steers the child if it's running or starts a delegation if it's idle. Only the child's parent may call these, the same rule as `SendMessage` today.

### Events

| Event | Log | New fields |
|---|---|---|
| `SubagentSpawned` | parent | `remote { worker_id, worker_name, template, target, cwd }` |
| `SessionStarted` | child | `Delegation.remote = true` (it's a full session; reload doesn't rebuild the parent's tools) |
| `UserMessage` | child | `delegated_by` as today; for remote turns it's set by the head |

## 6. The tool

`Task` gets two arguments:

- `template`: the name of a subagent template from the list in the tool's description;
- `on`: which of the template's workers, hosts or SSH targets, when it names several.

With `template` set, omit `role`, `subagent_type`, `connection`, `model` and `effort`. A topology lead or role can call an authorized template. The child is external to the topology: it uses its own session permissions, not the caller's role capabilities, and does not count as a role or join the caller's batch board. The existing `remote` spawn metadata identifies the template and its target. This does not bypass template authorization or ordinary tree limits.

Why extend `Task` rather than add a tool? Starting a subagent is what `Task` means, `SendMessage` already continues it, and this way Claude Code sessions get it for free through `mcp__carbon6__Task`. The weaker-model argument from docs/subagents.md §6 is about a tool that can both start and resume. Adding a placement choice to "start" is a different case.

**The list.** The head sends the realm's subagent templates in the spec (`CreateSession.subagent_templates_json`, like `subagent_connections_json`): name, description, where it runs (`worker-b:~/src/infra`, worktree or not), connection·model, and the choices for `on`. The tool's description lists them. A session keeps its list, like its connections. A template that was edited or deleted since then is resolved fresh at call time, and the error lists the current ones.

`template_start` stays as it is, for fire-and-forget and fleets. It remains unavailable to topology sessions.

**Claude Code parents** stay foreground only (docs/subagents.md §14), so a Claude Code session waits for its remote child within its turn. Native parents may use `run_in_background`.

**Claude Code children** are allowed. Unlike local subagents, a remote child is a real session, so a template may name a Claude Code connection: "run Claude Code in the repo on the build box". Its report is the final assistant text of its turn.

## 7. Limits and inheritance

- **Depth** carries over: the child's `depth` is the parent's plus one, and at `max_subagent_depth` the child gets no `Task`/`SendMessage`, local or remote.
- **Running limit** per tree: the default is 0 (no count cap). If configured, the head checks its running count before creating a template child, while local spawns use their worker's own count. Worker pressure is advisory only: template children, local children and their continuations never wait for load, memory or a disk-percentage threshold. A quiet per-session notice records a pressure episode, and Machines shows resource warnings. The advisory does not cover resources on an SSH host.
- **Realm and labels:** the child runs in the template's realm (normally the parent's). Its labels are the template's, plus `template:<name>`, `run:<id>` and `started-by:<parent>`. Routing rules and label policies apply to it as to any session. It does **not** get the parent's labels, because its labels describe its own place (repo, worker).
- **Approvals** are the child's own. A call held for approval shows as needs-you on the child, and the parent's thread header shows "waiting on you". This differs from local subagents, whose approvals wait in the parent, because the child has its own policies.
- **Budgets and cost:** the child's cost is priced on its own connection and rolls up through `root_id` as today.

## 8. Lifecycle across machines

| What happens | Result |
|---|---|
| Child completes | The head sends `DelegationEnded` with the report, and the waiting call returns it with `[subagent <id>]`. |
| You or the parent stop the parent's turn | The runner calls `subagent_interrupt` for each foreground remote child, and the head interrupts it. The child's digest comes back as the call's result, as with a local child. Background children keep running. |
| You stop the child (its thread's Stop) | Its turn ends `interrupted`, and the parent's call returns the digest. |
| **The child's worker** restarts | The child's open turn closes `lost` (`recover()`), and the head relays the `lost` digest. Its log is kept, so Resume or `SendMessage` continues it once the worker is back. |
| The child's worker is offline at start | `subagent_start` fails at once ("worker worker-b is offline"), with any other targets the template has. No queueing in v1. |
| **The parent's worker** restarts | On reload, a `SubagentSpawned { remote }` with no `ToolResult` gets one: "still running on worker-b; its report will arrive as a notice", with the id. The link becomes `background`, and the report arrives later as a `task-notification` notice. The child keeps working, unlike a local child, which a restart kills. |
| The parent's worker is offline when the child ends | The report waits in `pending_report` and is delivered at `Hello`. |
| The parent rewinds past the call | As in docs/subagents.md §11: the child stays and only you can continue it. Its link is marked `owned`. |
| The parent is archived | Archiving the tree archives the child, as `root_id` already does. A running child is interrupted first. |

## 9. UI

Mostly unchanged, because the thread is driven by `SubagentSpawned` and child rows, and the head streams any session to the browser whatever worker it's on.

- **Thread header:** a remote child shows its place in place of the agent name: `▣ template · worker-b:~/src/infra (worktree c6/1a2b…) · sonnet-5.5`. ↗ opens it in its own tile.
- **States:** besides the usual pills, "waiting on you" (a held approval in the child) and "report pending" (the child ended while the parent's worker was offline).
- **◆ strip and breadcrumb:** remote children are listed with their worker.
- **Templates page:** the **Agents may start it** checkbox, the `worktree` checkbox, and the template's subagent runs listed under its run history.
- **Session details:** **Save as template** (§4).

## 10. Settings (no new strings in code)

- `session.subagent_partial` and `session.subagent_resume` are reused unchanged.
- **New prompt** `session.subagent_remote_reattach`: the tool result written after the parent's worker restarts (§8).
- The "Agents may start it" templates list is shown in Task's description through a template in **Settings → Prompts** (`session.subagent_templates`), so its wording can be edited too.

## 11. Steps

1. **Templates:** `worktree`, `agents`, `title`; the editor; the grant written by `agents`; **Save as template** on session details.
2. **Head link:** `CreateSession.parent/root/depth`, the `delegations` table, `session.subagent_start`/`interrupt`/`message`/`peek`, the digest moved to a shared crate and built at ingest, `DelegationEnded` with delivery on `Hello`.
3. **Worker runner:** `Task.template`/`on`, `SubagentSpawned.remote`, the oneshot fulfilled by `DelegationEnded`, cancel → `subagent_interrupt`, `SendMessage`/`bash_output` routed through the head, reattach on reload, `subagent_templates_json` in the description. Claude Code parents get this through the existing bridge.
4. **Limits:** depth across workers, tree running count on the head.
5. **UI:** the thread header place, the new states, the Templates page fields.
6. **Verify** with two scratch workers on one scratch head (ports 7790/7791/7792), never the dev state. Test foreground and background runs, Stop from either side, killing each worker mid-run, a parent offline when the report lands, and a Claude Code parent on the local Ollama connection.

## 12. As built (2026-10-31)

All six steps are built. Where the build differs from the plan above:

- **Permission (§4).** *Agents may start it* counts as the grant directly: `templates::targets` lets a session reach the template's workers, hosts and SSH targets when the template has `agents` and is in the session's realm. No grant row is written or revoked. Templates without it still need a `workers`/`start` grant, both for `Task` and `template_start`. Templates are taken from the parent's realm only (and its apps' layers); cross-realm subagent templates are not offered.
- **Prompt.** `Template.prompt` is optional in JSON. Saving a template without one is refused unless `agents` is set. `templates::subagent_prompt` fills `{{input}}` with the task, appends the task when there is no `{{input}}`, and uses the task alone when the prompt is empty. A template with `worktree` needs a folder.
- **Head.** The link is `sessions.remote_template` plus the `remote_delegations` table (migration 0056). `sessions::create_linked` creates the child with `parent_id`, `parent_call_id`, `root_id`, the parent's colour, `remote_template` and `CreateSession.depth`, and records the delegation for the first input before the commands are queued, so a fast turn cannot finish first. The worker calls `session.subagent_start`, `_message`, `_interrupt`, `_state` and `_peek` (`remote.rs`). An agent may reach only its own remote children. `remote::turn_ended` runs at ingest for every `TurnEnded`. It reads the events since the previous turn (the inputs a turn takes are logged before its `TurnStarted`), settles the waiting delegations whose inputs that turn took, or, for a turn of yours, sends `DelegationEnded` with no call. A rejected input, or a child that failed to start, reports `failed`. Restoring a child keeps its depth and renames its delegation to the new input id.
- **Delivery (hardened 2026-11-07).** Every parent input records a `remote_delegations` obligation, including a steer of a running child (empty `call_id`: no waiting tool). Ingest also records a per-turn obligation atomically with each remote `TurnEnded`, so a child resumed by its own notices cannot fall through a no-waiter shortcut. Only inputs consumed by that turn are settled; a queued steer for the next turn remains waiting. Report commands have stable child/end-sequence/call IDs. Queuing `DelegationEnded` and retiring its obligations are one transaction. Startup replays outstanding obligations from committed child events, including the crash gap between ingest and its relay hook, and committed input rejections. No migration is needed; this uses the existing delegation and command tables.
- **Receipts and waking.** `DelegationEnded` is an ordinary durable command for the recorded parent's session, retained while its worker is offline. The parent writes `SubagentReported` (hidden from the transcript), which marks the command done. A waking fallback notice is recorded before its receipt; a waiting call's receipt waits for its durable tool result/background notice, not merely a successful oneshot send. Replayed commands deduplicate by their stable notice IDs. Without a waiter, parent steers and child task-notification turns wake the parent, even after the original background task failed/stopped or either worker restarted. Direct user messages still honor `wake`; held-notice limits are unchanged. Delivery remains at-least-once across crashes.
- **Visible failures.** If the parent is missing or report queuing fails, the child's queue shows **Subagent report delivery failed**, the obligation stays pending, and configured failure channels are notified. Successful retry clears that queue failure. If a worker cannot record a report, it returns a command rejection instead of merely logging the actor failure. The parent's queue shows that delivery error; rejection does not incorrectly mark the parent failed as though its Create was rejected.
- **Digest.** It is built from `c6_worker::digest_text`, which the head already links, instead of a new shared crate. The head leaves out `by`; the parent adds `by="user"` when the stop did not come from its own call.
- **Worker.** `Subagents::run_template` is a new runner method; `SendMessage` and `bash_output` look at `SubagentSpawned.remote`. Waits are registered by `<session>/<call>` in the session manager before the head is asked. A stopped call whose subagent's worker is not connected returns at once ("could not be stopped"), and its report comes later as a notice. A remote child gets no `Delegation`: it is a session of its own, with `CreateSession.depth` (and `SessionStarted.depth`) for the limit, and loses `Task`/`SendMessage` at the depth limit. The running limit is checked on the head when a remote subagent starts, counting every running subagent in the tree; local starts still count only their own worker's.
- **Prompts.** `session.subagent_templates` introduces the list in `Task`'s description; `session.subagent_remote_reattach` is the result written after a restart (and the notice for a background one).
- **UI.** Settings → Templates has **Title**, **Effort**, **New git worktree** and **Agents may start it**. **Save as template** is in the session header, next to *New like this*. A remote thread's header shows `▣ template` and `worker:folder · connection · model` (`Session.remote_template`).
- **Tests.** `crates/c6-worker/tests/it/remote_subagents.rs`, with two real workers: a template's subagent on the other worker with its folder, prompt, report and `SendMessage`, and a refused template; stopping the parent, then your message waking it; the parent's worker restarting while the report arrives.

### Lost-report regression evidence (2026-11-07)

Child `01a1b3d2-ae73-760e-abcb-6715a83673a8` belonged to Coordinator
`01a18fb7-0306-73ca-8b1c-46a8b5f2116b`. Its compaction error/turn end were
events 638–639. Queued shell completions (641–642) immediately started turn 2
(643). Parent background task `bg181` had already finished with exit code 1
(18818); its later `SendMessage` returned “Sent … is running” (18823–18825).
That running classification was accurate, not proof of a stale running flag.
The old message path registered no delegation for a steer, while relay skipped
turns with neither a waiting delegation nor an undelegated user input. Thus the
child's completed final report (875, turn end 877) had no report owner after
the original task ended. A later status reply (881) assumed that earlier report
had reached the parent. The fix makes ownership durable and turn-based rather
than dependent on the lifetime of that first background wait.

A second live case confirmed the same distinction on November 7, 2026:
`01a1b4bb-38b4-77e9-95d8-db76903d7a09` failed at event 280
(07:08:16.776 UTC), consumed its queued `bg2` completion at 282 and started
turn 2 at 283 (07:08:17.755 UTC). The parent's continuation was consumed at
289 (07:08:25.667 UTC), while that new turn really was running. This observation
establishes the resumption route, not yet the outcome of that live final report.

The regression covers a failed background child, an independently resumed
running turn, a parent steer consumed by the following turn, and a final report
that wakes the actual parent, for both local and template children. Head store
tests restart after event ingest but before the relay hook, including a child's
own task-notification turn, and check idempotent delivery and visible failures.

## 13. Open questions (recommendations in bold)

1. **Ad-hoc placement without a template** (the agent names a worker and folder itself)? **No for v1.** The template is where you decide what's reachable. Later this could be a grant scoped to `{worker, cwd prefix}`.
2. **Does "Agents may start it" stand in for the grant,** or does the grant stay a separate step? **It stands in.** Ticking it in Settings is already your decision, and two steps for one choice is friction.
3. **Should the child inherit the parent's labels?** **No:** template labels plus `started-by`. Inheriting would bring the parent's repo labels to another machine and set off the wrong routing rules and policies.
4. **Queue a start when the target worker is offline?** **No:** fail fast with the alternatives. Queueing raises timeout and "which report is stale" questions that can wait until someone needs it.
5. **File handoff between the two machines** (artifacts, patches)? **Not in v1.** The report carries text, and the digest lists changed paths and, for worktree templates, the branch. Moving code goes through git, which the two agents can already do.
