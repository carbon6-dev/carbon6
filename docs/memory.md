# Memory notes

Older session tools can omit a new note's name (first line, 60 characters)
or description (first sentence, 150 characters). A versionless replace or
forget requires version 1 or a full `memory_read` of the current revision in
that session. Search and index entries don't count. On conflict, compare the
returned text, read again and reconcile before retrying. Explicit versions
always have to match.

Ordinary notes are advice. **Rules** are must-follow feedback. In Settings →
Memory, select Must follow and provide the instruction plus nonempty `Why:` and
`Apply:` lines. Rules appear first. Every active matching rule goes into the
session in full, outside all three index limits, even with a custom index prompt.
App package notes cannot declare themselves rules. Pinning is not enforcement.

`remember` with `type: feedback, rule: true` proposes a rule. A proposal lives
outside the notes collection until a person edits and confirms it in Memory.
Rejecting it leaves the original note untouched. An edit is bound to the saved
version; a stale proposal cannot replace newer work.

### Changes during a session

Note writes enqueue candidate sessions in the same transaction. The head
checks current visibility, scope, and version before handing an update to
the durable worker command queue. Offline workers resume delivery on reconnect;
rejections retry with backoff. The non-waking notice appears at the next quiet
boundary, including for children and Claude Code. Ordinary updates carry an
excerpt; rules include the entire instruction. No obligation or receipt is created.
Editable prompts: `session.memory.rules`, `session.memory`, `memory.changed`.

### Course corrections

Enable drafting per project in Memory. Deterministic matches on committed
human exchanges or decision reversals can trigger one model call using
`memory.correction`. A draft is always a project-scoped proposal, never an
automatic instruction. Review its source and wording before confirming it.

### Environment and commons facts

Environment facts are reference notes. Their `fact` metadata preserves the
system keys, applicability labels, evidence, verification, status, volatility,
check and replacement chain. Knowledge tools operate on this metadata. Use
`knowledge_set` to correct an evidence-backed claim. Approved commons facts
are global references for realms that read commons. Memex graph claims are
separate; the migration does not turn app claims into instructions.

## Background: before the scoped index

In one realm, 631 notes held about 344,000 characters (median 518). About
27% were progress reports. The newest 500 excluded 131 before scope matching.
A note on how to check CI often lost its place to reports of individual runs.
The session had no dedicated tool to browse or search the omitted notes.

| Path under `crates/` | Today |
|---|---|
| `c6-head/src/memory.rs` | `row` reads the `memory` records collection. `list` reads all visible notes, but `for_sessions` takes the newest `MAX_NOTES` (500) per realm. `for_sessions_of` adds the instance's package notes, substituting settings and skipping copies by text. |
| `c6-head/src/sessions.rs` | `session_spec` uses `session_config` to fill `memories_json`. `materialize_runtime_settings` drops unmatched project selectors and clears matched ones on the outgoing copy. |
| `c6-worker/src/session.rs` | `memory_section` supplies the instructions, filters by `label_matches` or empty scope, sorts scoped first then newest and prints whole bodies until `(more notes not shown)`. `BUDGET` is 8,000 **bytes** (`line.len()`), including formatting. |
| `c6-tools/src/memory.rs` → worker `session.rs` → head `memory.rs` | `remember` (optional `replaces`) and `forget` emit `MemoryChange`, forwarded as `MemoryUpdate`. `apply` looks up the durable session, then calls `upsert` or `remove`. `MAX_TEXT` is 2,000: `check` counts bytes, `apply` truncates by character. |
| `c6-head/src/watchers.rs` | Watchers load `memory::enforced_by` standards and write lessons via `put_as`. Review standards set `enforced_by: review`. The guardian's change card checks `memory_in_realm`, carries a retire ID and can call `memory::delete`. Findings refer to `memory:<id>`. |

## One entry, one fact

Extend `c6_api::Memory`, the collection schema and `row`. Keep record IDs,
realm, history and the existing wire names `scope` and `text`. No second
table of current notes. Return the record version with every read.

| Fields | Meaning |
|---|---|
| `name`, `description` | Required on new entries. One-line title or slug (60 characters), then a one-line retrieval cue (150 characters max). Names need not be globally unique. |
| `type` | `user` for a preference or context about the user; `feedback` for a correction; `project` for a durable project convention; `reference` for where or how to check something. Not inferred from scope alone. |
| `scope`, `text` | One label or empty for the realm. Keep 2,000 Unicode scalar values; reject oversize writes consistently, never truncate. Longer material belongs in a linked document. For feedback require the correction, why it matters and how to apply it, using `Why:` and `Apply:` lines in the body. |
| `pinned`, `links` | Default false and empty. Links are same-realm entry IDs, not embedded bodies. Resolve each under the reader's scope; omit inaccessible targets. Never follow links recursively. |
| Provenance | Preserve original `session_id`, creator and creation time. History records actor, source refs (session, decision or batch), time and changed version. Preserve `enforced_by` on ordinary edits. |
| `last_verified_at`, `stale` | Null means unverified. Set head time only on explicit verification with evidence. A material edit clears verification. Mark suspected drift stale with a reason; show the hint until verified. Neither reading nor age alone confirms or invalidates a fact. |
| `archived_at`, `merged_into` | Inactive entries remain available for user review and undo. Keep redirects for historical references; a redirect grants no access. |

Legacy reads need no migration job. Fold whitespace, take the first sentence
of `text` up to 150 characters, derive a short title from it (or `note-<id>`),
and default to `reference`. Mark these values provisional, not persisted.
Do the same for old package notes. Adapt watcher and import writers to supply
metadata; preserve unknown fields on edit instead of rebuilding JSON in
`upsert`. Do not let an old client erase new fields with defaults.

## The session index

```text
[a12 reference] check-ci — Where to find the required checks for a change.
[b34 feedback stale] review-order — When to ask for a second review.
37 more notes. Use memory_search with words or an empty query to browse.
```

1. Replace `for_sessions`' newest-first query with a paged scan in stable ID
   order. Use one snapshot. Include instance notes as today, read-only and
   bound to the installed package revision. Reject stale package handles on
   read rather than returning a different note at the same ordinal.
2. Resolve eligibility **before** counting or ranking. Share one head selector
   between index, search and read. Use authenticated realm and instance, real
   project membership as in `materialize_runtime_settings`, and
   `label_matches` on effective session labels. Preserve specificity before
   clearing selectors. Have the worker request the index after runtime labels
   resolve, with the head validating context against the session assignment.
   Recompute on context refresh. Never trust query-supplied membership.
3. Rank pinned first, then matched scope before realm-wide, then lexical score
   descending, `updated_at` descending and ID ascending. Lowercase and split
   on non-alphanumerics. Count distinct matching tokens in name (4 each),
   description (2) and scope (1). Use work and project titles, labels, role
   and the last eight tool names, not arguments or output. Missing inputs
   contribute nothing. No model call or write on startup.
4. Stream the best 2,000 eligible summaries into a bounded heap, counting all
   matches. This is a retained-candidate cap, not a scan limit. Render ranked
   whole lines within 8,000 bytes. Reserve space for the overflow line; report
   **eligible minus printed**, including both limits. A failed scan says
   unavailable, not zero. Fetch whole pinned bodies only for printed entries
   within a separate 2,000-byte allowance. Pins still have an index line if
   their body doesn't fit. No body is required to search.

Add a negotiated index response to the worker/head protocol, not another
unbounded `memories_json` payload. Keep the old spec path only for peers
without index support. On new peers `memory_section` renders the response
and the resolved `session.memory` template from `c6-head/src/prompts.rs`.
Substitute `{{labels}}`, `{{tools}}`, `{{index}}` and `{{pinned}}` once;
escape line breaks in metadata and treat note contents as data. Keep counts
and retrieval instructions outside editable prose. Show only available tools;
if search is disabled, say so and point to Settings → Memory instead.

Use the same renderer in `claude_code_system_prompt` via `claude_code_guidance`.
Remove its `remember || forget` prerequisite: read-only sessions need the
index too. Register the two read tools in the carbon6 MCP bridge alongside
the existing tools (`c6-worker/src/claude_code.rs`); name them
`mcp__carbon6__memory_read` and `mcp__carbon6__memory_search` in that guidance.
Refresh both runtimes on the same boundary, not on every tool call.

## Reads, writes and settings

Extend `c6-head/src/catalog.rs` and matching routes under `/api/v1/memories`.
Keep caller-authorized management separate from session-scoped access. Apply
the latter also to agent catalog calls. Out-of-scope IDs behave as missing.

| Operation | Contract |
|---|---|
| `memories.list` | Preserve the settings list. Add an explicit archived view for the user. |
| `memories.search` (`GET /search`) → `memory_search` | `q`, optional type/scope filters and cursor. Empty query browses. Return summaries, versions and next cursor, 25 per page. Search **all** eligible names, descriptions and bodies, not the heap. Require a token hit for nonempty queries; rank exact name first, then query score (body weight 1), then index order. Bind cursor to context, query, revision and last sort key; restart on change. |
| `memories.read` (`GET /{id}`) → `memory_read` | Full current entry. For a name, resolve exact normalized matches across eligible entries; return choices with IDs on ambiguity, never pick the newest. |
| `memories.create`, `memories.update` → `remember` | Create with metadata or supply `replaces` and expected version to edit the same ID. Return committed ID/version or actionable conflict. No missing-ID upsert on replacement. |
| `memories.delete` / `forget` | Keep explicit removal for wrong notes, checking identity and version. Cleanup uses separate user-only archive and restore operations, never delete. |

Add request/reply calls in `c6-tools/src/memory.rs` through the worker link.
An asynchronous `MemoryUpdate` alone cannot tell the agent a write was
refused. Call a shared validated command in a head transaction, deduplicate
retries by session and request ID and emit no second mutating event. Keep
`apply` for legacy events with realm and scope checks. Check old and new
scope, version and ownership inside the transaction for all writers. Preserve
settings guards, history and attribution. Incognito cannot write; serve reads
only with authorized transient context and no durable session or access log.

As in [knowledge](knowledge.md), keep memory out of the brief. The
[memex](memex.md) copy is derivative: enqueue ingest after commit, remove on
archive/delete and re-ingest on restore. Optional semantic search may suggest
IDs only; recheck scope, active state and version in records before returning
anything. Lexical reads work with no memex or a lagging index.

Realm settings: `memory.index_bytes` (8,000), `memory.pinned_bytes` (2,000;
zero disables), `memory.max_candidates` (2,000) and `memory.lint` (`refuse`,
with explicit `warn` and `off` modes).
Validate upper bounds (32,000, 8,000 and 10,000 respectively) and reserve at
least 512 index bytes and one candidate. Expose through settings operations.
Reuse `c6-ui/src/settings.rs` `MemorySetting` for metadata, pinning,
verification, archive/restore and reviewed cleanup. UI raw and Brotli size
and changes from the previous accepted build are tracked, not gated; size
growth does not fail a build. Shared-UI manifest and seal integrity checks
remain mandatory.

## What to keep

Default `session.memory` guidance:

> Save one durable fact or correction. Search first. Read the entry and check
> it against current evidence before relying on it. Update it with `replaces`
> rather than adding another copy. Remove wrong entries with `forget`.
> Explain why feedback matters and when to apply it. Don't copy code, git
> history or project instructions. Put progress, SHAs, run IDs and versions
> in work items, obligations or reports. Remember how to check CI, not the
> result of the last run.

Run deterministic checks at the head before committing `remember`:

- With lint on, refuse a completion phrase plus a revision, numbered run or
  release version, or a dense sequence of at least three such identifiers.
  Match bounded tokens, not arbitrary numbers. Return the matched reasons and
  suggest a report or a durable rewrite. A single mention of CI isn't a log.
- Compare active same-scope entries excluding the replacement ID. Flag equal
  normalized names or description token-set Jaccard ≥ 0.8 (at least four
  tokens each). Return candidate IDs and versions, suggest reading them and
  retrying with `replaces`. Allow an explicit distinct-fact explanation on
  retry for false positives. Never merge automatically. Disabling status lint
  doesn't disable duplicate checks. Serialize check and write to catch races.

## One review for existing notes

Run once at the user's request, per realm. Snapshot IDs and versions, excluding
package entries. Use a mockable model pass in bounded batches to propose
name, description and type and classify each note as durable fact, correction/
feedback, status log, duplicate or stale. Supply cross-batch duplicate candidates
from the same lexical matcher. Validate output against snapshot IDs and field
limits. Use the deterministic fallback on failure and flag for review. Never
rewrite a body just to backfill metadata.

Produce one private review document and one decision for its exact revision.
Show counts and each ID, scope, classification, reason, metadata diff and
action. Keep durable facts; show proposed feedback edits, mark stale for
verification, propose archive for logs. For duplicates show the surviving ID,
merged text, link changes and archived sources. Don't merge across scopes or
silently retire pinned or watcher-enforced standards; leave those for separate
review. No approval, no changes.

On acceptance check the manifest digest and all expected versions, apply in
one transaction and record the batch ID and before/after versions. A changed
row requires a new review; replay returns the recorded result. Exclude archived
rows from `enforced_by` as well as ordinary reads. Undo restores fields, links
and visibility from history as new versions, refusing to overwrite later edits.
Retry projection updates from the committed batch, not the model output.

## Importing accepted rules

`memory::import_rule` stores a feedback note and its realm-local provenance
key atomically. Use an immutable source ID. Replaying an import returns the
original note ID without changing later user edits or recreating deleted notes.

## Tests and landing

Use `Env`, a fixed clock and mock models. No live provider or real notes.

- Seed 631 synthetic entries with the relevant CI reference oldest. Assert
  it wins against newer reports in scope. Force each cap independently and
  together; check exact counts, stable ties, Unicode limits, pinned bodies,
  empty results and complete cursor traversal to a body-only match.
- Exercise start and refresh, real versus forged project labels,
  instance changes, ambiguous names, denied links, cross-realm replacements,
  incognito, legacy specs and stale memex hits. Capture native and Claude Code
  prompts and invoke both MCP reads with writes disabled.
- Test lint positives and negatives, near matches, concurrent creates, stale
  replacements and replay. Assert watcher links and attribution survive edits.
- Mock malformed backfill, reject, approve, conflict, retry and undo. Check
  history, projection repair and no archive via delete. Race promotion with an
  edit; assert one active rule and no duplicate prompt. Check catalog parity
  and UI size.

| Commit | Shippable boundary |
|---|---|
| 1. Index and retrieve | Schema and fallback reads, versioned writes, editable prompt, ranked index, budgets, catalog and tools in both runtimes. No bulk edits. |
| 2. Curate writes | Status lint, duplicate suggestions, explicit retry and race tests. |
| 3. Review existing notes | Opt-in backfill and cleanup proposal, archive, projection repair and undo. |
| 4. Promote feedback | Confirm a version-bound proposal and deliver the new rule to matching sessions. |
