# Obligations, principles and decisions — Design

Status: proposed (2026-12-16).

## 1. Why

Today the transcript is where everything important lives: what the work is for,
the choices an agent made, the corrections the user gave, and the promises to
report back. Three analyses of a month of real use showed what that costs:

- **Attention.** Most of the user's time in sessions went to finding out what
  is happening and carrying information between sessions: asking for status,
  relaying reports, nudging stalled work. Lost or undelivered reports and
  unnoticed stalls were the largest single cost.
- **Corrections don't spread.** When the user corrects a choice ("why does this
  path need a special case?", "don't hardcode that number"), the agent agrees,
  fixes the local case and moves on. The same correction recurs in other
  sessions, and earlier work built on the old choice is not revisited.
- **Unverified claims and forgotten instructions.** A large share of
  corrections were factual claims the agent had not checked, or instructions it
  already had and drifted from. Many approvals were rubber-stamps of the
  agent's own recommendation.

The common cause: important state is buried in text that only a human reading
every transcript can find. This design makes that state **durable objects owned
by the head**, each with an owner, a lifecycle and a guarantee. Transcripts
become logs. The user looks at objects, not walls of text. Models are used only
where judgement is needed; everything else is deterministic.

## 2. The objects

### 2.1 Obligations: nothing gets lost

An **obligation** is any promise of future work or delivery: a subagent task, a
report owed to a parent, a message a worker has accepted, a `wait_for`, an
external watch (a CI run), a hand-off between roles, a decision card awaiting an
answer.

- **Lifecycle:** created → started → finished → delivered → acknowledged. Each
  transition is timestamped and recorded by the head; workers report
  transitions, the head owns the record.
- **Deadlines:** each obligation carries a deadline or budget (explicit, or
  derived from history as for background-process budgets in
  [liveness](liveness.md)).
- **Guarantees:**
  - an obligation either advances or is escalated: to its owner, then the
    owner's parent, then the user — once per episode;
  - a failed delivery is retried until delivered or explicitly abandoned,
    never dropped (a worker that refuses with a transient error gets it again
    when healthy);
  - "accepted but never started" is an obligation stuck at *created*, caught by
    the same sweep.
- **Status is derived, not asked for.** A session's or project's status is a
  query over its open obligations: what is open, who owns it, where it is
  stuck and since when. Status updates (docs/status-updates.md) render this
  query.

Obligations generalize what exists: liveness wait obligations, report
delivery, `SendMessage` task ids, `wait_for` subscriptions, journal-error
re-delivery and decision cards.

### 2.2 Principles: a correction is learned once

A **principle** is a versioned rule:

| Field | Meaning |
|---|---|
| statement | the rule, stated generally ("one general mechanism for every writer; no path-specific special cases") |
| scope | a session, a work item, a project, carbon6 itself, or every agent |
| applicability | when it applies and when it doesn't, in a sentence or two |
| provenance | the correction that produced it, who accepted it, examples |
| check forms | optional: a checklist question, a deterministic verifier, a test |
| severity | advisory, or blocking at review (§2.6) |
| state | proposed, active, refined (new version), superseded, retired |

**Where principles come from:**
- the user states one directly;
- carbon6 detects a course correction and proposes one for the user to
  confirm. Detection is deterministic first: an agent concession or reversal
  after a user message ("you're right", "that's a better design", "I was
  wrong", withdrawing a proposal), a user "yes, and …" approval that adds a
  rule, or a user overruling a recorded decision (§2.3). A model then drafts
  the general statement, scope and applicability;
- repeated drift from an existing instruction ("check your memory", "I asked
  for…") strengthens that principle (pin it, raise its severity) rather than
  creating a new one.

**Recall.** When a principle is accepted or changes:
1. **Active sessions in scope** receive it at their next quiet point and return
   a **receipt**: applied, not relevant, or conflicts (with what). Conflicts
   become decisions for the user (§2.3). A missing receipt is an obligation
   that escalates.
2. **Existing work in scope** — open branches, documents, contracts, open work
   items and recent decisions — is scanned by an agent for places the
   principle applies. Findings become fix tasks or decisions; the scan's
   coverage is recorded ("checked these 14 items; 2 findings").
3. **Future sessions in scope** get the principle in their context, selected by
   scope and relevance, not everything always loaded.

**Change over time.** A principle can be refined (new version, with the reason),
superseded or retired. Two principles that conflict are flagged to the user.

### 2.3 Decisions: the agent's choices become visible

A **decision** records a consequential choice an agent made or proposes:

| Field | Meaning |
|---|---|
| question, choice, alternatives | what was decided and what else was considered |
| rationale | why |
| premises | the facts the choice depends on, each with **evidence** (file:line, a query, a run) or marked unverified |
| reversibility, blast radius | how hard to undo; how much depends on it |
| confidence | the agent's own estimate |
| principles consulted | which applied, and whether any conflict |

**Handling policy:**

| The choice | What happens |
|---|---|
| reversible, small blast radius, confident, premises verified, no principle conflicts | proceed and record; it appears in the digest (§2.5); the user can overrule |
| anything else | ask the user, with the evidence and a recommendation |
| premises unverified | verify first, or ask and say what is unverified |

The thresholds are editable settings per project. Overruling a decision is a
correction (§2.2) and proposes a principle. Over time, which kinds of decision
the user overrules shapes what is surfaced.

"What else did I miss?" becomes a query: decisions with unverified premises,
large blast radius, or similarity to decisions the user overturned before.

### 2.4 Intent: work items carry what done means

A work item may carry **intent**: goal, acceptance criteria, constraints (links
to principles), non-goals, and a **task graph** with dependencies. A bugfix
variant records current, expected and explicitly unchanged behaviour.

- Topologies schedule ready tasks in **waves**: independent tasks run in
  parallel across the fleet; dependent ones wait.
- Decisions and principles attach to the work item and its tasks.
- Acceptance criteria link to the checks that prove them; review (§2.6) checks
  them against evidence.

### 2.5 Attention: one inbox, ordered by value

The user's view is built from the objects, not transcripts:

1. decisions needing the user;
2. principles to confirm, and recall and review results;
3. obligations stuck past their limit;
4. a digest of recorded decisions and leads ("what you might have missed").

Each item links to its evidence. Reading a transcript becomes optional.

### 2.6 Review: are the principles upheld?

Recording a principle is not the same as following it. Review checks
conformance at four points, each producing findings with evidence:

1. **Before proposing (self-check).** An agent checks a design or plan against
   the principles in scope and lists any it bends, with the reason. Cheap; it
   catches most issues before the user sees them, but it is not independent.
2. **At integration (independent review).** Before a change lands, a reviewer
   with its own context — a different session, and preferably a different
   model from the author — checks the diff, the decisions made for it and its
   acceptance criteria against the principles in scope. Deterministic check
   forms (verifiers, tests) run first; the reviewer covers the rest.
   - Each principle gets a verdict: upheld, not applicable, or violated (with
     evidence). A violation of a blocking principle stops the change unless the
     user grants a recorded exception; advisory ones are reported.
   - The reviewer's guidance comes from the principles as they stood at the
     base of the change, so a change cannot weaken the rules it is reviewed by.
   - The review is an obligation: a change cannot land without its receipt.
3. **Periodic audit (drift).** On a schedule, an agent sweeps the project's
   current state — code, docs, contracts, open work — against active
   principles, because conformance decays as other changes land. Findings
   become fix tasks; coverage is recorded.
4. **Review of the principles themselves.** The same schedule looks at the
   principles: never triggered, often excepted, conflicting, or contradicted by
   recent user decisions. These go to the user as refine, supersede or retire
   proposals.

Feedback closes the loop: a false positive refines the principle's
applicability; a miss found later (by the user or an audit) is itself a
correction that strengthens the principle and adds a check form where one is
possible. Stable, mechanically decidable principles move from reviewer
judgement into deterministic checks.

### 2.7 Flows: stable procedures run as code

A **flow** is a declarative sequence of steps with conditions, limits and typed
hand-offs, held in the project contract. Each step creates obligations; models
appear only in judgement steps. The first flow is the integration loop: push →
watch CI by exact commit → classify failures (new in this change, already on
the base, flaky, infrastructure) → hand new failures back → repeat until green
or a limit, then one notification. Integration review (§2.6) is a step in it.

Topologies remain for open-ended, judgement-heavy work.

### 2.8 Scorecard: the system measures itself

Metrics derived from the objects:
- obligation latency, escalations and losses;
- principle recurrence (the same correction given twice), receipts and recall
  coverage, review violations and exceptions;
- decision override rate and unverified premises;
- status nudges per week;
- time from push to green; build cycles per change.

The analyses that motivated this design are re-run monthly as the scorecard.
The throughput agent proposes changes from it. Measurement uses real work, not
provider-spending evaluations.

## 3. One correction, end to end

1. The user asks why a code path needs a special case; the agent replies
   "you're right, it isn't needed".
2. carbon6 proposes a principle: "one general mechanism; no path-specific
   special cases", scope: the project, blocking at review. The user confirms.
3. Recall: three active sessions send receipts — one applied it, one is not
   affected, one conflicts with its current design (a decision for the user).
   A scan of open branches finds two places it applies; they become fix tasks.
   Future sessions in the project get it in context.
4. A week later, an agent's design for a new component is self-checked against
   the principle before it reaches the user. At integration, the reviewer
   confirms the change upholds it.
5. The monthly audit finds one older module that still has a special case and
   opens a fix task. The scorecard shows the correction did not recur.

## 4. What exists already

| New | Built on |
|---|---|
| obligations | liveness wait obligations and incidents, notices, report delivery, `SendMessage` task ids, `wait_for`, journal-error re-delivery, status updates |
| principles | memory notes, the project contract's decisions ledger, the knowledge guardian, editable prompts |
| decisions | decision cards (options, recommendations, deadlines, default answers) |
| review | topology reviewer roles, line gates checked from evidence, watchers |
| intent | work items and their "done when", the batch board, topologies |
| flows | lines, stages and gates, `line_runs`, triggers |
| attention | the attention menu, notifications |
| scorecard | the throughput agent, Analytics |

## 5. Ground rules

- **Transcripts are logs, not state.** Nothing important lives only in a
  transcript.
- **Every object has an owner, a lifecycle and a receipt.** Silence is never
  success.
- **Deterministic where possible**; a model only for judgement, and its output
  is itself an object that can be checked.
- **Corrections flow outward** — to active sessions, existing work and future
  sessions — with proof, and **review checks they hold**.
- **Nothing project-specific in carbon6.** Principles, flows and intent are a
  project's data; carbon6 ships only schemas, generic starters and editable
  prompts.
- **The user stays in control.** Principles are proposed, never adopted
  silently; blocking violations need a recorded exception; recorded decisions
  can always be overruled.

## 6. Build order

1. **Obligations**: finish the receipt chain over existing delivery paths,
   detect accepted-but-not-started work, derive status from open obligations.
2. **Principles with recall**: detection of corrections, confirmation, receipts
   from active sessions, scans of existing work, scoped context for new
   sessions.
3. **Review**: self-check and integration review against principles, with
   verdicts and exceptions; then the periodic audit and principle review.
4. **Decisions**: recorded choices with verified premises; proceed-and-record
   for routine choices; the "what did I miss" query.
5. **Attention**: the inbox and digest over 1–4.
6. **Flows**: the integration loop first.
7. **Intent and waves.**
8. **Scorecard** throughout, starting with the metrics each step needs.

Tests follow docs/testing.md: deterministic, with mock models, injected clocks
and synthetic projects; no provider-spending evaluations.

## Implementation designs

- [Obligations](obligations.md): durable transitions, delivery and status.
- [Principles with recall](principles.md): correction, recall and review receipts.
- [Memory notes](memory.md): scoped index, retrieval, curation and promotion to principles.
