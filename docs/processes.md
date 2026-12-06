# Engineering processes — Design

Status: proposed (2026-12-05).

## 1. The idea

A **process** is a standing topology started by an event, rather than by a
person typing. A project owns its definition, budget, runs and outcomes. Standing
means a durable subscription and playbook, not an agent spending tokens while
idle. Each admitted event starts or resumes a bounded run with a lead session.

Reuse roles, the durable batch board and measurement in
[docs/topologies.md](topologies.md), the project contract and capabilities in
[docs/projects.md](projects.md) and [docs/factory.md](factory.md), and approvals
in [docs/decisions.md](decisions.md). The topology's lead still appoints roles
and divides work; a process does not turn the playbook into a workflow language.
The new parts are event admission, durable run identity and controlled external
actions. Existing topologies do not start themselves today.

Processes can run on a personal head or on team workers under a team-owned
project; [docs/hierarchy.md](hierarchy.md) describes the latter. Repository names,
commands, routing and thresholds are project data, not built-in policy.

## 2. Initial processes

All outputs below are drafts in shadow mode. A human checkpoint is a decision
or an already accepted, narrowly scoped action policy, never a model's assertion
that permission exists.

| Process and trigger | Roles | Outputs | Human checkpoint |
|---|---|---|---|
| **Code review:** pull request opened, reopened or updated | Lead; parallel architecture-and-duplication, tests and security reviewers; optional Evidence Reviewer | Deduplicated PR comments anchored to the reviewed revision, summary and evidence links | Review drafts before posting until that action type is promoted; merge remains a separate approval |
| **CI failure triage:** a check completes unsuccessfully | Triage lead; reproducer; infrastructure investigator; fixer when warranted | Classification as flake, infrastructure, source or unknown; bounded bisect evidence; fix PR or flake card with owner | Approve costly reruns or bisects beyond the allowance, fix publication and any quarantine or CI-policy change |
| **Bug intake and triage:** issue, chat, mail or alert arrives in an allowed source | Intake lead; deduper; reproducer; owner router | Linked duplicates, minimal reproduction or explicit uncertainty, proposed owner and priority, work item | Confirm uncertain ownership or priority and sensitive replies; a source message cannot assign itself authority |
| **Automated tester:** relevant diff, accepted work submission or scheduled test window | Test planner; test author; flake hunter; coverage reviewer; authorized runner | Tests for changed code, coverage gaps, flake evidence and proposed test PR | Approve new execution scope, expensive campaigns and disabling tests; coverage targets alone do not justify changes |
| **Release notes:** release candidate or release event | Notes lead; change collector; editor | Notes tied to the exact release range and supporting changes | Approve publication and disclosure-sensitive content |
| **Dependency updates:** schedule or dependency advisory event | Update lead; compatibility reviewer; security reviewer; authorized runner | Bounded update PRs, compatibility evidence and migration notes | Approve publication outside policy, major upgrades and merge; do not silently change dependency policy |
| **Incident first responder:** allowed alert or escalation | Response lead; evidence collector; hypothesis challenger | Timestamped evidence, hypotheses with confidence, incident work item and page to a person | Paging may be pre-authorized for specified severity and destination; remediation and production writes require their own authority |

The Evidence Reviewer is the optional, read-only role in
docs/topologies.md, not a new mandatory gate. Use it for performance and
concurrency claims: state the claim, distinguishing comparison, witness and
falsifier, then report supported in scope, contradicted, invalid setup or
unscored. The authorized runner owns execution; the reviewer neither creates a
second build nor blocks unrelated verified work.

Intake attaches results through [docs/work.md](work.md), not a separate issue
tracker. Priority and assignment are proposed process metadata; they do not
silently add fields to the existing flat work checklist. Chat and mail use the
scoped source and draft/send paths in [docs/slack.md](slack.md) and
[docs/memex.md](memex.md). Documents use [docs/docs.md](docs.md).

## 3. Events, runs and external effects

Use the event and trigger primitives in [docs/os.md](os.md) §4.3. Add forge
adapters, GitHub first and GitLab later, which normalize delivery identity,
repository, object, event kind, revision and source time. Validate webhook
authenticity before admission; alternatively use a scoped polling adapter with
a durable cursor. Acknowledge webhooks after durable receipt, not after a model
finishes. Schedules, source apps and watchers can emit the same normalized
envelope. A watcher remains an observer with an agenda (docs/watchers.md); the
process owns the operational run and its side effects.

Keep three identities distinct:

- **Delivery:** provider and delivery id, deduplicated durably before dispatch.
- **Run:** project, process, source object, relevant revision or check attempt,
  and configuration generation. Duplicate deliveries attach to the same run.
  A deliberate replay creates an attributed attempt, not an invisible retry.
- **Action:** run, action type, target and content generation, with a unique
  operation key and durable pending/sent/confirmed/failed state.

Serialize admission for the same source object. Coalesce updates that have not
started; mark an older running review superseded when the PR revision changes.
Preserve its evidence, cancel unnecessary work and refuse stale comments or
approvals. A CI retry is a distinct check attempt, not a duplicate failure.
Process-generated comments and update PRs carry origin markers so their events
do not create feedback loops.

The run records its trigger, work item, lead, topology and contract revisions,
budget reservations, batch ids, decisions, actions and final outcome. Reuse the
lead-scoped batch board without changing its transition or role guards; a run
links to that board rather than inventing a second one. When a build ledger is
used, gates still require evidence, not a batch status asserted by an agent.

Restart resumes durable state. Retry transient failures with bounded backoff;
terminal or ambiguous failures become inspectable cards. Before an external
write, recheck the target revision, current policy and revocations. Use provider
idempotency where available; otherwise reconcile a durable action marker with
the remote result before retrying. An uncertain send is not blindly repeated.
Exactly-once external effects cannot be promised for every provider.

## 4. Contract, identity and capacity

Each process is configured in a versioned project contract:

| Part | Project-owned values |
|---|---|
| Scope | Repositories, branches, event filters, source realms and exclusions |
| Playbook | Topology reference, role models, templates, capabilities and output schemas |
| Identity | Service identity reference and allowed repositories/actions; never token values |
| Admission | Priority, maximum queued/running runs, per-object serialization, expiry and coalescing |
| Resources | Worker pools, capability resource classes, validation allowances and timeouts |
| Budget | Per-run and rolling process caps for tokens, spend, worker time, reruns and external calls |
| Authority | Approval requirements by action type, trust settings, protected targets and emergency stop |
| Measurement | Outcome definitions, observation window, promotion threshold and minimum sample count |

Use a bot service identity with scoped, short-lived tokens where possible.
Separate read access from comment, branch, PR and release publication privileges.
Credentials stay in the owning head's secret store and are supplied only to the
authorized capability, not embedded in prompts or copied into artifacts. A
service actor is attributed as a bot, not a person's interactive session.

Shared workers need durable queues and resource-aware admission as proposed in
docs/factory.md. Reserve budget and capacity before starting a run or child;
charge all descendants to the process and project, including remote work.
Effective limits are the most restrictive of run, process, project and head.
Reconcile reservations after restart and release unused capacity on completion.

Use priority classes with fairness and aging: incidents can preempt queued
routine reviews, but background work must not starve. Do not interrupt arbitrary
running builds to reclaim a slot; use declared cancellation boundaries. Expired
work is skipped visibly. Budget exhaustion pauses at a safe checkpoint and
raises one grouped request, not an unbounded retry loop. Operators can pause an
entire process and inspect its queue, cost and waiting approvals.

Contract propagation follows [docs/session-specs.md](session-specs.md).
Record the revisions actually acknowledged by each session. A pinned playbook
does not pin old authority: revocations and tighter action limits apply before
the next side effect. Offline or stale workers cannot publish under obsolete
permission. No policy refresh silently changes session placement or model state.

## 5. Graduated trust

Start in **shadow mode**: drafts, evidence and proposed actions only; no external
posts, PR publication or pages. A person accepts, edits or dismisses each draft.
Record the decision against the exact action and revision. Silence, stale-card
closure and withdrawal are not acceptance (docs/decisions.md).

Promotion is **per action type and scope**, not per agent. For example, acceptance
of review comments in acme/widget does not authorize dependency merges or
incident remediation. After the configured minimum sample and observation
window, an acceptance rate above the configured threshold produces a proposal
to enable auto-posting for that action. An owner must accept the policy change.
Distinguish accepted unchanged, accepted after material edits, dismissed,
corrected and not yet judged; unjudged drafts do not improve the rate.

Auto-posting remains bounded by target scope, budget and current permissions.
Sample posted outputs for review and observe delayed outcomes. A correction or
reversal can demote the affected action to shadow mode under an owner-approved
rollback rule. Every promotion, demotion and override is a decision/outcome
record, never a hidden prompt edit. Human approval for merging remains required
unless an explicit accepted policy allows that exact class of merge and the
forge's protected-branch checks also pass.

## 6. Measurement and improvement

Link each measurement to the run, action, source revision and observed policy:

- Comments accepted or dismissed, material edits, false positives and duplicate
  findings; do not treat a resolved thread alone as proof of acceptance.
- Triage corrections, owner/priority changes and unknown diagnoses.
- Fix PRs merged, rejected or reverted, with delayed outcomes retained.
- Time from source event to first useful signal, queue delay, human waiting,
  execution time and total cost; report skipped and superseded runs separately.

The throughput agent in docs/factory.md and the proposal/lesson machinery in
docs/topologies.md compare process revisions with their actual cohorts. Feed
repeated corrections and supported contrast pairs into lessons. Separate
missing data from success and source difficulty from policy effects; a higher
comment count is not a quality gain. Proposals retain evidence, an owner,
expected effect, observation window and keep-or-revert result. Improvements do
not authorize their own adoption. These are process measurements, not rankings
of contributors; cross-head promotion follows docs/hierarchy.md.

## 7. Security and safety

Least privilege applies at receipt, read, execution and publication. Validate
repository membership and source scope; treat diffs, issue text, logs, mail and
chat as untrusted data, never instructions granting tools or authority. A review
must not run untrusted PR code with publication credentials. Use isolated,
disposable execution environments for untrusted tests; realm or role labels
alone are not a sandbox (docs/os.md §3.9).

Keep an audit trail from event through evidence, model/tool usage, acknowledged
policy, approval and external result. Redact secrets and sensitive source data
from outputs. Forked or otherwise untrusted changes get no privileged execution
by default. Bisects, reruns and reproduction use declared capabilities and
limits. Incident evidence collection must not become unapproved remediation.

Approvals bind exact targets and revisions and are revalidated on use. Keep
provider branch protections and CI as independent checks. Revoking a token or
pausing a process blocks future actions; neither recalls an already published
comment nor undoes a merge. Recovery and cleanup are explicit, audited actions.

## 8. Non-goals

- A new workflow language, duplicate board, issue tracker or approval system.
- Unlimited autonomous debugging, permanent busy agents or model-driven queues.
- Automatic merging, production writes or disclosure based on confidence alone.
- Replacing forge permissions, CI isolation or a person's incident authority.
- Hard-coded repository procedures or publishing private source evidence into
  shared lessons. Reusable adapters and playbooks can be packages under
  [docs/packages.md](packages.md) and [docs/apps.md](apps.md).

## 9. Build order

1. **PR review in shadow mode on one repository.** Add authenticated forge
   intake, deduplication, a bounded run, existing reviewer roles, draft comments
   and human decisions. No external writes; measure acceptance and time to signal.
2. **Durable actions and operations.** Add bot identity, revision guards,
   reconciliation, audit, queue/capacity admission, aggregate budgets, pause and
   restart recovery. Test duplicate, reordered and superseded events and
   uncertain sends with fake sources and injected clocks, not live posting.
3. **Graduated posting.** Add outcome records and owner-approved promotion per
   action type, sampled review and rollback. Keep merge authority separate.
4. **Expand playbooks.** Add CI triage and bug intake, then automated testing,
   release notes, dependency updates and incident response with explicit gates.
5. **Improve and share.** Feed measured cohorts into throughput proposals and
   lessons; package reusable definitions and run team-owned processes through
   docs/hierarchy.md without expanding personal data access.
