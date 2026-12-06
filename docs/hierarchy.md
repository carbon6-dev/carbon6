# Hierarchical heads — Design

Status: proposed (2026-12-05).

## 1. The model

Every person keeps their own head: workers, model connections, keys and private
realms stay theirs. An organisation runs a **team head** for shared policy,
projects, knowledge and processes. A person **bridges** one local realm to a
realm on that upstream head. Several local realms may be bridged independently;
each has at most one upstream.

The model is recursive: personal → team → company → commons. A team head can
bridge its own selected realm upstream without forwarding everything its
members shared. Each hop has its own scope, owners and adoption decisions.
Reject cycles. This is a hierarchy of explicit links, not nested realms or a
single global administrator.

Build on realms, grants and deliberate commons publication in
[docs/os.md](os.md), project contracts in [docs/projects.md](projects.md) and
[docs/factory.md](factory.md), and topology revisions in
[docs/topologies.md](topologies.md). A bridge is a proposed cross-head protocol,
not an existing realm grant. Today's single-person head remains the default;
team identity and federated search are new work. Shared operational agents are
the event-started processes in [docs/processes.md](processes.md).

## 2. The bridge

The local head opens an outgoing authenticated connection, like a worker link.
No inbound listener on a person's machine is required. A person signs in to
the team with OIDC or a device-code flow; enrollment binds a revocable bridge
identity to that member, local realm, upstream realm and accepted sharing policy.
Device-code login is an interaction, not a transport credential: subsequent
connections use scoped, renewable bridge credentials held locally.

Both sides approve the binding. The enrollment screen previews the data classes
that can flow, policy obligations, retention and allowed operations. Neither
sign-on nor discovery of a team grants access to all its realms. Reuse the scope
and revocation concepts of grants (docs/os.md §3.7), but do not imply that local
grants automatically authorize a remote read or a further upstream hop.

Use a versioned protocol with capability negotiation, stable object identities,
per-direction sequence cursors, acknowledgements, replay protection and bounded
durable outboxes. Identity includes origin head, realm and object id; ids from
different heads must not collide. Repeated messages are idempotent operations,
not new objects. Changed or deleted objects carry revisions and tombstones.
Authenticated principals are checked again when a queued operation is applied.

Offline work continues locally under the last acknowledged policy. Sync resumes
from durable cursors; show pending, rejected and conflicted operations rather
than claiming global consistency. Authority-sensitive submissions wait for a
fresh upstream check. A revoked membership or grant invalidates queued writes;
an old outbox cannot restore access. Keep queue size and retention bounded and
surface overflow as an explicit resync requirement, never silent data loss.

Follow [docs/control-plane.md](control-plane.md): authentication, revocation and
health must not wait behind artifact uploads or search results. Large artifacts
use a bounded data path. The bridge is not a worker connection and does not
implicitly enroll local workers into the team head.

## 3. What flows

The team's versioned sharing policy sets defaults by object class. Enrollment
makes the effective scope visible; widening it requires a new explicit local
acceptance as well as upstream authorization. Local choices may narrow sharing.
The **never** row is not overridden by a sharing default.

| Direction | Objects | Default and handling |
|---|---|---|
| Down | Policies: contracts, topologies, prompts, skills, templates, capabilities, project definitions and team decisions | Available to the bridged realm, pinned to upstream revisions; each policy is marked locked or overridable |
| Down, on query | Team knowledge: memex, docs and decisions ledger | Federated search of authorized upstream data, with source links, provenance and explicit cache/retention limits; no bulk private-history replication |
| Both | Shared projects, work items and assignments | Explicitly shared objects; upstream shared record is canonical, local changes are revision-guarded proposals or accepted operations |
| Both | Shared docs and decks | Stable block ids and a common base; merge disjoint block edits, turn conflicting edits or deletes into cards |
| Both | Decisions | Sync questions, discussion, rulings and outcomes; only an authorized actor on the owning head can bind an action |
| Up | Work status, outcomes and selected artifacts | Shared work summaries and explicitly selected attachments; raw logs and source bundles are not implicit artifacts |
| Up | Ledgers, process measurements, lessons and proposals | Scoped, scrubbed evidence and aggregate process results; no individual ranking |
| Up, opt-in only | Transcripts and transcript excerpts | Off by default; separate selection, preview, redaction, purpose and retention for each permitted scope |
| Never | Secrets, credentials, private realms or anything outside the bridged realm | No bridge export or remote enumeration; local keys are used locally, not copied upstream |

Contracts can describe local capabilities without carrying secret values or
private execution details. A team template is not permission to execute it.
Project definitions are downstream policy; shared project progress is mutable
shared data. Do not resolve that distinction by letting a progress edit overwrite
a locked contract.

Federated search sends only the query needed to authorized upstream realms and
checks access at query and result-fetch time. Label upstream results and stale
cached results; unavailable upstream search is not an empty knowledge base.
Query text and result caches themselves can be sensitive. Sharing an object does
not share everything it references: sanitize previews and omit or gate links to
private dependencies. Every additional hop requires a separate export decision.

## 4. Shared state and conflicts

Each object retains its owner, origin, revision, author, bridge path and policy
revision. Remote copies are projections, not new unconnected authorities.
App-owned data still changes through its owning operations, following
[docs/apps.md](apps.md); sync must not bypass ownership with direct record writes.

For projects, work and assignments, submit an operation against the canonical
revision. Concurrent changes to the same field become a conflict card; do not
silently overwrite an assignment or reopen closed work. Existing project/work
semantics in docs/projects.md and [docs/work.md](work.md) remain; assignment is
new team metadata, not a claim that personal work already has a multi-user model.

For docs/decks, extend the guarded block operations and history in
[docs/docs.md](docs.md) §7. Disjoint edits based on a known common revision can
merge. Same-block edits, delete/edit races, incompatible moves and schema changes
retain both versions and produce a card for an authorized editor. This proposed
cross-head merge is not supplied by today's whole-document revision guard.

Decision cards retain their owning head, exact options, bound operation, target
revision and authorized role. A local cached discussion or acknowledgement is
not an upstream approval. Decisions are revalidated by the owning head before
application; expired or conflicting rulings cannot be merged as prose. Closing a
conflict card is not choosing a ruling (docs/decisions.md). Deletions and
revocations propagate as tombstones; replay cannot resurrect an object.

## 5. Where work runs

- **Local sessions** use local workers and the person's own model connections
  and keys. Upstream policy arrives only in the bridged realm's configuration.
- **Team processes** (docs/processes.md) use team workers, team connections,
  service identities and team budgets. They judge shared submissions without
  requiring access to a person's whole head.
- **Borrowed team capacity** is optional, through approved templates and remote
  subagents. The team admits a scoped task, owns its execution and credentials,
  and returns an allowed report and artifacts. The bridge does not lend raw
  team credentials to a local session or local keys to a team worker.

Extend [docs/subagents.md](subagents.md) and
[docs/remote-subagents.md](remote-subagents.md) across heads only after explicit
authorization: current remote delegation is mediated within one head. Preserve
parent/child provenance, durable reports, cancellation, bounded retries and
tree-wide costs. Templates declare what inputs leave, where work runs, which
outputs return and who pays. Both heads can reject admission; retries preserve
task identity and cannot double-spend a reservation. Revocation cancels or
quarantines undelivered results according to the accepted policy.

## 6. Sovereignty and policy revisions

Each head is sovereign. **Locked** means upstream will not accept non-compliant
work; it does not give upstream remote control over a personal machine. The
local head shows mandatory policy and records acknowledged revisions, but its
owner can disconnect or alter local software. Actual acceptance enforcement
lives in team processes, repository protections and CI.

An overridable policy carries its base revision and the local override; later
upstream changes are compared, not silently substituted. Locked requirements
are not relaxed by local overrides. A submission includes the actual policy
and topology revisions observed during execution and its evidence. Missing or
stale acknowledgements are unknown compliance, not proof of compliance.
Configuration refresh follows [docs/session-specs.md](session-specs.md): derived
policy refreshes at safe boundaries without rewriting session state. A signed
policy is evidence of origin, not proof the worker obeyed it.

Realms organise data; they do not isolate agents or OS users (docs/os.md §3.9).
The bridge's **never** rule is enforced by its export protocol and scoped APIs,
not a promise that an agent with filesystem or delegated access cannot leak
information. Team workers handling untrusted inputs need genuine execution
isolation and separation from privileged identities.

## 7. The hierarchical improvement loop

1. **Observe locally.** A lesson or proposal includes a specific correction,
   contrast pair, evidence scope, observed policy revisions and expected effect,
   using docs/topologies.md and [docs/watchers.md](watchers.md).
2. **Promote deliberately.** A person previews a scrubbed proposal from the
   bridged realm. Remove transcripts, private identifiers, credentials and
   unrelated source material; keep enough evidence to test the claim. Sharing
   evidence once does not grant live access to its sources.
3. **Aggregate at the team.** Compare repeated independent corrections and
   cross-member contrasts under comparable conditions. Track provenance to avoid
   counting copies of one lesson as independent observations. Measure processes,
   not people; aggregate small cohorts carefully and restrict raw evidence access.
4. **Adopt through owners.** The responsible owner accepts a contract, topology,
   prompt, capability or package revision. A popularity count or model proposal
   does not change policy. Preserve dissent, limitations and the prior revision.
5. **Roll out down every bridge in scope.** Publish the revision, compatibility
   requirements and trial window. Record pending, acknowledged, overridden and
   rejected states, including offline heads; receipt is not adoption evidence.
6. **Measure, keep or revert.** Compare outcomes for the revisions actually
   applied, including cost, time to signal and corrections. Owners keep or revert
   the change; a revert is another revision, not deletion of history.

Repeat at company and commons levels only with new scope checks and scrubbed
proposals. The commons on one head in docs/os.md is not automatically a remote
public commons. Reusable policies and playbooks can become versioned packages
under [docs/packages.md](packages.md), installed as instances under docs/apps.md.
Package promotion never bundles secrets, private transcripts or grants to the
originating realm. The knowledge and evidence model follows
[docs/memex.md](memex.md), not an all-head transcript index.

## 8. Identity, roles and privacy

The team head adds people, team groups and memberships scoped to its realms.
Sign-on uses the organisation's identity provider or an explicit invitation
flow; map stable issuer/subject identities rather than matching display names.
Role changes and offboarding are auditable, revocable operations.

| Role | Authority within its assigned scope |
|---|---|
| Owner | Membership, sharing policy, policy adoption, service identities and budgets |
| Member | Shared work and proposals; allowed process/template use; decisions only when delegated |
| Viewer | Authorized shared reads; no policy adoption, assignments or execution |

Service identities are separate principals with narrower grants, not invisible
owners. Authentication does not confer a role. Resolve effective permissions
from current membership, realm scope and action policy at the team head.
Do not forward a member's role transitively to the company or commons.

Privacy defaults are selective sharing, no transcripts and no individual
productivity scores. Define purpose, retention, export and deletion handling for
each data class; artifacts, ledger evidence, search queries and discussion can
all reveal private information. Provenance remains visible to authorized readers
without making everyone entitled to its raw evidence.

## 9. Leaving, revocation and version skew

Unbridging stops sync, revokes bridge credentials, rejects pending submissions
and ends future search or borrowed-capacity access. Show unsynced local changes
before voluntary disconnect and allow a local export where permitted. Do not
delete private work or leave local sessions waiting indefinitely on remote
reports; report cancellation or loss explicitly.

Previously accepted shared artifacts remain upstream under its retention
policy, with authorship intact. Local projections and caches are expired or
removed as agreed; a head cannot recall copies or exports already made.
Offboarding also revokes membership, remote tasks and service access where
applicable. Rejoining requires enrollment and a fresh reconciliation; old queues
are not automatically replayed.

Negotiate protocol and object-schema versions independently of application
release numbers. Reject unsupported locked policy features; never silently
drop a restriction. Read-only projections may continue when safe, but new writes
pause on incompatible schema or authority semantics. Record required upgrade
and blocked operations visibly. Package digests, policy revisions and rollout
acknowledgements let mixed-version heads participate without pretending they
applied identical instructions.

## 10. Open questions

- **Transcript sharing:** what granularity, redaction review and retention make
  opt-in useful without turning shared work into ambient surveillance? Default
  remains off, including transcript-like raw logs attached as artifacts.
- **Editing:** is block-level guarded merge enough, or do teams need real-time
  co-editing? Start with block merge and conflict cards; do not introduce a
  distributed editing engine before measured need.
- **Deployment:** use the same head binary in an explicit team mode
  (recommended), or a separate service? The same binary reuses realms, projects,
  processes and operations; team mode must still add multi-user authorization,
  migrations and operational limits, not merely expose today's personal head.
- **Retention and evidence:** how much source evidence must remain available
  after a member leaves to reproduce a process result? State limits at sharing
  time; do not promise retroactive erasure of accepted copies.

## 11. Build order

1. **Bridge and policies downstream.** Establish team sign-on and scoped roles,
   mutually approved realm bindings, protocol negotiation, durable cursors,
   revocation and provenance. Deliver locked/overridable policies with revision
   acknowledgements. Verify offline replay and denied exports with synthetic
   heads; no transcripts or borrowed execution.
2. **Proposals upstream, adoption and rollout.** Add scrubbed evidence review,
   independent-correction aggregation, owner decisions, policy rollout tracking
   and keep-or-revert measurements. Support a recursive hop without implicit
   onward sharing; distribute reusable revisions as packages.
3. **Shared projects, work, docs and decisions.** Add canonical shared records,
   assignment operations, federated search, guarded block merge, conflict cards
   and decision authority checks. Test duplicate operations, delete/edit races,
   revoked membership, cache expiry and incompatible revisions.
4. **Team processes and borrowing capacity.** Run docs/processes.md on team
   workers with team identities and budgets. Extend remote templates/subagents
   across heads with scoped inputs, reports, cancellation and cost reservations;
   keep personal workers and keys local.
