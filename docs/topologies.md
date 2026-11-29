# Agent topologies — Design

Status: proposed (2026-11-29). Supersedes the role and line parts of docs/factory.md §2.2 and §2.5 where they differ.

## 1. Why

How agents are organized decides how well a long task goes: who writes code, who builds and tests, who reviews, how work is handed over, and what happens with failures. Users find good arrangements by trial and error and then retype them into every session ("you are the supervisor; start three implementers that never build; one integrator takes complete batches; while it validates, the implementers start the next batch; route its failures back to whoever wrote the code; review every diff for duplication").

A **topology** makes that arrangement a definition carbon6 holds and runs: which roles exist, how many of each, what each may do, how work moves between them and what is checked. carbon6 sets it up when a session starts, keeps the mechanics going deterministically, and measures how well it works, so arrangements can be compared and improved instead of retyped.

## 2. Three layers

| Layer | What it is | Holds |
|---|---|---|
| **Topology** | A reusable definition for a *kind of task* (development, research, review, …). Not tied to a project. | Roles and their capabilities, the unit of work and its flow, routing choices, the **settings it needs** (declared, typed, with defaults), role prompts. |
| **Project binding** | A project's specialization. | Per kind of task, the default topology (and version policy); values for the topology's settings: validation commands, architecture rules, where each role runs and on which model, counts, approvals. |
| **Session** | One run. | The chosen topology and pinned version, overrides of settings the topology marks overridable, and the live state: role sessions, units, their states and evidence. |

Settings resolve topology default → project binding → session override. A setting the topology requires and nobody supplies blocks the start with a clear message ("this topology needs a validation command; add one to the project").

The project contract (docs/factory.md §2.1) becomes the project's store for these values: it holds what some topology asks for, capabilities, and approvals. Facts about the code stay in the repository's agent instructions (AGENTS.md and the like), things learned stay in memory and memex, and details of one piece of work stay on its work item (docs/work.md). A rule belongs to the binding only if a topology uses it.

## 3. The vocabulary

Deliberately small and fixed: carbon6 is not a general workflow engine. A topology is data in this vocabulary; new arrangements are new data. When a useful arrangement doesn't fit, the vocabulary is extended on purpose, with a design change here.

### 3.1 Roles

Each role has:
- **name** and **prompt** (an editable prompt; never text in code);
- **count**: fixed, or a setting (e.g. `implementers`, default 3);
- **binding**: `session` (the role *is* the session the user started — at most one role, the lead) or `subagent` (started by carbon6 as subagents of the session, from the place and model the binding names: a template, a worker and folder, or the session's own);
- **capabilities**: `may_build` (may hold build leases; others are refused build commands, docs/leases.md), `may_push`, `read_only`, `own_worktree` (each instance works in its own worktree off the session's branch);
- **serial**: at most one unit at a time.

### 3.2 The unit of work and its flow

Each topology names one **unit** (a batch, a finding, a review item, a hypothesis). Every unit moves through the same fixed lifecycle; a topology may switch steps off:

```
planned → producing → submitted → in review → accepted ──┐
              ▲            (changes requested)│          │
              └────────────────────────────────┘          ▼
                                         ready → checking → passed → done
                                                      │
                                                      └── failed → findings routed
```

- **produce:** a producer role instance works on the unit and submits it (commits, a document section, a list of claims).
- **review** (optional): a reviewer role accepts it or requests changes with comments; changes go back to the same producer.
- **combine and check** (optional): a checker role takes accepted units, combines them per the routing choice, and runs the topology's checks. Gates are decided from evidence (exit codes, structured capability results; docs/lines.md), never from a claim.
- **findings:** a failed check produces findings, each attributed to units where possible (files and commits touched, claims cited). Routing sends them on (§3.3). A finding becomes part of a new unit; the failed unit is closed with its evidence.

### 3.3 Routing choices

A fixed set of options, each a setting:

| Choice | Options |
|---|---|
| `review_by` | `lead`, a named role, `none` |
| `combine` | `all_ready` (take every accepted unit as one combined check), `one_at_a_time` |
| `findings_to` | `producer` (the instance that wrote the attributed unit), `lead` (to triage), a named role |
| `ahead` | how many submitted-but-unchecked units a producer may have before it waits (pipelining depth) |
| `on_check_free` | `take_next_ready` (default) or `wait_for_lead` |
| `approvals` | which actions need the user: push, merge, opening a PR, external runs; from the binding |

### 3.4 Settings a topology declares

Each setting has a name, a type (`count`, `commands`, `rules`, `place`, `approvals`, `text`, `choice`), a default, whether it's required, and whether a session may override it. Example: `validation` (commands, required), `architecture_rules` (rules), `implementers` (count, default 3, overridable), `integrator_place` (place), `ahead` (count, default 1, overridable).

## 4. Who does what

**carbon6, deterministic, no model calls:**
- at session start (or at the first planned unit), starts the subagent roles in their places, worktrees prepared;
- keeps every unit's state; offers the tools each role needs and no others (the lead plans and reviews units; producers submit; the checker takes the ready set and reports with evidence);
- enforces capabilities: build commands refused for roles without `may_build`; leases for those with it;
- hands the checker the next ready set as soon as it is free; holds producers at their `ahead` limit;
- routes findings and review comments to the right instance as notices; tells the lead what is waiting for it;
- asks the user for approvals the binding requires;
- records every unit's timings in the ledger (§6).

**The agents, judgment only:** the lead plans units, keeps architecture coherent and work on track, reviews; producers write; the checker fixes integration problems by root cause and reports; producers decide how a finding changes their next unit.

## 5. Starter topologies

carbon6 ships these as copyable data, generic, with editable prompts. A project or user copies and edits; nothing is fixed in code.

### 5.1 Supervised batch development (kind: development)

- **lead** (`session`): plans batches; reviews every submitted batch for architecture, duplication and fit with shared code, and requests changes; keeps the work on track.
- **implementer** × `implementers` (`subagent`, `own_worktree`, no `may_build`): writes code and tests, commits, submits a batch, starts the next.
- **integrator** × 1 (`subagent`, `serial`, `may_build`): takes all accepted batches, rebases them onto the integration branch, runs `validation` under leases, fixes integration-only problems, pushes when `approvals` allow, checks CI through the binding's capability.
- Routing: `review_by: lead`, `combine: all_ready`, `findings_to: producer`, `ahead: 1`, `on_check_free: take_next_ready`.
- Settings: `validation` (required), `architecture_rules`, `integration_branch`, `implementers`, `integrator_place`, `implementer_place`, `approvals`, `ci_capability`.

While the integrator validates set k, implementers produce set k+1; its findings come back to the implementers who wrote the code and go into set k+2.

### 5.2 Research (kind: research)

- **lead** (`session`): splits the question into angles, decides when the answer is good enough.
- **investigator** × `investigators` (`subagent`, `read_only`): each takes an angle and submits findings with sources.
- **skeptic** × 1 (`subagent`, `read_only`): checks each finding (source supports the claim, contradictions with other findings); weak ones go back.
- **synthesizer** × 1 (`subagent`): writes the result as a carbon6 document once findings are accepted.
- Unit: a finding. Routing: `review_by: skeptic`, `combine: all_ready` (synthesis), `findings_to: producer`.
- Checks: every claim cites a source; no unresolved contradiction.

Others fit the same vocabulary (review/audit: N aspect reviewers, a verifier, the lead ranks; incident: one investigator per hypothesis, one fixer acting with approval) and can be written as data when wanted.

## 6. Choosing, changing and improving

**Choosing.** The new-session form offers the project's default topology for the chosen kind of task, any other topology, or a plain session. carbon6 may suggest a kind from the first message; it never applies one on its own. Sessions outside a project can still pick a topology, supplying required settings themselves.

**Versions.** Topologies are versioned; a session pins the version it started with. A newer version reaches a running session only when the user accepts it, at a quiet boundary (docs/session-specs.md). A project binding either follows the latest version or pins one.

**Changing a running session.** Overridable settings (e.g. `implementers`) change at the next unit boundary; changing the topology itself means ending its roles cleanly (no unit lost: unfinished units return to `planned`) and starting the new one's.

**Measurement.** The ledger records per unit: producing, waiting for review, review rounds, waiting for check, checking, outcome, findings, returns; per role: busy and idle time (an idle checker with ready units, or producers held at `ahead`, are the signals). Results are kept per topology version, per project and across projects, so a topology can be judged on all the work that used it.

**Improvement.** The throughput agent (docs/factory.md §2.5) proposes changes as cards: a binding change (more implementers, deeper `ahead`) or a new topology version (a separate reviewer role). An accepted proposal is tried on the next sessions as an override and kept or reverted from the measured result. No provider-spending evaluations.

## 7. Where topologies live

- In the head, realm-scoped, edited in Settings → Topologies (roles, routing, settings, prompts) with version history; the project page shows the binding next to the contract.
- As packages (docs/packages.md, a new `topology` kind) to share them; installing one adds it to the realm's topologies.
- Starter topologies are seeded as data with editable prompts (docs: no hard-coded agent behavior).

## 8. How existing pieces fit

| Piece | Becomes |
|---|---|
| Project contract | The binding's store: setting values, capabilities, approvals. |
| Lines and the ledger (docs/lines.md) | The ledger records unit runs instead of stage runs; gates from evidence carry over unchanged. A line is a topology whose unit runs through review and check with a single producer per unit; existing lines remain valid as such. |
| Build leases and the resource guardian | Enforce `may_build`; the checker's builds take leases. |
| Subscriptions | The checker's long builds and CI report progress; roles wait on notices, not polling. |
| Role templates and the line supervisor (unmerged) | Reworked into topology roles; the supervisor becomes the session-bound lead. |
| Throughput agent (unmerged) | Proposes binding and topology changes from unit and role measurements. |
| Project view (unmerged) | Shows units moving between roles, role utilization and topology metrics. |
| Subagents, groups, templates, worktrees | The mechanism carbon6 uses to start and address roles. |

## 9. Not doing

- No general workflow language: no arbitrary states, loops, conditions or scripts.
- No automatic topology choice or switching.
- No project specifics in carbon6: starter topologies, prompts and tests are generic; projects supply their values.

## 10. Build order

1. Topology definitions (data model, Settings editor, versions, the two starter topologies) and project bindings (default per kind, setting values in the contract).
2. Session start with a topology: roles started, tools per role, capabilities enforced, units and their states; the supervised batch topology end to end with mock models.
3. Routing: review rounds, combined checks, findings attribution and return, `ahead`, approvals.
4. Ledger per unit and role; the project view of units and roles.
5. Throughput proposals on bindings and versions, with trials.
6. Packages of kind `topology`; the research topology end to end.

Tests (docs/testing.md): deterministic, mock models, injected clocks, synthetic projects; never provider-spending evaluations.

## 11. Decisions on earlier open questions

- **Findings spanning several producers** go to the lead first, which splits them; a finding attributed to exactly one producer's unit goes straight to that producer (with `findings_to: producer`).
- **One topology per session.** A side task of another kind is a separate session (a subagent may itself be a session with its own topology).
- **Prompts:** a binding may *append* to a role's prompt (e.g. a project's review checklist) but never replaces the topology's text; a session may append further for itself.
