# Lines and the ledger

A line is a project's adopted, ordered pipeline. It is data in a versioned
project contract, not a built-in process. No line is active by default.

## Adopt and enroll

In the project contract editor, **Copy starter line into draft** adds an editable
suggestion: design → implement → integrate → review → validate → release. It
does not save or activate anything. All starter gates require user approval;
the starter contains no validation command or capability names. Edit the draft
and **Save contract** to adopt it. The normal expected-version and provenance
rules apply to each line, just as to other contract items.

Each `lines[].value` has `name`, `stages` and `failure_rules`. Every stage has:

- `name`, unique within the line;
- `role`: `template`, `may_build`, `serial`, `concurrency_limit`;
- `exit_gate`: a nonempty list of checks, all of which must pass.

A serial role has a limit of one. A parallel role has a positive concurrency
limit. Admission is per project, line and stage; returned items retain their
slots. Queued items are ordered by descending priority, then arrival and stable
run ID. Admission never preempts an active item. One session cannot own two
admitted items at the same time.

Stage names identify queues across contract revisions, even when their order
changes. While older accepted runs occupy a stage, admission respects the
strictest concurrency limit among those runs and the new candidate.

The project's **Lines** section shows stages as columns and work items as cards,
including elapsed stage time, owner and last outcome. Its form enrolls existing
project work with an attached, same-realm session as owner. **Assign owner**
records the previous run as reassigned and creates a fresh run for the current
stage. It never transfers the previous owner's passing evidence. Template roles
describe the intended worker; this slice does not launch templates or switch a
session's model or placement. Owners are handed off explicitly.

## Exit gates

Checks use a `kind` discriminator:

| Check | Required evidence |
| --- | --- |
| `command_passed`, `name` | Latest exact registered validation command has recorded exit code zero; or latest invocation of that named capability has a structured `succeeded` result. |
| `ci_green`, `capability` | Latest invocation of that named capability has structured status `succeeded` and `details.ci_green: true`. |
| `review_clean` | Latest capability receipt containing `details.review_clean` has status `succeeded` and that field is `true`. |
| `approved_by_user` | The user accepts the head-created card for the current evidence fingerprint. |

Validation-command gates additionally require the stage's build permission and,
when the command declares roles, the stage's template in that allowed list.
This is a gate check, not a shell sandbox: arbitrary commands are not classified
as builds by their spelling or intercepted by this feature. Worker leases and
process admission remain separate scheduling work.

Missing evidence waits. A recorded failure returns the item to its stage owner
as a notice naming the evidence; the stage does not advance and its slot is not
released. A later successful retry can satisfy the gate. An incomplete command,
stdout saying “passed”, an assistant's claim, and an absent exit code cannot
pass a command gate. Approval is not a bypass for other checks. New evidence
invalidates a prior approval fingerprint. Acceptance races against event changes
are rejected. Returning a card sends feedback to the owner.

Gate evaluation runs on durable session events and terminal capability results.
It uses effective history (rewound commands do not count), excludes events from
before stage admission, and discards earlier snapshot evidence after a changed
tree checkpoint. A normal automatic advance waits for a settled turn/task
boundary, rather than consuming a partial tool batch. A new stage starts with a
new evidence boundary. Its contract snapshot remains fixed even if the user
edits the live contract.

## Ledger and measurements

Migration `0081_line_ledger.sql` adds head-owned `line_runs`: one record per
work item per stage run, with a partial unique index for the current run.
Each record retains the accepted contract snapshot plus:

- owner session, line, stage, priority, arrival/start/end and outcome;
- branch, commit and tree identity where available (checkpoint commits are
  snapshot commits, **not** assertions about a branch tip);
- actual shell command calls, start/end observations, optional process exit
  code, and saved output path or durable session event/task reference;
- full structured capability receipts and their invocation IDs;
- external CI references from `details.ci_run_id` or `details.ci_run_ids`, when
  supplied by an accepted capability result;
- gate failures, per-command failure class and stage failure class;
- separate nullable queue, lease-wait, run, and review/interaction timings.

Work-item API responses include `line_state`: the current stage run (if any)
and the complete stage-run history. These are derived from the head ledger,
not writable work fields.

Failure classes are `source`, `flake`, `environment`, `cache`, `capacity`, or
`unknown`. `failure_rules` match an optional exact exit code and an optional
case-insensitive literal output `pattern`, in order; the first match wins.
An empty unconstrained rule is rejected. Exit zero is not a failure. An
unmatched nonzero or missing status remains unknown, never automatically a
source defect or a flake. Structured capability `product-failed` and
`infrastructure-failed` statuses classify as source and environment respectively.

Queue time is admission minus arrival. Run time is the union of observed command
intervals, so overlapping commands are not double-counted; it is not wall-clock
stage duration or model generation time. Foreground call start is the durable
tool-call observation, not an invented process-start timestamp. Review/interaction
time is card-open to answer. Lease wait is currently unknown because this slice
has no authoritative lease interval events. Branch identity also remains unknown
unless a future authoritative event provides it. Unknown is JSON `null`, not zero.

Foreground shell results carry a new optional worker-recorded exit code and log
path. Background shell events carry an optional process exit code, separate
from the legacy numeric field whose default zero did not distinguish unknown.
Old workers and native foreground tools lacking structured status still appear
in the ledger, but cannot satisfy an exit-code gate. Status is never parsed from
stdout. Native capabilities can still supply structured results.

## API and agent catalog

- `GET /api/v1/lines/starter` (`lines.starter`): copyable suggestion only.
- `GET /api/v1/projects/{id}/lines` (`projects.lines`): stage columns and ledger,
  scoped to callers who may see the project.
- `POST /api/v1/projects/{id}/lines`: user-only enrollment with `work`, `line`,
  `owner_session`, and optional numeric `priority`.
- `POST /api/v1/projects/{id}/lines/owner`: user-only handoff with `work` and
  `owner_session`.

Only the read operations are advertised in the agent catalog. There is no
agent-write endpoint for evidence, outcome, timing, approval, or advancement.
Agents contribute evidence only by actually using the existing tools and
capabilities. Enrollment, ownership changes and approval-card acceptance reject
agent and token-origin requests. Approval notifications do not carry actionable
bearer links. The head reconciles current runs at restart to repair pending card
or return-notice delivery.

This is the simple line view, not the richer board, metrics, machine strip or
timeline. Automatic role-session creation, build interception and lease-wait
measurements belong to subsequent scheduler integration.
