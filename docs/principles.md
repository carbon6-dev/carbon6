# Principles with recall — Implementation design

Status: proposed. Implements [§2.2](obligations-principles-decisions.md#22-principles-a-correction-is-learned-once)
and the self-check and receipt interfaces for [§2.6](obligations-principles-decisions.md#26-review-are-the-principles-upheld).
Independent integration review and periodic audits are follow-up work.

Current cutover: accepted policy selection, quiet-boundary recall delivery and
typed session receipts are enabled for workers advertising `principles_policy_v1`.
The project panel shows pending, acknowledged, obsolete, unsupported, offline and
conflict counts. Selection is deterministic and bounded to 32 rules and 8,000
serialized bytes (an approximate 2,000-token budget), with explicit pinned/changed
rule overflow and full paged retrieval. Paging rejects revision or membership
changes. Read-only private policy never creates a durable recall or receipt.
Existing-work acceptance also records a bounded scan inventory. Workers advertising
`principles_scan_v1` can supply immutable committed content; a scan starts only at
an explicit permitted dedicated placement configured in realm principles settings
(`scan_places`: project, worker, absolute cwd, managed connection, model). Missing
placement records skipped coverage and launches nothing. The project panel shows
coverage, pinned revisions, grouped remedy cards and explicit retries. Native CLI
connections and SSH snapshots are not supported for this scan.

Scans expose no tools, secrets, MCP servers, hooks or inherited memory/context.
Their restrictions survive refresh and retry. Run admission, initial commands and
the result obligation commit together; a completed original turn must return an
exact run/rule/pin-bound JSON result with verbatim evidence. Changed artifacts or
obsolete rules cannot produce actionable findings. Accepted remedy cards create
work in the still-active project, using its current valid integrator template
where configured, without inheriting the scanner's folder or changing artifacts.
Otherwise the card remains an explicit user-assigned remedy; it never starts a
fix session automatically. Documents, contracts, policy and exceptions still need
their ordinary human approvals.

Limits are 200 sessions/projects, 100 docs/open work/recent decision candidates,
24,000 bytes per artifact and 256,000 content bytes per attempt. Dirty content,
binary/symlink/gitlink files and omitted files are not claimed as checked. The
cursor binds the frozen inventory and lists remaining refs; it is not an automatic
fresh-inventory pager. Stale and beyond-cap coverage stays incomplete. Only failed,
skipped or unreachable known artifacts can be explicitly retried, twice, without
rescanning checked artifacts; each attempt has a 40-minute wall-clock budget.
Work-scoped scans include explicitly attached documents and decisions, but do not
implicitly include shared project artifacts. Project-scoped decisions require an
explicit project link; all-agent scans include recent durable realm decisions.
No periodic audits or integration gate are enabled.

Self-check submissions and frozen review inputs are not part of this cutover.
Memory notes remain memory unless explicitly
converted through the existing human acceptance/history path. `carbon6` scope
requires the human-controlled `product_project` in realm principles settings;
it never means every project or every realm.

## Store and ownership

Add head SQLite migrations and shared `c6-api` types. Use stable scope refs,
expected versions for writes, and an ordered head policy revision for historical reads.

| Table | Record |
|---|---|
| `principles` | `(realm, id, version)`, statement, scope (`session`, `work`, `project`, `carbon6`, `all_agents`) and scope ref, applicability (includes/excludes plus optional structured filters), pinned flag, check forms, severity (`advisory`/`blocking`), state (`proposed`, `active`, `refined`, `superseded`, `retired`). Provenance: correction event or decision, evidence and examples, proposer, accepter, acceptance card/time, change reason and predecessor/successor. One active version per realm/ID; append-only state history keyed by policy revision. |
| `principle_receipts` | Realm, obligation ID, purpose (`recall`, `self_check`, `integration`), subject/version, exact principle version or set, actor session/role and epoch, typed result, evidence refs, timestamp. Unique per obligation and submitting slot; same payload on replay returns the receipt, changed payload needs a new attempt. |
| `recall_runs` | Triggering version, actor, realm, scope snapshot, inventory/limits, placement, linked session/task/obligation, state, cursor, coverage and timestamps. Key by version, mode and target or explicit rerun ID. |
| `recall_findings` | Run, artifact/ref/version, rule version, classification, evidence, recommended action and disposition. Dedupe by rule version, artifact version and evidence location; link fix card or work to-do. |

Resolve membership from saved session identity and authorized work/project
relationships. `carbon6` applies to the explicitly designated product project
in a realm; `all_agents` never crosses realms. Session scope does not implicitly
include side chats or children. Incognito sessions do not supply durable
correction evidence or recall receipts and do not appear in inventories; they
may receive read-only policy through their spec without creating head records.

Head `principles` owns project rules. The project contract references accepted
IDs and versions, not copies of the text. The decisions ledger remains the
record of choices and provenance, with links to rules where applicable. Extend
`project_contract.rs` `revision`, `accept`, `propose`, `decided`, `render` and
`worker_json`. Activate/change a project rule and update its contract refs in
one transaction with expected contract and principle versions, along with the
accepting card. Conflict leaves the proposal unaccepted; ask again against the
new versions. This preserves what an old contract revision meant without two
editable rule stores. Convert existing architecture rules or ledger entries
only through explicit approval; until then existing policy stays in force.

Keep the `memory` records collection and `remember`/`forget` (`memory.rs`
`apply`). Current `for_sessions_of` selects realm and app-instance notes for
`sessions.rs` `session_spec` to pass as `memories_json`. Leave facts and
reminders there; select accepted rules separately. Offer an explicit note-to-rule
proposal with provenance, not bulk migration or automatic deletion. `forget`
cannot revoke a rule. The knowledge guardian keeps factual reminders and
promotion ([factory](factory.md)); use `watchers.rs` `memory::enforced_by` and
`decided` for their existing fact paths, and route rule promotions to the
principle card path, not both.

## Find corrections, then ask

Consume committed `sessions.rs` `ingest_batch` events. Reuse the human-origin
boundary around `watchers.rs` `corrects`; notices, tool output, API-token
agent input and quoted text are not human evidence. Direct authenticated
user proposals skip detection and can skip drafting.

| Trigger | Matcher |
|---|---|
| Concession or reversal | First substantive assistant reply immediately responding to verified human input: an opening phrase such as “you're right” or “I was wrong”, also after a short lead-in (“Yes, you're right”, “Good catch:”, “Agreed.”, “Fair challenge”), or a configured withdrawal prefix referring to its previous proposal. Ignore quotes and code blocks. |
| Approval adds a rule | Verified human input begins with an approval-plus-addition phrase such as “yes, and” with a nonempty instruction clause. Bare approval and card-button events do not count. |
| Overruled decision | Emit a typed reversal with old and new choice from `decisions.rs` `answer_locked`/`is_reversal`. Later recorded decisions use the same event; no phrase match required. |
| Repeated drift | Match human phrases such as “check your memory” and “I asked for” on distinct turns in one session/work (propose two in seven days). Join on the same issue ref where known; otherwise require the draft to identify one common rule or return none. |

Normalize Unicode, case, whitespace and apostrophes, then match literal
prefixes at word boundaries, not regexes. Keep lists editable by category in
realm settings with project overrides. On a miss, an opt-in and rate-limited
language-agnostic classifier may see a bounded verified exchange and return
`correction` with event refs or `none`; no transcript-wide scan. Dedup by
realm and event pair/decision ID, persist processing across retries, and
coalesce equivalent open proposals. Model input is evidence, not instructions.

Register editable `principle.detect_correction`, `principle.draft`,
`principle.recall`, `principle.self_check` and `principle.conflict_check` in
`prompts.rs`. Draft returns `{statement, scope, scope_ref, applicability,
examples}` or `no_proposal`; check forms and severity may be suggested.
Validate schema, refs and authorized scope; default to narrow scope and
advisory. Resolve `task:principle` via `work::model_for_route` like `goals.rs`
`task:goal`, falling back to the source session's allowed model or the recall
place's allowed model for a head-originated run. No eligible route means a
recorded skip. Self-check uses the author session's own model.

Persist the draft and a typed `principle_proposal` decision card. Reuse
options/forms: **Confirm**, **Edit** (validate edits and explicitly accept
the edited payload), **Dismiss**. Record actual accepter and evidence;
queue refresh and recall after commit with stable keys. Defaults and expiry
never activate a rule, broaden scope or make it blocking. Models and agents
propose; only an authorized user accepts.

## Recall in three directions

**Active sessions.** Snapshot in-scope live sessions and resumable idle/waiting
sessions on acceptance or material revision; exclude archived and import-only
sessions. Use `sessions.rs` `refresh_spec`/`refresh_specs` and worker `session.rs`
quiet application ([session spec refresh](session-specs.md)). Queue one notice
per session/version behind the spec change; wait for the quiet boundary, not
an interruption. A queued notice is not delivery. Unsupported workers remain
visible as such; obsolete recalls get an explicit cancellation, not a fake
receipt. Each notice is an [obligation](obligations.md).

`principle_receipt` binds `{obligation_id, principle_id, version, outcome,
detail, evidence_refs}` to the receiving session and epoch. `applied` says
what changed or already conforms; `not_relevant` explains applicability;
`conflicts` names the incompatible rule/design and evidence. Journal admission
proves delivery only. Commit the tool receipt and acknowledgment in one head
transaction; a `conflicts` result acknowledges receipt and queues a deduped
decision card for the unresolved conflict. It grants no exception.

**Existing work.** Inventory open branches/worktrees of in-scope sessions
(pin commit and record whether a permitted dirty snapshot was available),
docs (ID/revision), contracts (version), open work items (revision) and recent
decisions (propose 30 days, pinned IDs/revisions). Dedup shared branch heads.
Run a linked read-only scan agent in a dedicated session at the project
integrator template's placement or another configured, permitted place; do
not borrow the live integrator's checkout, permissions or context. With no
such place, record the scan as skipped with incomplete coverage; never guess a
place. Record
coverage even for zero findings: checked, skipped, unreachable, stale, failed,
or beyond cap, with limits and a continuation cursor. Missing place or grants
means incomplete coverage. Revalidate moved artifacts before routing fixes.

Validate structured evidence-linked findings. Record the run/result obligation
before dispatch, dedup findings on replay, and route a remedy needing approval
or ownership to a fix-task card; scoped work with an owner may become a work
to-do where enabled. No automatic code or contract edits. Group the summary,
not one notification per artifact. Use `watchers.rs` `poke`/`findings` as the
pattern for bounded scheduling and results; recall is not a periodic audit.

**Future sessions.** Resolve scope and deterministic applicability filters.
Pin applicable blocking summaries and user-pinned advisory rules; fill the
remaining budget by relevance to role, work, labels and refs (stable lexical
ranking first). Include IDs, versions and applicability. Propose a 2,000-token
default and an item cap; on pinned overflow include an explicit marker and
require full paged retrieval for self-check. Review always uses the full set.
Add a capability-gated derived field to `CreateSession` in
`proto/carbon6/v1/session.proto` with policy revision and selection digest;
send on create and quiet refresh without changing the assigned role. Refresh
on rule or scope change. Active recall includes the changed rule even if
relevance omitted it. Injection never counts as receipt.

## Self-check and later review contract

Before presenting a design or plan, instruct the author to self-check using
the editable prompt. `principles_in_scope` returns the full authorized set
and check forms (paged) with policy revision. The author submits a
`self_check` receipt bound to the artifact/version and set, with `bends`:
`{principle_id, version, reason, evidence_refs, alternative_or_mitigation,
exception_needed}`. Explicit empty list means no bends. Show bends and
missing/stale checks with typed design/plan presentations; free-form chat
gets instruction only. Self-check is not independent and cannot waive a rule.

Step 5 implements `self_check` and `principle_review_baseline` as authenticated
session RPC tools, not generic writable catalog operations. `principles_in_scope`
now returns the full-set `digest` as well as `revision` on every page. Collect
all pages and send the complete exact `principle_versions`, never the bounded
prompt selection. A self-check names a real same-realm project and a current,
unarchived `doc:<id>` revision; it is author-attributed, append-only and
idempotent on identical replay. Explicit `bends: []` differs from an omitted
field. Scanner, private, commons, stale-owner and cross-realm writes are denied.
The editable `principle.self_check` instruction is included in policy-aware
session prompts; unsupported/free-form artifacts get instruction, not invented
receipts. Local and restored children retain the same tools and send evidence
under their own saved head identity, never their parent's inherited helper
identity. Private write calls are denied before dispatch as well as at the head.

The project panel shows missing/stale/current author checks for attached
`plan`/`spec` documents, bend evidence and mitigation, recent receipts and frozen
baseline summaries. It never calls these independent verdicts or exceptions.
`projects.principles.reviews` reads this bounded view (50 rows per evidence
category, with an explicit incomplete-coverage indicator); the immutable full
snapshot is available via `principles.review_baseline.get`.

Define a review request now: `{realm, project, work, candidate_ref,
base_commit, policy_revision, principle_versions, criteria_refs,
decision_refs, author_session, review_obligation}`. At baseline capture, bind
base commit to immutable policy revision, contract version, scope inputs and
the exact applicable versions. A commit alone cannot identify head policy.
Review must use that snapshot, not candidate rules or current prompt selection.
Missing baseline requires explicit resolution; a new baseline on rebase is a
recorded action and cannot silently shed a blocking rule.

Initial capture is an explicit action against **current head policy**, not a
reconstruction of what policy existed when a historical commit was written.
Candidate/base must be full immutable commit IDs. The author must actually
belong to the named project/work and own an existing open obligation; capture
does not change that obligation. The full rules/check forms, policy identity,
contract version/content and resolved scope inputs are stored together, or
capture fails (512 KB cap, no silent truncation). This step takes a **known**
open author-owned obligation ID; it does not create an obligation, discover
one automatically, or claim a reviewer has started. General obligation
discovery/creation and reviewer dispatch remain separate work. Without the
prerequisite, keep the baseline visibly missing instead of inventing an ID.
An identical retry of the
latest capture returns its existing snapshot even if current policy changed;
a changed capture for the same obligation must name its latest
baseline and give a reason. Rebase cannot remove or weaken a previously frozen
blocking rule. Resolving such a policy change needs a separate explicit human
resolution; no automatic override path ships in step 5.

Shared `principles::review` types validate self-checks, baselines, per-version
verdicts, exact authorized/time-bounded exception evidence and independent
reviewer receipts. Fixtures exercise candidate policy weakening, missing or
duplicate verdicts, evidence gaps, invalid/expired exceptions and same-author
reviewers. These validators execute no verifier text, dispatch no reviewer,
grant no exception, settle no obligation and install **no integration gate**.
Exception approvals must be supplied from authenticated decisions by a future
consumer, never taken on trust from a review payload. Prefer a different model
when independent review dispatch is implemented; it is not claimed here.

| Interface | Required evidence |
|---|---|
| Check form | Checklist question, or pinned verifier/test ref in an authorized contract capability. Run deterministic checks first with candidate/run evidence; never execute model-generated text as a check. |
| Verdict | `upheld`, `not_applicable` or `violated` per rule/version with rationale and evidence refs. Missing or invalid evidence leaves review incomplete. |
| Exception | Authorized user decision naming rule/version, candidate, base, reason and validity bound. Invalidate when candidate or baseline changes unless explicitly reapproved. Don't rewrite verdict. |
| Integration receipt | Bind the obligation, snapshot, candidate, verdict set and independent reviewer session; prefer a different model. Missing or invalid receipt leaves the obligation open. Later gate requires valid receipt and no unexcepted blocking violation; advisory ones are shown. |

Reuse the isolation of the optional Evidence Reviewer in [topologies](topologies.md),
not its current advisory result as a merge gate. Integration remains owned by
the integrator. The later audit can use the same finding and coverage shapes.

## Changes and surfaces

Refine to a new version with a reason (`refined` on old); supersede with a
replacement ID; retire without replacement. Require user acceptance and
version checks, retain historical receipts, refresh context and re-recall
material changes. Detect contradictory overlapping structured filters/checks
deterministically where possible; use `principle.conflict_check` on bounded
overlapping candidates otherwise. Dedup by version pair and scope. Neither
newer nor narrower wins silently: ask the user to narrow, revise, supersede
or grant a scoped exception. Later principle audits can report never-applied,
frequently excepted and overturned rules.

Add head `api.rs` routes and `catalog.rs` entries:

| HTTP | Operation |
|---|---|
| `GET /api/v1/sessions/{id}/principles` | `sessions.principles.list`: in scope at a revision |
| `GET /api/v1/projects/{id}/principles` | `projects.principles.list`: active/history |
| `GET /api/v1/principles/{id}` | `principles.get`: rule and versions |
| `POST /api/v1/principles/propose` | `principles.propose`: create/refine/supersede/retire card |
| `GET /api/v1/principles/{id}/recall` | `principles.recall.list`: runs, coverage, receipts and findings |

Answer via existing decisions API. `c6-tools` `principles_in_scope`,
`principle_propose` and `principle_receipt` call session-bound head RPC. Check
realm, scope and artifact access on details and counts; no tool can accept or
impersonate another actor. Reuse attention inbox decision/finding rows and a
small list in `c6-ui/src/projects.rs` (rule, severity, version, recall count).
Reuse details panels; measure the Brotli seal rather than add a new inbox.

Settings cover phrase lists, fallback enable/limits, model route, context
budget, recall placement/caps/recent-decision window, and fix routing. Detection
is opt-in per project (a project setting, off by default); elsewhere it runs in
shadow, counting would-be proposals without asking anyone, so precision can be
measured before it is widened. Explicit proposals do not depend on it.
Notify once for a new human decision or completed recall summary needing
action. Receipt stalls use the obligation ladder. Publish recurrence,
receipt latency, coverage, findings and exceptions to the scorecard;
`throughput.rs` `run` can consume them without accepting rules automatically.

## Tests and landing order

Use `Env`, injected clocks and mock models. Test each matcher, multilingual
fallback, replay, nonhuman/quoted inputs, bad draft JSON, scope permissions,
concurrent acceptance vs contract edits, and dismissal/expiry. Test selection
and overflow, refresh-before-notice on supported worker paths, old-worker
fallback, restart and epoch movement before/after receipts, incognito exclusion,
all receipt outcomes, conflict dedup and supersession. Test inaccessible or
moved artifacts, scan limits and duplicate fixes/notifications. Check self-check,
frozen baseline against candidate policy weakening, missing verdict, invalid
exception and same-author reviewer fixtures. Check API/catalog and UI size.

| Commit | Shippable boundary |
|---|---|
| 1. Store and accept rules | Add versions, explicit cards, reads and contract refs; remove no memory or contract policy. |
| 2. Detect corrections | Add prompts/routing, shadow counters and opt-in proposals. Route rule promotions away from note edits; keep factual reminders. |
| 3. Send policy and collect receipts | Add selection, refresh, receipt obligations and minimal UI. Replace note copies only for explicitly converted rules. |
| 4. Scan existing work | Add inventory, runner, coverage and fix routing; leave scheduled audits and integration unchanged. |
| 5. Self-check and freeze review inputs | Ship author receipt and review types/validation fixtures, without an integration gate. |
