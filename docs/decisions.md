# Decision cards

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

Only a root session's `decision_request` creates a user-facing card. A child's
request sends a message to its immediate parent instead. The parent replies
with `send_message`. If the question needs the user, the parent can ask in
turn. In a nested tree, each parent passes the answer back to its child.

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
7. **Details:** collapsed Markdown containing evidence, identifiers and logs.

The `decision_request` contract requires question, situation, impact,
recommendation and each offered option's does/pros/cons for agent-raised choose
and question cards. Missing fields are listed in the error.
Do not hide a material consequence in details: it belongs in impact or an option.

Cards show what the agent wrote. Agent question guidance is editable as
`decision.guidance` and is included only for sessions with `decision_request`.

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

The inactivity threshold defaults to seven days. Cards with a deadline and specialized approvals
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
answers, stale and superseded closures, and later reversal.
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

These measurements can inform proposals to edit the editable
decision guidance through the existing settings-proposal path. Measurements do
not authorize automatic prompt, routing, policy or memory changes.

## Simplest alternative

Plain prompt guidance can improve wording but cannot enforce required fields,
preserve bound actions across revisions, distinguish closing from answering, or
keep housekeeping out of notification counts. The implementation reuses the
decision store, context metadata, accepted actions and editable prompt registry
rather than introducing another approval system. Versioned editable prompts
retain one canonical copy; Usage, Activity and card metadata retain provenance;
the existing proposal path allows measured improvements with human acceptance.

See also [OS decisions](os.md#42-decisions), [watchers](watchers.md#7-standing-quality-directives)
and [card discussions](card-chat.md).
