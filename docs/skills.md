# Skills

A skill is a named set of reusable instructions. Give it a short description of **when** to use it and put the actual procedure in the body. Settings → Skills edits one entry at a time. Disable a skill to keep its history accessible without advertising it.

## Scope and delivery

All `applies_to` labels must match. Empty means the whole realm. Use `project:<id>` for verified project membership and `template:<name>` for sessions started from a template. The normal [realm](os.md) and [app instance](apps.md) overlays apply before label selection; matching entries with the same name compete by specificity. The editor lists local entries separately from inherited ones.

The head supplies the definitions. Native profiles, Codex/ChatGPT and Claude Code get an index of applicable names and descriptions, subject to tool restrictions. `Skill` or `load_skill` returns the body on demand. Claude Code uses appended system instructions and `mcp__carbon6__load_skill`, independent of its own plugins and skills. Nothing is installed in `~/.claude`. Carbon6 subagents use their own runtime context; Claude Code's own agents share its MCP server.

## Proposals and history

Agents use the existing `carbon6` tool (`Carbon6` on Claude profiles). For example:

```json
{"op":"skills.propose","input":{"body":{"expected_version":0,"reason":"Keep the recurring checks together","skill":{"name":"review","description":"Check a release before publishing","body":"Read the release checklist and report missing items.","applies_to":["template:release"]}}}}
```

Use `skills.list` (`GET /api/v1/skills`) to read current versions and history. `skills.propose` (`POST /api/v1/skills/propose`) takes a full `skill`, `reason` and `expected_version`: zero creates, otherwise the version identifies the record even if its name or scope changes. Optionally include `previous` for an additional equality check. To remove, send the unchanged skill with `remove:true`. `skills.restore` (`POST /api/v1/skills/restore`) takes the earlier `version`, current `expected_version` and a `reason`, and creates a new revision of the same record. Versions are opaque integers, not consecutive per skill. The optional `realm` query selects the local list within caller permissions.

Skill proposals follow the [agent write rules](agent-actions.md#1-the-rule). Pending changes appear in Settings → Skills and Decisions. Approval cannot overwrite a subsequent edit. The head records author, time and reason; the legacy list API remains available. Already-authorized head code can call `skills::apply(pool, realm, by, &SkillProposal)`; it does not request approval itself.

## Usage

Settings shows the last successful load and a rolling 30-day count across versions. A retained session's load records the session, event sequence, time, name and version from the loader, then the turn's end reason. Journal retries do not count twice. App-only or older unversioned bodies use version zero and aren't attributed to a local record. Incognito journals are not persisted. A completed turn does not imply user acceptance.
