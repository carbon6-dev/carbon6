# Carbon6 product ledger

States (closed set): Requested, Proposed, Decided, Building, Built, Check, Deferred, Paused, Rejected, Retired.
Built means the scope named here is on `main`, not necessarily released. The linked designs record details and exceptions.
Record user decisions here; memory notes can point to an ID. A change that alters a row's state edits `docs/ledger.md` in the same commit.

## Current work

| ID | State | Scope | Design |
|---|---|---|---|
| LEDGER | Built | M0: Keep one versioned index of product work and decisions. | [§7][design] |
| FAILURE | Built | M1: Classify tool effects, journal dispatch and share structured failures across turns and tasks. | [§5][design] |
| SHELL | Built | M2: Background long commands, limit foreground waits and report progress and elapsed time. | [§1][design] |
| INSPECT | Built | M3: Record model requests at the adapter boundary and compare their context and cache use. | [§3][design] |
| CLAUDE-MODEL | Built | M4 (not yet qualified against the real `claude` binary): Offer the qualified Claude CLI as an opt-in model under carbon6's loop and transcript. | [Adapter][design] |
| PROMPT-PIN | Built | M5: Pin prompt bytes, send changes as notes and let side chats reuse the parent prefix. | [§2][design] |
| RECOVERY | Built | M6: Resume only when tool effects are known and stop repeated restart loops. | [§5][design] |
| AUTO-LIMITS | Built | M7: Queue excess automatic turns and bound delegation across each session tree. | [§6][design] |
| HISTORY-INDEX | Built | M8: Read indexed transcript windows, bound browser state and rewind into a successor session. | [§4][design] |
| ACTIVITY | Built | Inspect recent model calls and other head activity in the console. | [Activity](activity.md) |
| ACTIONS | Built | Apply realm and root-session trust rules to catalog operations. | [Agent actions](agent-actions.md) |
| ANALYTICS | Built | Measure usage and outcomes from carbon6's own logs. | [Analytics](analytics.md) |
| APPS | Built | Install app instances with owned data and immutable package code. | [Apps §18](apps.md) |
| ASK | Built | Start everyday conversations with scoped references to other items. | [Ask](ask.md) |
| ASSISTANT | Built | Expose head operations through a catalog the assistant can search and call. | [Assistant](assistant.md) |
| BACKGROUND | Built | Deliver task completions and messages to running or idle sessions across workers. | [Background](background.md) |
| TYPING | Built | Distinguish live background work from a session composing a reply. | [Background indicators](background-work.md) |
| BACKUPS | Built | Send encrypted incremental copies to folders or S3 and test point-in-time restores. | [Backups](backups.md) |
| BATCH | Built | Start compatible task cards or to-dos together in one session. | [Batch starts](batch-starts.md) |
| BRIEF | Built | Triage mail and chat into requests with sources and due dates. | [Brief](brief.md) |
| BRIDGE | Built | Connect to an existing Chrome instance through a separate prototype. | [Browser bridge](browser-bridge.md) |
| CAPTURE | Built | Capture follow-ups and next steps without interrupting the current turn. | [Capture](capture.md) |
| CARD-CHAT | Built | Discuss and revise a question inside its decision card. | [Card discussions](card-chat.md) |
| CATCHUP | Built | Summarize what changed while the reader was away. | [Catch-up](catchup.md) |
| CHAT | Built | Browse channels, read threads and reply from carbon6. | [Chat](chat.md) |
| CONNECTIONS | Built | Configure model providers, credentials and aliases. | [Connections](connections.md) |
| CONTEXT | Built | Trim old outputs and keep caches warm; boundary compaction is opt-in. | [Context economy](context-economy.md) |
| CONTROL | Built | Keep control traffic responsive when session traffic backs up. | [Control plane](control-plane.md) |
| CONVERSATIONS | Built | Open people, attachments and sessions from conversations. | [Conversations](conversations.md) |
| COPY | Built | Use a shared clipboard control with success and failure feedback. | [Copy](copy.md) |
| DECISIONS | Built | Separate rulings from closure and preserve the actions bound to choices. | [Decisions](decisions.md) |
| DEV-STARTS | Built | Start work in configured worktrees on matching workers and reuse the placement. | [Dev starts](dev-starts.md) |
| DOCS | Built | People and agents co-edit realm documents and decks with revision history. | [Docs §16](docs.md) |
| EXPLORER | Built | Browse a realm's contents, activity and individual records. | [Explorer](explorer.md) |
| FILE-LINKS | Built | Resolve paths in replies on the session's worker. | [File links](file-links.md) |
| VIEWERS | Built | Render files consistently from the browser and transcript. | [File viewers](file-viewers.md) |
| ENVIRONMENT | Built | Record environment facts with evidence and raise action items. | [Follow-through §9](follow-through.md) |
| GOALS | Built | Run toward a session goal with progress checks and pause or stop controls. | [Goals](goals.md) |
| PLACEMENT | Built | Start with minimal setup and move a conversation between folders, worktrees and workers. | [Gradual sessions](gradual-sessions.md) |
| IMPORTS | Built | Import existing agent conversations into sessions. | [Imports](imports.md) |
| INCOGNITO | Built | Start private sessions with restrictions on what gets remembered. | [Incognito](incognito.md) |
| KNOWLEDGE | Built | Store knowledge on the head and ingest app data; §13 lists remaining extraction and review work. | [Knowledge](knowledge.md) |
| LIVENESS | Built | Check in-flight work without model calls and distinguish silence from a stall. | [Liveness](liveness.md) |
| MACHINES | Built | Show resource use and headroom for the head and workers. | [Machines](machines.md) |
| MARKS | Built | Give sessions recognizable visual marks. | [Marks](marks.md) |
| MEMEX | Built | Search past items and follow evidence through things, claims and trails. | [Memex](memex.md) |
| MEMORY | Built | Keep named, scoped notes with versioned corrections. | [Memory](memory.md) |
| NOTICES | Built | Batch idle notices and deliver mid-turn inputs at the next step. | [Notices](notices.md) |
| OS | Built | Organize sessions, data and installed software into realms. | [OS](os.md) |
| PACKAGES | Built | Install apps, kits and configuration libraries with dependencies. | [Packages](packages.md) |
| POOLS | Built | Route model requests through pools of connections with available slots. | [Pools](pools.md) |
| PROJECTS | Built | Group work, phases, plans and lasting documents in a project. | [Projects §13](projects.md) |
| REALMS | Built | Select realms and manage realm-specific settings. | [Realms](realms-ux.md) |
| RELATIONSHIPS | Built | Use correspondence history to sort mail and draft replies. | [Relationships](relationships.md) |
| RELEASES | Built | Build packages once per commit and publish the resulting artifacts. | [Releases](releases.md) |
| REMOTE | Built | Delegate to a session on another worker and return its report. | [Remote subagents](remote-subagents.md) |
| REPLAY | Built | Compare context strategies by replaying saved conversation points. | [Replay evaluation](replay-eval.md) |
| RESTARTS | Built | Drain updates, adopt held processes and resume interrupted turns from the journal. | [Restarts §7](restarts.md) |
| RUNAWAY | Built | Detect repeated behavior separately from plan usage and machine pressure. | [Runaway guards](runaway-guards.md) |
| HEADER | Built | Show session identity, pane controls, status and merged jobs in the session sheet. | [Session header](session-header.md) |
| HISTORY | Built | Find prompts and scrub through session time using a deterministic input index. | [Session history](session-history.md) |
| SPECS | Built | Refresh configuration for existing sessions and their children at safe boundaries. | [Session specs](session-specs.md) |
| SITE | Built | Generate the static website and publish through Pages. | [Site](site.md) |
| SKILLS | Built | Load reusable instructions by name and scope. | [Skills](skills.md) |
| SLACK | Built | Sync Slack messages and threads into the memex. | [Slack](slack.md) |
| REPORTS | Built | Request periodic session reports with an adjustable interval. | [Status updates](status-updates.md) |
| SUBAGENTS | Built | Delegate work to children with durable logs, messages and reports. | [Subagents](subagents.md) |
| SUBSCRIPTIONS | Built | Wake on task state changes instead of polling. | [Subscriptions](subscriptions.md) |
| SUGGESTIONS | Built | Offer suggested next messages using model routing. | [Suggestions](suggestions.md) |
| TASKS | Built | Review suggested tasks in the source session or Decisions. | [Task cards](task-cards.md) |
| TESTING | Built | Enforce deterministic test rules with lint and readiness checks. | [Testing](testing.md) |
| RESPONSIVENESS | Built | Inspect slow interactions in the current tab. | [UI responsiveness](ui-responsiveness.md) |
| UPDATES | Built | Verify signed releases and coordinate updates across machines. | [Updates](updates.md) |
| VOICE | Built | Insert editable dictated text into a composer. | [Voice](voice.md) |
| WATCHERS | Built | Run standing watchers and review findings (steps 1–5 only). | [Watchers §11](watchers.md) |
| WORK | Built | Track open work, completion criteria, attachments and to-dos. | [Work](work.md) |

## Directions

| ID | State | Date | Direction and reason | Design |
|---|---|---|---|---|
| REQUIREMENTS | Proposed | 2026-10-09 | Keep the original requirements as a draft; individual features have separate build records. | [Requirements](requirements.md) |
| ARCHITECTURE | Proposed | 2026-10-09 | The original architecture is a draft, not an assertion that every planned component shipped. | [Architecture](architecture.md) |
| FOLLOW-THROUGH | Retired | 2026-10-13 | Reactions, trackers and playbooks did not work well in use; retain ENVIRONMENT. | [Follow-through](follow-through.md) |
| MEASUREMENT | Deferred | 2026-10-14 | Start with measures available from local logs (ANALYTICS) before broader evaluation. | [Measurement](measurement.md) |
| DECKS | Retired | 2026-10-30 | Decks became first-class documents under DOCS rather than a separately installed app. | [Decks](decks.md) |
| WATCHER-MOVE | Deferred | 2026-11-06 | Notes, suggestions, naming and catch-ups still use their own code rather than step 6. | [Watchers](watchers.md) |
| COMPACT-300K | Rejected | 2026-11-16 | Do not enable early automatic CLI compaction by default; replay quality declined. | [Fifth run](replay-eval.md) |
| ALIAS-AUTO | Deferred | 2026-11-21 | Keep alias switching manual so the user chooses the backing connection. | [Connections](connections.md) |
| ATTEMPTS | Proposed | 2026-11-23 | Compare parallel attempts; separate worktrees versus branches within one session remained open. | [Record][record] |
| SECOND-OPINION | Proposed | 2026-11-23 | Ask another model to review a result; no implementation decision recorded. | [Record][record] |
| HIERARCHY | Proposed | 2026-12-05 | Bridge personal and team heads while keeping personal resources local; the design is not approved for rollout. | [Hierarchy](hierarchy.md) |

## Reliability

Verify these cases before calling them bugs.

| ID | State | What to verify | Design |
|---|---|---|---|
| SEVENTY-HANG | Check | `subagents::seventy_continuations_do_not_wait_for_a_perpetual_shell` timed out at 600 s in 2 of 3 CI under-load runs after the basis-ideas batch (green on rerun is not a fix). Not the automatic-turn budget (peak 71 of 80) or slowness (8–18%). Undiagnosed; task card #1340. | [§6][design] |
| EFFECT-GAP | Check | Interrupt a tool after dispatch but before its result; check that uncertain writes are not repeated. | [§5][design] |
| RESTART-LOOP | Check | Interrupt successive turns on one worker and check that automatic recovery backs off. | [§5][design] |
| ADOPTION | Check | Confirm a restart marker cannot make a still-running adopted child look finished. | [Subagents](subagents.md) |
| DRAIN | Check | Confirm both output streams reach EOF before completion, including a large final burst. | [Background](background.md) |
| COLD-OPEN | Check | Open a long session and measure reads outside the requested window and rows retained after scrolling. | [§4][design] |
| CACHE-LOSS | Check | Compare request prefixes after a prompt edit or a side chat before attributing a cache miss. | [§3][design] |
| CLI-RESUME | Check | Verify parallel calls, cancellation and transcript rebuild for each new CLI digest. | [Adapter][design] |

## Decisions

Keep dated decisions, including superseded ones. Link an old decision to its replacement rather than deleting it. Seeded from the [Decisions ledger][record]; repeated delivery and CI reports are not separate decisions.

| ID | State | Date | Decision | Source |
|---|---|---|---|---|
| D-WATCH | Decided | 2026-11-06 | Enable stuck, retrospective, repo review and weekly watchers by default on configured heads; leave consistency, guard and improvement off. | [Watchers](watchers.md) |
| D-ROUTE | Decided | 2026-11-06 | Fall back to the watched session's model and update shipped definitions until overridden. | [Watchers](watchers.md) |
| D-REVIEW | Decided | 2026-11-06 | Keep review standards in memory and count nonzero shell exits as failures. | [Watchers](watchers.md) |
| D-TODO | Decided | 2026-11-07 | Edit to-dos in place with history; removal does not mark them done and follows normal write rules. | [Work](work.md) |
| D-QUIET | Decided | 2026-11-09 | Wait for turns and awaited tasks before updating, not detached servers or other `notify:false` work. | [Restarts](restarts.md) |
| D-RESUME | Decided | 2026-11-09 | Adopt held processes without a daemon and resume interrupted turns from the log with an editable notice. | [Restarts](restarts.md) |
| D-WAKE | Decided | 2026-11-09 | Do not independently wake a finished child's session or a parent still awaiting a remote report. | [Restarts](restarts.md) |
| D-MENTION | Decided | 2026-11-09 | Resolve in-scope mentions in any session, including the first message; keep the raw link in the transcript. | [Ask](ask.md) |
| D-TIMES | Decided | 2026-11-09 | Default to times on user messages and unsolicited arrivals; offer all visible entries or none and keep dividers. | [Header](session-header.md) |
| D-SCOPE | Decided | 2026-11-10 | Resolve knowledge scope from the session's own realm and inherited entries at the next message. | [Memex](memex.md) |
| D-QUOTES | Decided | 2026-11-10 | Let quoted mentions span spaces and replace the whole query when a result is selected. | [Ask](ask.md) |
| D-API-ONLY | Retired | 2026-11-10 | Run children only through model APIs; replaced by [D-CLI-CHILD](#d-cli-child). | [Record][record] |
| <a id="d-cli-child"></a>D-CLI-CHILD | Decided | 2026-11-10 | Run children on their Claude Code connection within inherited tool limits, except over SSH. | [Subagents](subagents.md) |
| D-BACK | Decided | 2026-11-12 | Back returns to the phone list, then tile history, previous tile and finally the previous site. | [Record][record] |
| D-BATCH | Decided | 2026-11-12 | Batch only compatible same-folder cards and allow the common source session to do the work. | [Batch](batch-starts.md) |
| D-CAPTURE | Decided | 2026-11-12 | Link `/todo` and `/next` notes to the working session. | [Capture](capture.md) |
| D-FOCUS | Decided | 2026-11-13 | Widen focused sessions to 80rem and documents to 64rem for readability. | [Record][record] |
| D-GOAL | Decided | 2026-11-14 | Bound goal loops by stalls, turns and elapsed time and expose pause, resume and clear controls. | [Goals](goals.md) |
| D-TOUCH | Decided | 2026-11-15 | Make terminal touch modifiers sticky for one key and label SVG arrow keys for accessibility. | [Record][record] |
| D-TRIM | Decided | 2026-11-16 | Stub older tool outputs only for substantial savings, preserving recent and instruction-adjacent results. | [Subagents](subagents.md) |
| D-EARLY | Retired | 2026-11-16 | Try earlier CLI child compaction; replaced by [D-BOUNDARY](#d-boundary) after replay. | [Replay](replay-eval.md) |
| D-BACKFILL | Decided | 2026-11-20 | Bound search reindex transactions and resume from checkpoints instead of locking an entire session. | [Record][record] |
| D-NOTICE | Decided | 2026-11-20 | Batch idle notices after three quiet seconds or thirty total; keep mid-turn delivery immediate. | [Notices](notices.md) |
| D-ALIAS | Decided | 2026-11-21 | Resolve a manually selected alias on every model call, including children and head tasks. | [Connections](connections.md) |
| D-JOURNAL | Decided | 2026-11-21 | Replace failed journal connections without blindly replaying writes; expose recovery controls. | [Record][record] |
| D-INPUT | Decided | 2026-11-22 | Place consumed mid-turn messages using the durable user event. | [Record][record] |
| D-HOLDS | Decided | 2026-11-22 | Distinguish automatic notice collection and group waits from holds needing the user. | [Notices](notices.md) |
| D-HELD | Decided | 2026-11-23 | Tolerate incomplete held-process folders rather than blocking unrelated launches. | [Restarts](restarts.md) |
| D-EDGE | Decided | 2026-11-23 | Verify edge is a published prerelease, not a draft or the latest stable release. | [Updates](updates.md) |
| D-REFRESH | Decided | 2026-11-23 | Propagate changed settings across running sessions, children, reconnects, restores and moves. | [Specs](session-specs.md) |
| D-MACHINES | Decided | 2026-11-24 | Rename Workers to Machines, keep the old link and list the head first. | [Machines](machines.md) |
| D-FULL | Decided | 2026-11-24 | Retry journal recovery with capped backoff after disk exhaustion. | [Record][record] |
| D-ARTIFACTS | Decided | 2026-11-24 | Publish Linux and macOS packages together, never a partial binary set. | [Releases](releases.md) |
| D-DICTATE | Decided | 2026-11-25 | Reuse transcription settings and insert text at the cursor without sending. | [Voice](voice.md) |
| D-MOVE | Decided | 2026-11-25 | Choose a destination and matching repository in one move dialog. | [Placement](gradual-sessions.md) |
| <a id="d-boundary"></a>D-BOUNDARY | Decided | 2026-11-26 | Prefer trimming; keep compaction at task boundaries experimental rather than forcing it at 300k tokens. | [Context](context-economy.md) |
| D-WAIT-TRIM | Decided | 2026-11-26 | Trim once at wait start for at least 20% savings; do not restart a CLI with native background work. | [Context](context-economy.md) |
| D-WARM | Decided | 2026-11-26 | Learn cache lifetime per connection and space keep-warm calls at least a minute apart. | [Context](context-economy.md) |
| D-COMPILE | Decided | 2026-11-26 | Make worker compilation caching opt-in and size-limited. | [Context](context-economy.md) |
| D-EVAL | Decided | 2026-11-26 | Run replay evaluations only on explicit request and keep evaluation-dependent features opt-in. | [Replay](replay-eval.md) |
| D-COPY | Decided | 2026-11-27 | Replace one-off clipboard actions with a shared button. | [Copy](copy.md) |
| D-INTEGRATE | Decided | 2026-11-27 | Give each implementer a separate worktree and leave builds and tests to one integrator. | [Record][record] |
| D-BROWSERS | Decided | 2026-11-27 | Check Chromium and WebKit on native macOS and containerized Linux. | [Testing](testing.md) |
| D-CONTROL | Decided | 2026-11-28 | Separate control and data traffic and load session configuration lazily. | [Control](control-plane.md) |
| D-TOPOLOGY | Retired | 2026-11-29 | Build a full role orchestration system; narrowed to [D-PLAYBOOK](#d-playbook). | [Record][record] |
| <a id="d-playbook"></a>D-PLAYBOOK | Retired | 2026-11-29 | Start with playbooks and role data, adding machinery only where necessary; see [D-TRUST](#d-trust). | [Record][record] |
| D-CARDS | Decided | 2026-12-02 | Propose replacements without answering or closing older questions; retries require user action. | [Decisions](decisions.md) |
| D-RELABEL | Retired | 2026-12-02 | Rewrite legacy watcher choices to match their effect; replaced by [D-BINDINGS](#d-bindings). | [Record][record] |
| <a id="d-bindings"></a>D-BINDINGS | Decided | 2026-12-02 | Preserve legacy options byte-for-byte; explain effects in presentation and label new cards honestly. | [Decisions](decisions.md) |
| D-GUIDANCE | Decided | 2026-12-02 | Include decision guidance only when the session has the decision tool. | [Record][record] |
| D-READY | Decided | 2026-12-03 | Test readiness with barriers, prove absence explicitly and inject fixed resource readings. | [Testing](testing.md) |
| D-PRESSURE | Decided | 2026-12-03 | Advise on machine pressure instead of blocking dispatch; preserve recovery for accepted work. | [Runaway guards](runaway-guards.md) |
| D-EOF | Decided | 2026-12-03 | Drain both shell streams to EOF and warn about escaped writers rather than silently truncating output. | [Record][record] |
| D-DORMANT | Decided | 2026-12-03 | A worker-restart marker alone never proves an adopted child is dormant. | [Subagents](subagents.md) |
| D-READS | Decided | 2026-12-03 | Read other sessions through realm-scoped catalog calls or memex without a separate API token. | [Actions](agent-actions.md) |
| D-DISK | Decided | 2026-12-03 | Attribute literal build paths without evaluating substitutions; exclude source roots and mark incomplete sizes as lower bounds. | [Record][record] |
| D-TOKEN | Decided | 2026-12-11 | Encrypt write-only CLI tokens per connection, deliver at spawn and redact before spooling. | [Connections](connections.md) |
| D-LOGIN | Decided | 2026-12-11 | Rotate at quiet points, preserve held processes and retry authentication once before requesting login. | [Connections](connections.md) |
| D-SANDBOX | Decided | 2026-12-17 | Require bubblewrap and socat for managed Linux CLI sessions and preflight both without disabling scrubbing. | [Connections](connections.md) |
| D-REDACT | Decided | 2026-12-17 | Flush held CLI redaction line by line rather than depending on awk buffering. | [Record][record] |
| D-BUDGET | Decided | 2026-12-17 | Classify dynamic commands by program and script; use the larger of declared and historical duration subject to a cap. | [Liveness](liveness.md) |
| D-OBLIGATIONS | Retired | 2026-12-18 | Track start evidence, retries and human-only abandonment; replaced by [D-PASSIVE](#d-passive). | [Record][record] |
| D-RELAY | Retired | 2026-12-18 | Treat a relayed instruction to ship as push authority; superseded by [D-APPROVAL](#d-approval). | [Record][record] |
| <a id="d-approval"></a>D-APPROVAL | Decided | 2026-12-18 | Require recorded user approval or a valid grant for pushes; neither a parent relay nor a decision answer grants authority. | [Record][record] |
| <a id="d-trust"></a>D-TRUST | Decided | 2026-12-19 | Replace policy and orchestration systems with skills, memory and trust inherited from the root start. | [Actions](agent-actions.md) |
| <a id="d-passive"></a>D-PASSIVE | Decided | 2026-12-19 | Remove obligations and Keep going; retain passive liveness history and editable stopping guidance. | [Liveness](liveness.md) |

[design]: doc:01a2c01e-0344-7082-858c-1c245561824f
[record]: doc:01a1b77f-27a9-7717-894f-8c026ea825e3
