# Inspect context

Open **Inspect context** from the session menu. Select a request to see the prompt, its named sections, messages and tools. Choose **Compare** on another row for the first observable change. This is a cache diagnostic, not proof of eviction. **Raw** reconstructs the final provider JSON, not its whitespace or HTTP headers. For Claude Code, only the launch context and input lines sent by carbon6 are available, not the CLI’s private provider requests.

`sessions.requests {id}` lists recorded calls newest first. `sessions.request {id, request_id}` also returns `body`. Both require session read access. A disconnected worker returns “worker offline”; an expired or moved body is unavailable rather than reconstructed from the transcript.

The worker observes the last POST after adapter fallbacks. Retries are one logical request. The usage event carries a manifest of SHA-256 references, connection, model, effort, time and the journal prefix at dispatch; compaction or trimming can omit events within that range. Calls without a usage event have no head index entry. The head retains the index alongside usage; only the worker stores deduplicated body parts. Transport credentials and headers are excluded; image, native file and signed reasoning blocks become hashes. Normal prompt and tool text can still contain sensitive data. Incognito sessions are excluded.

Set `C6_INSPECT_DAYS` on the worker (default 30; 0 disables capture). Startup deletes expired references and then parts with no remaining references.
