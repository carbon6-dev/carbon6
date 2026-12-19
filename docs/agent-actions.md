# Agents act like you

Session agents use the `carbon6` catalog to work with the same realm objects you see in the UI.

## 1. The rule

A session's trust comes from **who started its root**. Descendants inherit that trust. A message from a user or another agent does not change how the tree started.

| Operation in this realm | Trusted tree | Untrusted tree |
|---|---|---|
| Create, or change/delete something the tree made | Allowed | Allowed |
| Change/delete something made by someone else | Allowed | Ask you for each operation |
| Administer carbon6, change realm grants or approve its own requests | Never | Never |
| Stop or interrupt a session | Descendants only | Descendants only |

A signed-in browser or a personal (root) API token starts a trusted tree. A realm-scoped token, incoming mail or chat, triggers, watchers and unknown origins do not. Subagents and side chats use the same root at any depth. Private trees keep their origin only in memory. Trust doesn't extend a realm's access to another realm. Allowing a rename doesn't authorize the next rename or a later deletion.

For saved top-level sessions from before start tracking, the head assumes you started the session unless it finds evidence otherwise (such as an automation run, watcher, assistant, app instance, incoming message or private start). This one-time check excludes commons and doesn't relax the rule for new sessions.

If the head missed a session you started, choose **Started by me** in the session list's row menu and confirm. This permanently trusts that session and its descendants for routine operations. Only a signed-in browser can do this, never an agent or API token. Administration stays yours.

For `sessions.tasks.stop`, use `{"id":"child-session","task":"job"}`. For `sessions.interrupt`, use `{"id":"child-session"}`. The gate follows `parent_id` from `id` to the caller. A shared root is not enough: the caller cannot target itself, an ancestor or a sibling. The task name never establishes ancestry. Both operations still require a connected worker.

The head's assistant in root retains its explicit console handoff: starting or messaging a session in another realm requires the user's approval of the exact destination and input each time. That exception is root-only, never applies to administration or answering approval cards, and does not make the resulting input human-origin. A realm's assistant uses the same dedicated start/message tools as other agents.

## 2. How

- **One tool for everything**, `carbon6` (`Carbon6` for Claude-family models; on Claude Code it comes through the MCP bridge like the other carbon6 tools). With `find` (words) it lists matching operations with their inputs. With `op` and `input` it runs one, in the session's realm, as `session:<id>`. This is the same catalog and the same `assistant::execute` path Ask and the API use, so every operation the UI has is there, and a new operation is there too as soon as it's in the catalog.
- **The gate** (`crates/c6-head/src/agent_ops.rs`) decides each call:
  - every catalog operation is classified: read, make, change, delete or admin. A test fails when an operation is added without a class, like the catalog's parity test;
  - for changes and deletions in an untrusted tree, the gate checks ownership. If approval is needed, nothing changes until you allow that request.
- **The existing tools stay**, held to the same rule (they're shorter for the common cases). `work` and `doc` keep their own-work shortcuts. `api` (`Carbon6Api`) stays the reference for writing code against carbon6.
- **Document cleanup:** use `docs.archive_many` with explicit `ids` and a `reason`. If approval is needed, it covers only that list.
- **Changing place:** read `sessions.place.list`, then submit `sessions.place.change` with `expected_place_seq` and the target. A submitted move still has to pass placement and worker checks. Wait for the result before relying on the new location.
- **Where it came from.** What an agent makes shows the session that made it (a link from the work item, project or to-do to the session).
- **Guidance** is in the editable base prompt (`base`), not in code: use `carbon6` for anything in carbon6 the narrow tools don't cover. Its find results carry each operation's own description.

## 3. Catalog

Catalog areas and what agents get (R read, W write, D destructive, S shows a secret):

| Area | Operations | Agents |
|---|---|---|
| work | `work.*` (18) | all but `work.settings.put`. Own work free; others' by the rule. `work.add`, `work.todos.add` free. |
| projects | `projects.*` (18) | all. `projects.add`, `projects.work` (new work) free; `projects.edit`/`phases`/`detach`/`merge` by the rule; `projects.work` with an existing work id needs that work's OK. |
| docs | `docs.*`, `decks.*` | all but `decks.themes.put`, `docs.google_connect`/`google_remove`. Edits, archives and exports follow the same rule. |
| collections | `collections.*`, `records.*` (12) | all; a collection's records belong to who made the collection unless the record says otherwise. |
| series | `series.*` (7) | all. |
| decisions | `decisions.*`, `attention.*` (9) | `decisions.add`, reads, `edit` of its own. Never `answer` on an approve decision. |
| automation | `triggers.*`, `templates.*` | reads, `templates.run` (as `template_start` today), `triggers.create` free, others' triggers by the rule. Never `triggers.rotate` (S). |
| knowledge | `memories.*`, `claims.*`, `things.*`, `memex.*` (26) | all but `settings.memex.put`, `memex.upload`/`scan`. Your memory notes by the rule. |
| sessions | `sessions.*` (47+) | reads; housekeeping of its own family (title, labels, mark). Others' sessions by the rule. `sessions.create`/`send`/`side_chat` keep going through `task`, `template_start` and `message_session`, which have their own limits. Never `sessions.approvals.decide`. |
| views | `views.*` (3) | all. |
| apps | `apps.operations.call` | as `app_call` today. Install, upgrade, remove, packages and installs: admin. |
| explorer, usage, hosts | reads (11) | free. |
| fleet | `workers.*` (16) | reads of the session's own worker (files, git). Enroll, revoke, labels, realms, terminals: admin. |
| account, connections, settings, notifications, system, mail, chat, assistant | (75) | admin, except reads that show no secret (`realms.list`, `system.version`, `connections.list`, `connections.quotas`). |
## 4. Implementation notes

1. **Who made it.** Agents' calls run with the task-local `agent_ops::ACTOR` (`session:<root>`); `docs::by_of`, the API's `writer` and the work, project and memory modules' former `"you"` write as it, so `created_by` names the session.
   - **Family.** The writer is the root session; side chats and subagents share its rights.
   - **Realms.** A call naming another realm is refused; memex operations run in the session's realm as the session.
   - **The tool** is `carbon6` / `Carbon6` (with find, op, input, describe), in Claude Code's up-front set. Its guidance is the editable prompt `session.carbon6`, added to the system prompt (carbon6's loop and Claude Code's) when the session has the tool.
2. **The work tool.** `create` (title, done_when, project by name or id, open projects of the realm, close matches refused with the choices) and, with `work: <id>`, get, todo, todo_done, attach and edit on another work item, all through the gate. **Not done:** the records tools keep collections' own rules (app instances' approved reads, grants, schemas): putting them behind the gate would stop an app's sessions writing their own app's records. The `carbon6` tool applies the gate to `records.*`.
3. **Where it came from.** Work items and projects carry `made_by` (the session in `created_by`); their pages say "Made by an agent: its session". A to-do an agent added says "by an agent", linking to the session, and starts from that session's worker and folder (`origin`).
   - **Find in your words.** The catalog's word matching (`catalog::words`, shared with Ask) keeps "to-do" as one word (it used to drop every word of two letters, so "remove a to-do" matched on "remove" alone), makes plurals singular, drops filler words, and treats words for the same action or thing as one (remove/delete/drop, add/create/make, rename/edit/update, tick/done, email/mail, Slack/chat, meeting/calendar). `catalog::ranked` counts a word in an operation's name twice what it counts in its summary, and gives ties to the plainer name. The agent's `find` leaves out operations it may not use, so they don't crowd out the ones it can. A test checks everyday phrasings (`find_understands_everyday_words`).
   - **Your mail, calendar, chat and photos** follow the session's knowledge scope, as the memex tools do: an operation on them needs the scope (Settings → Memex, scopes by label; an app's session, what its install approved) to include email, event, chat or photo, and every knowledge call the tool makes runs within that scope (`memex::SCOPE`), so a search sees only the kinds the session may. In your name outside carbon6 is a new class, `Outside`, asked each time with Allow doing it: sending mail or a request's reply, creating or answering an invitation, posting, editing, deleting or reacting in Slack (these follow Settings → Memex "sending needs your approval", as the memex tools' built-in policy does), and changing your mailbox, calendar events or contacts. Drafts, requests' and triage's state are makes. Connecting Google and Slack, choosing calendars, and what you've read or saved stay yours.
