# Agents act like you

[Delegated authority](authority.md) lets a signed-in user's sessions perform scoped actions without the fallback approvals described below.

Status: decided with you (2026-11-04); being built.

You asked an agent to "create a new Work in the Acme Robustness Project and capture these as TODOs in that new Work". It couldn't. Session agents had narrow tools: the `work` tool reaches only the session's own work, `doc` edits documents, `records_*` reads and writes records. Creating work elsewhere, creating a project, or adding to-dos to another work item had no tool. You can do all of these from the UI, and Ask can do them through the operation catalog. Session agents should be able to as well.

## 1. The rule

An agent in a session can do what you can do in its realm, through the same operations, with your consent for what isn't its own:

| What | Agents |
|---|---|
| **Reading** anything in its realm (and what its realm's grants let it read) | free |
| **Making** something new: work, a project, a document, a to-do, a record, a collection, a series, a trigger, a decision, a memory note, a trail… including new things *inside* something that isn't its own (new work in your project, a to-do on your work item, a comment on your document) | free; recorded as made by the session |
| **Changing** something it made (it, its root session, side chats and subagents count as one), or its own work and project as before | free |
| **Changing** anything else (renaming your project, editing your work item, moving your session into other work) | your OK once per thing: an approval card "Let ‹session› change ‹thing›?". Allow lets this session change that thing from then on. Others still ask. |
| **Changing a session's place** (its execution folder, not its work or project membership) | your OK for each exact request, even for the asking session itself; no reusable permission |
| **Deleting** what it made | free |
| **Stopping a task or interrupting a turn** | only in a child or deeper descendant of the calling session, with every session in the chain in the same realm. No approval or writer grant extends this. |
| **Deleting** anything else, and every other destructive operation | your OK each time |
| **Administration**: sign-in and tokens, secrets, connections, workers, realms and grants, apps and packages, updates, settings, notifications, Google and Slack set-up | never. These are yours (or Ask's, with you there). Agents ask for a grant with `grant_request` as before. |
| **Answering approvals** (tool calls, workflow steps, approve decisions) | never, as for Ask (`assistant::yours_to_approve`) |

A thing an agent moves counts as the moved thing changing: bringing your existing work into its project needs your OK for that work item. Bringing in work it made doesn't.

For `sessions.tasks.stop`, use `{"id":"child-session","task":"job"}`. For `sessions.interrupt`, use `{"id":"child-session"}`. The gate follows `parent_id` from `id` to the caller. A shared root is not enough: the caller cannot target itself, an ancestor or a sibling. The task name never establishes ancestry. Both operations still require a connected worker.

## 2. How

- **One tool for everything**, `carbon6` (`Carbon6` for Claude-family models; on Claude Code it comes through the MCP bridge like the other carbon6 tools). With `find` (words) it lists matching operations with their inputs. With `op` and `input` it runs one, in the session's realm, as `session:<id>`. This is the same catalog and the same `assistant::execute` path Ask and the API use, so every operation the UI has is there, and a new operation is there too as soon as it's in the catalog.
- **The gate** (`crates/c6-head/src/agent_ops.rs`) decides each call:
  - every catalog operation is classified: read, make, change, delete or admin. A test fails when an operation is added without a class, like the catalog's parity test;
  - for change and delete it finds the thing from the operation's path parameters (`work:<id>`, `project:<id>`, `doc:<id>`, `record:<collection>:<id>`, `collection:<name>`, `series:<name>`, `trigger:<id>`, `memory:<id>`, `decision:<id>`, `trail:<id>`, `session:<id>`…) and who made it (`created_by`);
  - reusable consent is kept in `agent_writers (realm, thing, writer, granted_at)`; exact one-use approvals don't give the agent rights in this table.
- **Asking.** A change it may not make yet opens an approval card and returns at once: "asked the user (decision N); nothing changed". The tool doesn't wait for the answer; the session gets a notice when you answer. A destructive call on something not its own opens a card for that one call, and Allow runs it as asked.
- **The existing tools stay**, held to the same rule (they're shorter for the common cases). `work` and `doc` keep their own-work shortcuts. `api` (`Carbon6Api`) stays the reference for writing code against carbon6.
- **Document cleanup:** `doc` actions `archive` and `unarchive` use the existing once-per-document change permission. For a cleanup, use `archive_many` with explicit `ids` and a `reason`, or the catalog's `docs.archive_many` (`POST /api/v1/docs/archive`), rather than asking once per doc. Docs the session made need no approval. A list containing others' docs raises **one** existing approve decision, listing titles with links and any still-in-use reasons (open work/project references, outside writers, open comments). Approving runs exactly those frozen ids once, with no reusable grant; **Not now** changes nothing, including the agent's own docs in a mixed list. Gone/already archived docs are skipped and reported, and the asking session receives the archived/skipped result. A later list or a doc created later is not covered. Agents archiving a session never archive its docs implicitly; they use this separate operation when appropriate. See [Docs §9.1](docs.md#91-archive-clear-a-doc-away-without-breaking-its-links).
- **Changing place:** `sessions.place.change` (`POST /api/v1/sessions/{id}/placement`) is only for the asking session or its root in the same realm, and the placement backend still decides which sessions can move. Read `sessions.place.list` for the current placement sequence, then pass the target `id` and the request `body` under `input`, with that sequence as `expected_place_seq` in `body`. Optionally put `reason` alongside `id` and `body` (not inside `body`) to show why in the notified approval card's title: “‹session› asks to change place: ‹reason›”. The card shows the frozen request, including its source sequence. **Allow** consumes the approval and submits that request once; queuing the command is not confirmation. A stale source or unsafe session state can still cause refusal, and a retry needs a new approval. **Not now** or expiry after one hour does not submit a move. The result is saved on the decision: when a command was queued, its worker's completion or refusal is matched by command ID. The notice goes to the requesting session (not necessarily the session that moved), through the durable queue, even across a head restart. An unavailable requester may not receive it; the card retains the result. This does not authorize cross-worker moves.
- **Waiting for idle:** If the agent asks to move itself while running, approval waits for idle across head restarts (30 minutes by default). The original placement sequence and request are checked again. New user input or another approval for that session supersedes the move; archiving cancels it. See [session placement](gradual-sessions.md).
- **Where it came from.** What an agent makes shows the session that made it (a link from the work item, project or to-do to the session).
- **Guidance** is in the editable base prompt (`base`), not in code: use `carbon6` for anything in carbon6 the narrow tools don't cover. Its find results carry each operation's own description.

## 3. Audit

Catalog areas and what agents get (R read, W write, D destructive, S shows a secret):

| Area | Operations | Agents |
|---|---|---|
| work | `work.*` (18) | all but `work.settings.put`. Own work free; others' by the rule. `work.add`, `work.todos.add` free. |
| projects | `projects.*` (18) | all. `projects.add`, `projects.work` (new work) free; `projects.edit`/`phases`/`detach`/`merge` by the rule; `projects.work` with an existing work id needs that work's OK. |
| docs | `docs.*`, `decks.*` (32) | all but `docs.settings.put`, `decks.themes.put`, `docs.google_connect`/`google_remove`. `docs.to_google` (D) and exports by the rule. Today's `doc` permissions (work's and project's documents free, Settings → Docs) carry over. |
| collections | `collections.*`, `records.*` (12) | all; a collection's records belong to who made the collection unless the record says otherwise. |
| series | `series.*` (7) | all. |
| decisions | `decisions.*`, `attention.*` (9) | `decisions.add`, reads, `edit` of its own. Never `answer` on an approve decision. |
| automation | `triggers.*`, `templates.*`, `workflows.*` (14) | reads, `templates.run`/`workflows.run` (as `template_start` today), `triggers.create` free, others' triggers by the rule. Never `workflows.steps.decide`, `triggers.rotate` (S). |
| knowledge | `memories.*`, `claims.*`, `things.*`, `memex.*` (26) | all but `settings.memex.put`, `memex.upload`/`scan`. Your memory notes by the rule. |
| sessions | `sessions.*` (47+) | reads; housekeeping of its own family (title, labels, mark). Others' sessions by the rule. `sessions.create`/`send`/`side_chat` keep going through `task`, `template_start` and `message_session`, which have their own limits. Never `sessions.approvals.decide`. |
| views | `views.*` (3) | all. |
| apps | `apps.operations.call` | as `app_call` today. Install, upgrade, remove, packages and installs: admin. |
| explorer, usage, hosts | reads (11) | free. |
| fleet | `workers.*` (16) | reads of the session's own worker (files, git). Enroll, revoke, labels, realms, terminals: admin. |
| account, connections, settings, notifications, system, mail, chat, assistant | (75) | admin, except reads that show no secret (`realms.list`, `system.version`, `connections.list`, `connections.quotas`). |

## 4. Steps

1. **The gate and the tool.** `agent_ops.rs` (classes, things, owners, `agent_writers` with `doc_writers` moved in), the fabric method `session.op`, the `carbon6` tool in c6-tools and through the MCP bridge, approval cards and the notice on your answer. The test that every operation has a class.
2. **The narrow tools on the same gate.** `work` gains `create` (title, done when, project) and takes a work id for `todo`/`attach`/`get`. `doc` uses `agent_writers`. Records go through the gate.
3. **Where it came from** on work, projects and to-dos, and the base prompt's guidance.
4. **Seen working.** On a scratch head, with a real model: "create a new Work in the ‹project› and capture these as to-dos" makes the work with its to-dos in one turn; renaming your project asks once; deleting your work item asks every time.

## 5. As built

1. **The gate and the tool** (`crates/c6-head/src/agent_ops.rs`). `class` sorts every catalog operation: `NEVER` (approvals and answers, your attention such as `*.seen`, view and behaviour settings, Google connect, memex upload, scan and merge, starting or steering sessions, app installs) and every write named `settings.*` or `*.settings.*`; the areas account, assistant, notifications, settings, connections and fleet (mail, calendar, chat and photos as in 5) (with a few harmless reads: `connections.list`, `connections.quotas`, `connections.models`, `workers.list`, `commands.list`); `system` reads only; `MAKE` for the makes; the rest by effect. `projects.work` without a `work` id is a make. A test fails when a change or delete names nothing to own (`every_change_names_what_it_acts_on`).
   - **Who made it.** Agents' calls run with the task-local `agent_ops::ACTOR` (`session:<root>`); `docs::by_of`, the API's `writer` and the work, project and memory modules' former `"you"` write as it, so `created_by` names the session.
   - **Family.** The writer is the root session; side chats and subagents share its rights.
   - **Consent.** `agent_writers` (migration 0062) in the head's database. Documents keep `doc_writers` and their own rules (`docs::session::may_write`, which now also counts `agent_writers`), rather than moving their rows: `doc_writers` lives in each realm's knowledge database.
   - **Asking.** A change opens one card per thing (`agentop:<realm>:<root>/<things>`); Allow grants it, and the session gets a message saying so. A delete opens a card per call (`agentop:<realm>:<uuid>`) holding the operation and input; Allow runs it as the session and the message carries the result.
   - **Realms.** A call naming another realm is refused; memex operations run in the session's realm as the session.
   - **The tool** is `carbon6` / `Carbon6` (with find, op, input, describe), in Claude Code's up-front set. Its guidance is the editable prompt `session.carbon6`, added to the system prompt (carbon6's loop and Claude Code's) when the session has the tool.
2. **The work tool.** `create` (title, done_when, project by name or id, open projects of the realm, close matches refused with the choices) and, with `work: <id>`, get, todo, todo_done, attach and edit on another work item, all through the gate. **Not done:** the records tools keep collections' own rules (app instances' approved reads, grants, schemas): putting them behind the gate would stop an app's sessions writing their own app's records. The `carbon6` tool applies the gate to `records.*`.
3. **Where it came from.** Work items and projects carry `made_by` (the session in `created_by`); their pages say "Made by an agent: its session". A to-do an agent added says "by an agent", linking to the session, and starts from that session's worker and folder (`origin`).
4. **Seen working** (2026-11-04, scratch head, local qwen3.6 27b, generic profile). Your words, "let's create a new Work in the Acme Robustness Project and capture these as TODOs in that new Work" with three bullets, made the work item "Client retry hardening" in the project with the three to-dos in one turn (find, projects.list, describe projects.work, projects.work, three work.todos.add); its page says an agent made it. "Rename the Acme Robustness project to Acme Hardening" asked once (decision 1), the session said it waits; Allow sent it the message, it called again and the project was renamed. Removing your to-do from your "Release checklist" asked (decision 2) and Allow removed it, with no further call. Two fixes from watching: a call missing its path parameters now says which (`id`), and a per-call card's title says what the operation does ("…: takes a to-do off a piece of work?"), not "delete".
   - **Seen, fixed after (5):** `find` ranked by word overlap, so the model searched four times before finding `work.todos.remove`.
5. **Find and your accounts** (2026-11-04).
   - **Find in your words.** The catalog's word matching (`catalog::words`, shared with Ask) keeps "to-do" as one word (it used to drop every word of two letters, so "remove a to-do" matched on "remove" alone), makes plurals singular, drops filler words, and treats words for the same action or thing as one (remove/delete/drop, add/create/make, rename/edit/update, tick/done, email/mail, Slack/chat, meeting/calendar). `catalog::ranked` counts a word in an operation's name twice what it counts in its summary, and gives ties to the plainer name. The agent's `find` leaves out operations it may not use, so they don't crowd out the ones it can. A test checks everyday phrasings (`find_understands_everyday_words`).
   - **Your mail, calendar, chat and photos** follow the session's knowledge scope, as the memex tools do: an operation on them needs the scope (Settings → Memex, scopes by label; an app's session, what its install approved) to include email, event, chat or photo, and every knowledge call the tool makes runs within that scope (`memex::SCOPE`), so a search sees only the kinds the session may. In your name outside carbon6 is a new class, `Outside`, asked each time with Allow doing it: sending mail or a request's reply, creating or answering an invitation, posting, editing, deleting or reacting in Slack (these follow Settings → Memex "sending needs your approval", as the memex tools' built-in policy does), and changing your mailbox, calendar events or contacts. Drafts, requests' and triage's state are makes. Connecting Google and Slack, choosing calendars, and what you've read or saved stay yours.
