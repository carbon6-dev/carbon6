# Prompt-first topologies

A topology is a reusable playbook and a few named roles, not a workflow
engine. The lead decides how to divide work, review it, pipeline batches and
return findings. carbon6 remembers the arrangement, supplies the instructions
and enforces role permissions on classified builds. It does not start roles
or advance batches automatically.

## Data and editing

`c6-api::topology::Topology` has an id, name, free-text kind, playbook text and
roles. A `Role` has a unique name, nonnegative default count, prompt text and
`RoleCapabilities`: `may_build`, `may_push`, `read_only`, `own_worktree`.
The role named `lead`, when present, is the session itself and has count one.
Count zero means an optional, on-demand assignment, not a standing instance.
Unknown fields and duplicate role names are rejected. Older topologies with
positive counts still parse unchanged. No count starts agents automatically;
the lead explicitly appoints each child with Task, including optional roles.

### Models for a session's roles

The new-session form's **Subagents** row chooses a connection, model and
reasoning effort for future subagents. Empty fields use the default. Selecting
a topology adds the same choices for each subagent role; **Same as Subagents**
inherits the session-wide choice. The lead uses the main session connection
and model. These are session choices, not edits to the reusable playbook.

An explicit Task connection or model wins over the role choice, which wins
over the session's Subagents choice, which wins over routing rules. Named
agents keep their existing model precedence. The model menu in a running
session also edits these choices, including individual roles. Changes affect
subagents started afterwards, never ones already running. Connection choices
use the head's realm, SSH and worker-capability-filtered Task catalog and keep
the connections' display names.

Topologies are realm data in the existing `topologies` system collection.
There is no separate topology version store: the existing generic record
version is the topology's `revision`, and generic record history retains edits.
An edit must include the revision the editor loaded; stale edits are rejected
instead of overwriting a newer playbook or role policy. Topology writes require
human-origin requests; the generic records API cannot bypass this through a
system collection.
The list/editor follows the existing Settings patterns: edit the playbook and
role data, rather than configure a routing language or generated settings form.

API and catalog operations:

- `GET /api/v1/topologies` (`topologies.list`), optional `realm` query;
- `GET /api/v1/topologies/{id}` (`topologies.get`);
- `POST /api/v1/topologies` (`topologies.create`) with a complete topology;
- `PUT /api/v1/topologies/{id}` (`topologies.edit`) with edited data.

## Throughput proposals

The **Topology throughput** watcher checks topologies in use after a lead
completes five new batches, or daily on a quiet board. Its watcher threshold
setting changes that batch count. Checks for accepted work without active
integration, a submitted review queue, low first-pass green, repeated review
rounds, and implementers waiting on findings are deterministic: healthy boards
make no model call. Queue waits must reach ten minutes; quality checks need at
least three samples. Only a triggered check makes one wording call, using the
editable `topology.throughput` prompt.

Cycle-aware checks also report more than two started builds in a cycle
(excluding recorded drop rebuilds), ready/submitted or accepted batches waiting
while integration is idle, and finished/submitted or accepted fixes outside
any cycle while implementer capacity is idle or below its default count.
Waiting checks keep the ten-minute threshold and consider active integration
on older revisions of the same board, not unrelated leads.

The watcher does not infer build utilization from machine-wide CPU. Its
checks feed the evidence-and-human-proposal path; none edits prompts or
schedules work automatically.

The resulting ordinary decision card includes evidence, an exact playbook/role
diff and the expected effect. Use Discuss to question its reasoning. Only a
human browser acceptance applies the edit through the normal topology history
and stale-revision checks. Running sessions receive the saved revision
automatically through spec refresh, subject to their pins; there is no separate
acceptance for propagation.
Agents and notification action links cannot accept topology edits.

After the accepted revision completes the configured number of batches, a
model-free comparison posts **improved**, **no change**, or **worse**, with
before/after numbers on the original card's discussion and document. The same
metrics are compared with a 10% noise band; any material regression wins over
an improvement elsewhere. Missing samples are neutral, not evidence of a gain.
A worse outcome offers a separate revert card, never an automatic revert; a
later human edit prevents proposing a stale revert. Settings → Topologies shows
open and past cards with their measured outcomes. Proposals and measurements
live on existing decisions, not in a trial store. No spending evaluation runs.

### Contrast pairs and lessons

On a due board look, the watcher selects at most two contrast pairs by default.
Adjust the throughput watcher's `contrast_pairs` in Settings → Watchers
(0 disables contrast; maximum 8). Selection is deterministic: completed,
first-pass-green cycles with short waits and few builds contrast with red,
repeated-review, long-wait or excessive-build cycles of the same topology and
at most twice the batch count. The current board keeps project ownership
comparable; topology revisions and models may differ. Each pair gets one
wording call, routed through `task:throughput` (otherwise the watcher route),
recorded in Usage and Activity and charged to the watcher's budget. Without a
pair, only the existing deterministic bottleneck checks can request wording.

Packs retain revision IDs, board history/timings, cycle plans/results and
trimmed role events, commands, handoffs and existing summaries, not whole
transcripts. The ledger excerpt is capped at 16,000 serialized bytes, and the
complete wording input at 64 KiB, a conservative token bound. Offered settings
context has its own bound; oversized scoped slices are not offered. An oversized
complete wording input is rejected, not truncated. Tasks are never rerun and no
provider evaluation runs.

Every proposal has **topology** or **project** scope. Topology edits are generic
across projects. Deterministic checks reclassify edits mentioning known project
commands, paths, branches or repository identifiers into project-contract
proposals (or reject them when no project contract is available). Project cards
show a contract diff and use the existing contract-propose and human-acceptance
path; they never change the shared topology. Project-contract outcome samples
start at acceptance and are restricted to executions whose worker journal confirms the accepted
contract's version and unique proposal provenance. Unknown or stale worker specs
do not count. Cycle metrics require the selected batch cohort and the same
observed contract on the integrator. A later contract edit ends the sample window;
too few completed samples are recorded as superseded rather than a gain or loss.

### Settings proposals

Besides topology definitions and project contracts, the watcher can propose a
**memory note**, **policy**, **hook**, **skill**, or an existing **tool-guidance
prompt key**. A reusable settings decision carries the exact target and
before/after diff, expected version, expected effect, evidence and trial metadata.
Rejecting it changes nothing. Acceptance requires a human-origin request and
calls the same validated write function as the setting's own editor. A stale
proposal is refused inside that writer's transaction, not just checked before
the write. The offered settings snapshot is also versioned: if it changes while
wording is in flight, no card is drafted from the old scoped slice. The accepted
setting version, proposal ID and trial timestamp commit with the setting change.
Existing record versions/history are retained; a small
per-collection generation in the existing settings store detects deletion and
recreation without adding a second settings store or a table.

Memory notes and changed policy/hook/skill entries must carry an exact
`project:<id>` or `topology:<id>` selector. The head materializes those selectors
into start and refresh specs, removing nonmatching entries and leaving ordinary
label selectors intact. Project membership changes invalidate cached specs for
lazy workers, including descendants; older workers refresh on attach or durable
input. Models receive only the editable scoped slices of lists;
the server preserves unrelated entries and retains full snapshots for exact
restoration. Cards and their model discussions expose the scoped diff, not those
unrelated snapshots. `WorkEnded` hook trials are refused because that dispatch
path does not consume the materialized session spec.

Tool-guidance prompts keep their existing realm-wide semantics: their cards
explicitly disclose that blast radius and accept only generic topology scope,
never project-specific instructions. Use a scoped skill or memory note for
project-specific tool guidance. Accepting a hook changes its configuration; the
proposal path itself never executes its command.

Settings trials use batches started after acceptance on the recorded topology
revision; project trials are restricted to their originating project board.
These are observational samples, not proof that every worker had refreshed its
spec before every command. A subsequent topology revision, project-membership
change, or edit to the target collection supersedes the trial instead of
attributing mixed results to it. A regression opens another
settings proposal reversing the stored before/after values. That revert has its
own expected version and needs human approval; it cannot overwrite intervening
edits. Missing local prompt overrides are restored as inheritance, not copied
into a new override.

The original decision records the scope, checks, and measured outcome; Settings
→ Topologies lists those lessons newest first, including improvements,
regressions, and no-change outcomes. Before wording a proposal, it receives the
most recent relevant adopted lessons (at most 12), preserving both successful
and failed examples. An identical measured-worse diff with unchanged ledger
evidence is suppressed for 30 days; new board/cycle evidence can reopen it.

## Starter playbook

**Supervised batch development** (kind `development`) is seeded as JSON data
on first use. Seeding is idempotent and never replaces an edited record.
An original, unedited revision-1 system seed first receives the revision-2
lead-push permission update. An exact, unedited revision-2 system seed then
receives the revision-3 parallelism playbook. The exact, unedited third starter
then receives the revision-4 guidance on continuing independent work and
running independent validation concurrently. An exact, unedited revision-4
system seed receives the revision-5 optional Evidence Reviewer assignment.
Edited copies are left untouched,
including copies whose text was later restored. Starter playbook versions and
record revisions are distinct: a fresh record starts at revision 1 with the
current playbook, and each upgrade adds the next revision to the existing history.

- **lead** is this session: start or assign all independent work and fixes
  simultaneously within the subagent limits. Review every implementer diff for
  architecture and duplication, request changes from the producer, and keep
  the integrator supplied with accepted work for fewer, fuller cycles.
  While background work runs, plan and start the next batches, review submitted
  work and prepare for likely outcomes. End the turn only when no independent
  work is left, and say exactly what you are waiting for.
  With explicit user approval, the lead may push the integrated branch itself
  (for example, to start CI early), rather than asking a busy integrator to do it;
- **implementer (default: 3)**: own worktree, never build, submit complete
  batches, and take the next independent item without waiting for integration.
  When red/green verification applies, identify the test-only commit, fix
  commit and named regressions in the hand-off;
- **integrator (default: 1)**: combine all ready accepted batches in a cycle
  and record the build plan on the batches board before building. For red,
  apply all test-only commits to the common base and run every named test in
  one invocation; attribute assertion failures by test name. If compilation
  fails, mechanically repair the combination or drop the blocking batch and
  rebuild the remaining combination, never one batch at a time. For green,
  apply the production commits, rerun the same tests together and run all
  contract gates. When the contract permits and the machine has spare cores,
  run independent validation or measurement concurrently. Report builds per
  cycle. Fix integration-only problems by root cause and push only as the
  contract's approvals allow.

The playbook describes batching, pipelining and routing failures back to the
producer. Every word is editable data. Project validation commands and approval
rules remain in the project contract, not duplicated as topology settings.
Pending subscriptions wake early when messages or user decision answers arrive,
without stopping the observed task. Read the message and decide whether to act
or subscribe again; do not poll a busy integrator for a push.

### Optional Evidence Reviewer

The starter includes **evidence_reviewer (count: 0)**, a reusable, on-demand,
read-only assignment the lead may appoint with Task's
`role: "evidence_reviewer"`. It is not a required stage, standing agent or
approval gate. Existing sessions receive it through the usual live topology
updates, subject to pins, but nothing changes until the lead appoints it.
Its generic prompt is editable like every other role prompt.

Invoke it when a consequential decision could rest on misleading evidence:
a disputed causal diagnosis, a performance or scale claim, a concurrency or
resource-progress guarantee, a simulator-based conclusion, or a test migration
that may lose coverage. Skip routine fixes with a direct reproduction and a
clear assertion.

**Before execution**, the reviewer states:

- the exact claim;
- the smallest comparison that can distinguish the explanations;
- the witness proving the intended condition actually occurred;
- a falsifier or negative control.

**After execution**, it returns one brief verdict per claim:
**supported in scope**, **contradicted**, **invalid setup** or **unscored**.
Use the format `Claim — verdict; tested revision; guard or case id (where
applicable); decisive observation`. Missing evidence is unscored, not support.

The integrator owns builds and execution; the lead owns release decisions.
The reviewer has `read_only: true`, `may_build: false`, `may_push: false`.
It reviews in parallel, never holds or reorders runs, never requires a separate
build, and never blocks unrelated verified work on an unscored claim. Tests
stay narrow, with compatible checks batched on the same build.

When an Evidence Reviewer has stated a plan for a claim, include its witness
and control checks in the same build or run where compatible; report results
to it; never hold other work for it. This is integrator guidance, not a new
execution stage or approval mechanism.

## Project defaults and session start

The project contract has one optional `default_topology` id for development
sessions. Old contracts remain valid. The project page shows a select beside
the contract; saving uses the contract's expected-version flow and preserves
its other fields. Only the user accepts a contract edit.

The new-session form offers the project default preselected, any topology in
the realm, or **plain session**. The creation API's `topology` field is a chosen
id: omission follows the project default, and an empty string explicitly
chooses plain. The head captures the selected topology data in the durable
session spec. Changing a project default does not switch the topology of a
running session.

By default, the lead and its running roles follow newer revisions of their
already selected topology automatically, without user acceptance for each
session. Only the user can edit topology records. Use **Pin topology revision**
to keep a session on its last acknowledged revision. Descendants inherit the
owner's pin unless they explicitly choose to follow latest or pin their own
revision. Unpinning resumes updates at the next quiet boundary; an already
applied revision is never rolled back.

`GET /api/v1/sessions/{id}/topology-pin` returns the effective pin as a JSON
boolean. A human-only `PUT` to the same path accepts a JSON boolean: `true`
freezes the last acknowledged topology and `false` explicitly follows latest,
even when the parent is pinned. Pins are session state, not topology edits.

Each session receives the eligible playbook, role prompts and capabilities at
its own next quiet boundary. `SpecRefreshed` records the applied snapshot and
revision as its acknowledgement; sessions need not reach that boundary
simultaneously. Native Claude Code replaces its idle process to apply the new
instructions and guards.
If an assigned role disappears, the session retains its last applied policy
rather than becoming unrestricted. `own_worktree` controls creation of new
Tasks; an edit does not relocate a running session.

The lead's system prompt receives the playbook and role list through the
editable `topology.lead` wrapper prompt. A role's instructions use the editable
`topology.role` wrapper. The role text itself lives in the topology record.
The lead starts its roles with the existing Task tool, for example
`role: "implementer"`; no deterministic scheduler launches them.

## Role permissions

Task's optional `role` names a role of the parent session's topology. The child
gets that role's instructions and capabilities in its spec; `own_worktree`
uses the existing subagent worktree option. An unknown role is rejected, not
silently treated as a plain subagent.

The role's count is a planning default, not a maximum or an automatic launch
count. Each Task starts one child; issue separate calls to start more than the
default when work is independent. Every call obeys the existing tree-wide
subagent concurrency and depth settings.

Unlabelled descendants inherit the caller's restrictions; a non-lead role
cannot give a local role Task broader permissions. Role Tasks do not combine
with named-agent or remote-template Tasks. An own-worktree role on an unsupported
remote place fails explicitly rather than silently sharing the parent's tree.
Read-only roles do not receive writable kit tools.

Leads and roles can also delegate through `Task` using an authorized template,
for example `template: "document-check"` with no `role`. This is an external
delegation: the child is linked to the call but does not join the topology,
count as one of its roles, or inherit role capabilities. The template's own
session permissions and the usual template authorization and tree limits apply.
The standalone `template_start` path is still refused for topology sessions.

A role needs `may_build` to run classified build commands and to record
integration builds and results. The deny-only guard recognizes common Cargo,
Make, Trunk and Docker build commands, plus custom command patterns retained
from legacy settings. It applies to built-in shell tools and native Claude Code
Bash calls without rewriting them or scheduling builds. Arbitrary shell
programs cannot be fully classified; role capabilities are not an
operating-system sandbox. Project approvals still apply even to a role with
`may_push`; a role permission is not user approval for an external action.
Direct pushes and known mutating tools/commands are also checked against
`may_push` and `read_only` on a best-effort basis, not by parsing every possible
shell program.

Push approval remains a contract instruction, not a Git authorization gate.
Before pushing, use the existing `decision_request` tool's `push_approval`
read mode with the destination repository, branch and full SHA. It returns
trusted lead-chat context and matching user-answered decisions from the same
realm's session tree, using the existing event log and Decisions store. Read
the actual user answer: agent relays and API-token answers are not approval,
and later withdrawals override earlier permission. A matching user answer
does not need a second decision card. Older cards without recorded user-origin
evidence cannot safely supply this check; bounded chat context is identified
so historical approvals are not mistaken for current permission.

## Durable batch board

The `batches` tool is shared by the lead and its roles. It can:

- create a batch with title, owner subagent, branch and/or commits;
- set `writing`, `submitted`, `changes_requested`, `accepted`, `integrating`,
  `green` or `red`, with a note and evidence references;
- add a finding, delivered to the batch owner as a notice;
- list the board after a restart or compaction, or get the measured detail of
  one batch.

The head persists the board scoped to the lead session, with a timestamp on
every state change. The allowed manual transitions are:

| From | To |
| --- | --- |
| `writing` | `submitted` |
| `submitted` | `accepted` or `changes_requested` |
| `changes_requested` | `writing` |
| `accepted` | `integrating` |
| `integrating` | `green` or `red` |
| `green` or `red` | terminal; no state changes |

Only the lead or the owner can create a batch for that owner. The owner
records writing and submission; only the lead accepts or requests changes.
Only a session whose assigned role has `may_build` can
record integration or its result. This does not grant permission to build.
The board refuses integration before lead acceptance. A red batch stays red; the
integrator can send findings to its owner, who addresses them in a **new**
batch. This guard does not schedule work, attest that review occurred, or
verify command exits. The session UI keeps the compact read-only list.

### Cycle plans and build records

Before running any build, the integrator takes all ready, accepted batches
with `batches` action `cycle_create`. Supply `batches` (the ids taken together)
and `builds`: each planned invocation has a unique `name`, `kind`
(`red`, `green` or `gate`), the applied `batches`, optional `tests` names, and
the exact `command`. This links each accepted batch to one durable cycle,
recording the integrator and its applied topology revision. A batch cannot
join two cycles; follow-up fixes are new batches, not rewritten history.

Plan **one combined red invocation** with every batch's test-only commits
applied together and every named regression selected. Attribute each expected
assertion failure by test name: a compile error or one failed assertion is not
proof that every regression reproduced. Then plan **one combined green
invocation** with all fixes, those same regressions and full gates. Repair
mechanical compile failures or drop the offending batch and rebuild the
combination; do not switch to per-batch validation. Independent test or
benchmark steps may run concurrently when the contract permits and the
worker has capacity.

For each invocation, use `build_start` with `cycle` and `build` (its planned
name), then `build_finish` with `exit` and nonempty durable `evidence`, including
test-level results. Head timestamps record the start and end. Finished results
are immutable. `build_plan` appends revised invocations to the original plan;
it never erases a failed build. A rebuild's `dropped_batches` must exclude
exactly those batches from a previous failed build of the same kind. These
drop rebuilds remain visible but are exempt from the watcher's two-build
budget. Mechanical rebuilds still count.

Only a role with `may_build` may create a cycle, and only its integrator may
append plans or record results. Normal approvals and batch handoff
rules still apply; recording a plan grants no execution permission. The
`batches` tool's `list` result is `{batches, cycles}`, retaining plans, build
counts and evidence across restarts. The existing HTTP batch list remains an
array, and the session UI shows each batch's cycle id.

### Revision and metrics

Each new batch records the topology id and generic record version applied to
the session that creates it. The head matches the worker's active snapshot
against its durable `Started` or `SpecRefreshed` event (or the original create
spec for older sessions). If the worker has applied a revision but the event
has not reached the head, creation and integration annotations fail with a
retryable explanation rather than using the wrong revision. A revision stays attached
to the batch; it is not a claim that every later participant or transition
used that same revision. Old rows without provenance remain readable but are
not silently assigned a revision.

- `GET /api/v1/sessions/{id}/batches/{batch}` (`sessions.batches.detail`, also
  `batches` with action `get`) returns the batch, elapsed milliseconds per
  visited nonterminal state, review rounds, change-request rounds, terminal
  outcome flags and findings count. Repeated visits are summed. An open state
  runs through the response's `as_of` time; sending a finding does not reset the
  state timer. One submission opens one round, even if no decision is recorded.
- `GET /api/v1/topologies/{id}/revisions/{revision}/stats` (`topologies.stats`,
  optional `realm`) is read-only. It groups batches by their creation revision.
  State medians use **finished** batches that visited each state, taking each
  batch's cumulative time there. First-pass green means reaching `green` with
  one submission and no change request, divided by all finished (`green` or
  `red`) batches. Review and change-request means use all batches in the cohort,
  including open ones. Rates with no eligible denominator are null.
- Cycle statistics include `cycles`, `builds_per_cycle` (started invocations,
  not unexecuted plans, including failed and drop rebuilds), and
  `batches_per_cycle`, grouped by the cycle creator's applied revision.
  `accepted_wait_for_cycle_ms` is the mean time from first acceptance to
  cycle creation for batches created on the requested revision; accepted batches
  still waiting contribute through `as_of`. Legacy batches already integrated
  without a cycle are omitted from this wait mean. A cycle can combine accepted batches
  from older revisions without changing their provenance. No cycles or no
  accepted batches produces null means, not fabricated zero waits.
- Accepted wait without integration is a **board-derived idle proxy**, not
  integrator utilization. On each board, take the union of this revision's
  accepted-wait intervals and subtract periods when any batch on that board
  (of any revision) was marked `integrating`. Sum the remaining board-time in
  milliseconds. Multiple concurrent waits on one board are not double-counted;
  separate boards contribute separately. These intervals include any currently
  open wait or integration through `as_of`. The metric cannot see other work,
  staffing, delayed annotations, or how many integrators are free.

## Verification

Written regressions cover validation, seed preservation, old contracts and the
default field, session snapshots and prompt rendering, Task role propagation,
durable batch changes and owner notices,
all state-transition pairs and review authorization, revision provenance and
replication lag, cycle planning/claims/build clocks and immutable results,
cycle statistics and legacy waits, default role counts below tree limits,
healthy and unhealthy throughput patterns with injected clocks,
state-duration/statistics arithmetic, live lead/role refresh,
and catalog routes. The registered browser regression picks a topology for a
synthetic project at 1440px and 390px on native and Linux navigator platforms.
These tests are **not run** in the implementing worktree; integration
verification remains required.

## Add only when needed

Earlier ideas are deliberately not built: a full routing vocabulary, declared
typed settings and generated forms, a separate revision store, a research
starter, topology packages, throughput trials and a dedicated project view.
Add one only when experience with real work demonstrates the need.
