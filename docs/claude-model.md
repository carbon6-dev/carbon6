# Claude CLI in the carbon6 loop

Edit a Claude Code connection in Settings, check **Tool profile: claude-model**, and save. Uncheck it to return to Claude Code's own runtime. The default remains unchecked. The connection's local transport selector (`local` or `local:claude-model`) travels in the existing credential grant. No database upgrade is needed.

The worker checks the selection before a top-level turn. An existing native session converts at a quiet boundary. The conversion records the new runtime snapshot but reconstructs history from journal blocks, not the textual handoff summary. An API/model switch within carbon6's loop keeps the tool set and prompt and records a plain `ModelSwitched`. Delegated Claude Code sessions still use the native runtime.

## Worker lifecycle

`ClaudeCli` implements `c6_llm::ModelClient` in `c6-worker`, alongside the linked model client. This keeps executable discovery, credential grants, process groups, the journal and Unix sockets out of the agent library. The session writer owns a single warm slot. The CLI runs in a private working directory, not the tool workspace. It gets the assembled prompt, no built-in tools and only the explicit MCP catalog. The managed token is a child environment override, never a worker environment change. The registry runs through `env -i`. This is not isolation from other processes with the same OS identity.

`c6w claude-registry` lists schemas and opens one Unix connection per call. The socket lives under a fresh private launch directory in `/tmp` to keep its pathname short. Each call waits for a result. An assistant tool step is accepted only when the IDs, names and inputs match. The normal agent loop logs decisions, dispatches, runs tools and records results before the next model request releases those sockets. A cancelled stream drops its reader and kills the process group; a cancelled tool step closes the slot at turn exit. Results with no matching live socket cannot be released to another call.

The cursor covers the request sequence, projected history fingerprint, prompt, tools, model, effort and credential revision. A matching warm process sees just the new input. A cold resume also requires the native file digest to match. Otherwise a fresh UUID identifies a linked JSONL projection and a quiet transcript notice says **Claude rebuilt from transcript**. The existing Anthropic block encoder preserves signed and redacted thinking, not other providers' reasoning. Inspect context shows the adapter input, not a capture of CLI network traffic.

Set `C6_CLAUDE_MODEL_IDLE_MINUTES` (default 60) and `C6_CLAUDE_MODEL_PRESSURE_MINUTES` (15) on the worker. Running background tasks postpone eviction. Native JSONL files are disposable; removing them forces a rebuild.

## Qualification and troubleshooting

First use checks the SHA-256 of the resolved CLI executable. The worker runs the CLI with temporary HOME and config, a dummy API key and a loopback Anthropic endpoint. The probes check tool results, resume, synthetic replay, parallel calls and cancellation with a parked call. This redirects inference and disables nonessential traffic; it is **not** an OS network namespace. A failed probe leaves the native runtime selected and records a transcript notice. The atomically replaced `claude-model-v1.json` in the worker data directory retains two passing digests and a failed verdict. Remove that manifest while the worker is stopped to force requalification.

The deterministic worker test `claude_model::tests::worker_registry_round_trip_through_turn` substitutes a stream-JSON executable and re-enters the registry in a child test process. It needs Python 3, no account or external service.
