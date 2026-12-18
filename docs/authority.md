# Delegated authority

When you start a retained conversation or Ask while signed in, the head grants it authority by default. Its same-realm children inherit that grant, including remote tasks and template runs. The head follows stored parent links, not labels or claims in messages.

Automation, intake, API tokens, unsigned requests and incognito sessions get no default. Incognito sessions cannot hold grants. The shared `commons` realm gets no default. This version has no other realm membership model.

## One-time upgrade

On upgrade, the head checks unarchived, persistent roots predating the authority migration. It never replaces grant history (including revocations), or grants in disabled realms or `commons`. Incognito sessions are memory-only. Linked, automated, watcher, intake and scan starts are excluded. Labels can exclude a session but never prove a user start.

The head requires sign-in to be enabled and a retained Create command immediately followed by a head-marked human opening input, before any session events. The input ID must predate the Create ID, as it does for opening prompts. Historical human markers do not record whether sign-in was optional at the time. Missing or ambiguous evidence, including sessions started without a prompt, is skipped. Review skipped sessions manually using the controls below.

Each grant covers all ordinary areas and descendants and records `grant.backfill` in the audit. One notification summarizes the upgrade across realms; **Authority** retains the realm's totals and skip reasons. The completion marker commits with the grants, so restarting or re-enabling authority will not repeat the pass.

## Controls

Use **Acts with your authority** in the session menu to grant or revoke. **Authority** lists grant history and recent actions. Turning off the default affects future starts. Turning off a realm suspends authority there, including existing grants. Turning it back on restores still-valid grants.

The nearest applicable grant wins. Revocation, expiry or a narrower grant blocks fallback to wider inherited rights. A separately granted child is independent. Revoking does not undo an action already dispatched. Audit entries record authorization before dispatch, not proof of success.

The signed-in user can call `authority.grants.list`, `authority.grants.grant`, `authority.grants.revoke` and `authority.audit.list`. Grant and revoke take `session_id`. A grant also accepts `includes_descendants` (default true), `expires_at` (epoch milliseconds) and `scopes` (`"all"` or a nonempty array of area names).

Areas are `push`, `placement`, `decisions`, `projects` (contracts and principles), `work` (work and project edits), `settings`, `topologies`, `connections` and `tasks`. Only listed operations qualify. Secrets, irreversible erasure and grant management stay with you. Settings and connection changes are restricted to non-secret operations. Authority is not an OS sandbox or a way to cross realms.

## Decisions and messages

Ordinary child questions go to the nearest authorized ancestor first. It can answer with `decision_answer` or return the card to you with `decision_escalate` and a reason. If it loses authority or misses the response window (15 minutes by default), the head returns the card to you. Without an eligible ancestor, or for protected approvals and forms, you get the card directly. Reopening a delegated answer lets you give a new ruling; it cannot reverse external effects.

Task and SendMessage labels tell the child which grant the parent held at dispatch. They do not change human provenance or authorize a later operation. The head checks the current grant on each call.

Only ordinary `session:` questions, choices, confirmations and follow-ups without form fields use ancestor routing. A child's ordinary question about a push or folder choice qualifies; it is not a backend push/placement approval. Tool-call approvals (`approval:`), operation and placement approvals (`agentop:`), cross-realm grants (`grant:`), workflow approvals (`workflow:`), structured provider questions (`question:`), secret/provide cards and task cards do not use that route. Registered project contract/principle proposals have a separate, audited project-authority acceptance path; arbitrary cards cannot impersonate those proposals.

Read-only principle scan sessions receive no default grant or authority ancestry, cannot be explicitly granted authority, and remain ineligible even if an old grant row exists. Audit admission rechecks the nearest applicable grant atomically, so a revoked, shadowed or detached inherited grant cannot be recorded as current authority.
