# Decision cards

See [delegated authority](authority.md) for parent-first routing, escalation and reopening an agent's answer.

Decision cards separate a user's **ruling** from clearing an obsolete request.
Old cards without structured presentation remain readable and keep their existing
actions. The action-bearing option labels and application context are authoritative;
clarifying wording must never replace them.

Incognito decisions and tool approvals are live only. The user can answer them
in the console while the session and its worker connection are available.
Answering, withdrawing, erasing the session, or losing the connection leaves
no card history. An incognito card cannot start a follow-up session or keep a
discussion. An elapsed deadline closes it without taking a default answer.
External notifications contain only a generic prompt to check the console,
without a case, input, session title, or actionable link.

## Questions from subagents

A decision raised by a subagent, including a subagent of a subagent, is also
answerable in the root conversation's waiting area. It uses the same structured
card, labelled **from subagent** with the raising session's title and a link to
its thread at the recorded event. There is only one decision: answering in the
root, the child's thread or Decisions settles the same card and delivers the
answer to the raising agent, not the root agent.

Attention and Decisions group these requests under the root conversation's
title and link. Notifications open the root's card; any notification answer
action still addresses the original decision. Withdrawal, supersession, closure
and answers remove the open card from the root's waiting area on refresh.
Side chats remain independent; only subagent delegation edges are followed,
within the same realm.

Opening a new request also queues one quiet observation for the root agent:
“subagent <title> is waiting on the user: <question>”. It follows the existing
quiet-progress rules: it is available at a natural turn, does not itself start
a turn, and may be coalesced with later progress from that child. Refreshing the
same card does not queue it again. Answering or closing it adds no root notice;
the raising agent receives answers through the existing delivery flow.

## A readable question

New agent questions carry a structured presentation, in this order:

1. **Question:** one plain-language line, ideally at most 140 characters.
2. **Situation:** a short explanation, ideally at most 600 characters.
3. **Impact:** what happens without a decision and what is blocked.
4. **Options:** the exact answer label, what it does, pros, cons, reversibility
   (yes, no or partly, with a note), and cost. Unknown costs should be stated as
   unknown rather than invented.
5. **Recommendation:** an existing option label, why, and low/medium/high
   confidence. This is advice, not authorization.
6. **Default if unanswered:** an explicit default and deadline, if one exists.
7. **Details:** collapsed Markdown containing evidence, identifiers, logs and
   the original question when clarity rewriting was used.

The `decision_request` contract requires question, situation, impact,
recommendation and each offered option's does/pros/cons for agent-raised choose
and question cards. Missing fields are listed in the error. Soft length and
identifier checks move technical material into details rather than discarding it.
Do not hide a material consequence in details: it belongs in impact or an option.

The head may make one clarity call for a dense incoming question when a
`task:decision` model route is configured. The call uses the editable
`decision.rewrite` prompt and can be disabled in Settings → Decision clarity.
There is no fallback model route. Agent question guidance is also editable as
`decision.guidance` and is included only for sessions with `decision_request`.
A rewritten card is visibly marked; the original is retained verbatim.
The rewrite must preserve option labels and bound actions exactly. Failed or
unsafe rewrites must not silently change the question's authority. Usage and
Activity retain the call, like other head model calls.

### One-time upgrade backfill and later retries

Before serving new sessions after upgrade, the head enrolls the already-open
cards in a fixed cohort. It processes that cohort once in background batches,
with a durable marker per card and a durable total model-call reservation count
per realm. A restart resumes unfinished cards; completed cards are not enrolled
again. Settings can disable the pass. A crash or timeout after reserving a call
still consumes the reservation, so retries cannot exceed the cap.
An attempt that provably never dispatched is refunded. If a card is edited
while its rewrite is in flight, the newer revision wins and the migration is
deferred to a later retry; any dispatched call still counts toward the cap.

Open watcher memory, scope and policy suggestions get deterministic
recommendations without a model call. Historical option labels and bound actions
stay byte-for-byte intact; presentation descriptions clarify what each choice
actually does. Every visible edit is a card revision whose history retains the
original presentation and options. Already-answered or closed
cards are never changed. Explicit references to an older question from the same
session are proposed as replacement pairs in Review; no card is closed.

An open choose or question card in the upgrade cohort that skipped a clarity
rewrite because no `task:decision` model was routed can be reconsidered when a
route is available. Cards raised after enrollment are not eligible for this
retry, even if they have no route when raised.
The open Decisions list offers **Rewrite N open cards** for the next eligible
batch. Configuring a route or visiting the page does not start a rewrite. A
browser user must start each retry batch, and the realm's batch size and
model-call limit bound the retry. These limits are separate from the optional
clarity pass when a new card is raised. A clarity retry rewrites wording only:
it does not answer, approve, or close a card, or change its answer options and
bound actions. Open **Card revisions** on a card to compare wording and structured
presentation alongside the unchanged answer contract.

In Settings → Decision clarity, each realm can allow or disable upgrade backfill
and on-demand retries (allowed by default), set the batch size (default 10 cards), and set
the backfill model-call limit (default 50 calls). `GET /api/v1/decisions/backfill`
reports availability, pending cards, call usage, and running status;
`POST /api/v1/decisions/backfill` starts a bounded batch and requires browser-user
origin. Use `GET` or `PUT /api/v1/settings/decision-backfill` to read or edit the
backfill and stale-request settings. Activity shows the latest pass, including
cards checked and errors; its Model calls section shows any clarity calls.

## Blocking versus Review

Agent questions and requests on which an agent waits come first. They link to
their source session and, where recorded, the event at which the question was
asked. A session's current state is distinct from the card's age: a question can
remain open while its agent continues working.

Watcher memory, scope, policy and routing suggestions belong in **Review**.
They have a recommendation but do not notify or increase the waiting-on-you
badge. Review offers per-item overrides and **Apply all recommended**. Applying
a batch uses the same accepted-action paths as individual answers; it is not a
separate way to bypass permissions or turn explanatory text into an action.
If a card changes after it was displayed, the batch is rejected before any of
its actions run. Refresh the list and review the changed recommendation before retrying.
Individual UI answers also carry a revision guard. Bulk actions are preflighted
together but use existing callbacks, not a cross-card transaction. Rows with a
changed selection are excluded from **Apply all recommended** until applied
separately.

**Do what you recommend** selects the exact recommended option. **Ask a
question** opens the existing Discuss thread. Discussion explains a proposal;
it does not authorize it. A ruling delivered to the raising agent identifies the
exact option and says that it is the user's ruling. API-token or internal
answers are attributed separately, never described as verified user rulings.

## Closing is not answering

A new agent question may name `supersedes: [ids]`. Only its own open questions
may be superseded this way, and old and new cards retain reciprocal links.
The raising agent, or the parent of a raising subagent, may withdraw a request
with a reason. These are lifecycle operations, not substitute answer options.

When a newer open request explicitly refers to an older open request from the
same session as a possible replacement, Review can show the two cards with a
reason and links to compare them. These suggestions do not close either card,
choose an answer, or participate in **Apply all recommended**.

Re-raising an existing grouped structured card increments its count and activity
time but preserves its complete case and bound actions. Changed wording and new
evidence must not be spliced onto an old recommendation: raise a replacement
with `supersedes` instead. A Discuss exchange also counts as activity.

Review can offer stale requests for bulk closure: the raising session ended or
was archived, referenced work closed, or the request had no activity for the
configured age. Staleness is a suggestion to clear a card, not evidence that the
user agreed. Closing emits **closed without an answer: reason**, never a ruling
or an accepted-action callback. Superseded and stale closure reasons remain
inspectable.

The inactivity threshold defaults to seven days and is editable per realm in
Settings → Decision clarity. Cards with a deadline and specialized approvals
are excluded: clearing those could strand their bound operation. Session
archival and work closure are rechecked when applying a recommendation or
requesting stale closure.

## Honest actions

New options must say what selecting them actually does. Memory and standards use
their existing human-accepted write paths. If policy or routing changes cannot
be applied from the card, the label must say **Agree (I'll change it in
Settings)** and the description must link to Settings. Recording agreement is
not the same as changing a policy. The same rule applies to deterministic
watcher recommendations: do not preselect an action that pretends to apply an
unimplemented edit. Existing cards keep their original action-bearing labels;
backfill clarifies the effect in their presentation rather than relabeling them.

## Measurement and improvements

Decision measurements distinguish time to answer, individual versus Review
answers, stale and superseded closures, clarity rewriting and later reversal.
Closure does not count as an answer. The Decisions page exposes a small summary;
the stats operation provides the same evidence to proposal machinery.
Reopening a previously answered card and submitting a different ruling as the
browser user records a reversal. For a free-text-only card, use the exact answer
note `I reverse this decision` or `I changed my mind`. This records the changed
ruling; it does not automatically undo earlier effects.
Repeating an answer or answering with a token does not record a reversal. Closed
Discuss threads remain read-only; there is not yet a dedicated UI reopen control.

`GET /api/v1/decisions/stats` is scoped to the caller's current realm. Review
batch application uses `POST /api/v1/decisions/review-recommended` with IDs and
an `expected_updated_at` map; bulk stale closure uses
`POST /api/v1/decisions/close-stale` with IDs. The two writes require browser-user
origin.

These measurements can inform proposals to edit `decision.rewrite` or editable
decision guidance through the existing settings-proposal path. Measurements do
not authorize automatic prompt, routing, policy or memory changes.

## Simplest alternative

Plain prompt guidance can improve wording but cannot enforce required fields,
preserve bound actions across rewrites, distinguish closing from answering, or
keep housekeeping out of notification counts. The implementation reuses the
decision store, context metadata, accepted actions and editable prompt registry
rather than introducing another approval system. Versioned editable prompts
retain one canonical copy; Usage, Activity and card metadata retain provenance;
the existing proposal path allows measured improvements with human acceptance.

See also [OS decisions](os.md#42-decisions), [watchers](watchers.md#7-standing-quality-directives)
and [card discussions](card-chat.md).
