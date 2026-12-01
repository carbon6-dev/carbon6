# Worker build leases and resource guardian

Build admission is opt-in: there are **no built-in command patterns**. A worker
without configured patterns runs its tools as before. The scheduler and guardian
are deterministic; neither calls a model. A reclaim notice can ask an existing
owning session to act through its ordinary notice-delivery policy.

## Classification and settings

Console-only `GET /api/v1/machines/{id}/build_slots` returns `{ "config": ... }`;
`PUT` to the same path replaces the configuration. Both use the same console
authorization as build-folder administration; agents cannot change admission
settings. Settings live in the worker's `build-slots.json`.

A minimal, synthetic configuration is:

```json
{
  "patterns": [
    {"command": "^compile-widget$", "namespace": "/workspace/output"},
    {"command": "^validate-widget$", "namespace": "/workspace/output"}
  ]
}
```

Patterns are regular expressions over the **whole shell script supplied to the
tool**, not a parsed executable name. They are not a security sandbox: configure
them to cover the project's actual scripts, wrappers and compound commands.
The default namespace, when omitted, is the session working directory. Explicitly
configure a shared output/cache directory when commands in different working
directories use the same storage. This slice locks one namespace per command;
choose a common containing namespace when several directories must be serialized.

Namespace paths must be absolute. Existing ancestors are canonicalized so aliases
share a lock; not-yet-created output directories retain the canonical ancestor's
identity. Unresolvable identities wait rather than getting independent locks.
Nested namespaces also exclude one another. Classification has a separate
explicit-namespace hook for project contracts; contract interpretation is not
implemented here.

Topology roles reuse this classifier. A role with `may_build: false` receives
a refusal naming the role before a classified command is queued or launched,
on both the built-in Bash path and the native Claude Code hook. A permitted
role still needs normal lease admission. This does not identify unclassified
builds or turn role capabilities into an operating-system sandbox; see
docs/topologies.md.

Other settings (all have defaults):

| Setting | Default | Meaning |
| --- | ---: | --- |
| `cores_per_slot` | 2 | CPU capacity per simultaneous command |
| `memory_per_slot` | 4294967296 | Initial memory estimate in bytes |
| `disk_per_slot` | 8589934592 | Initial disk-growth estimate in bytes |
| `memory_reserve` | 2147483648 | Memory headroom not available to new leases |
| `disk_reserve` | 2147483648 | Disk headroom not available to new leases |
| `warning_percent` | 15 | Forecast free-disk percentage warning |
| `warning_bytes` | 32212254720 | Forecast absolute free-disk warning |
| `critical_percent` | 5 | Observed free-disk admission floor |
| `forecast_secs` | 120 | Linear forecast horizon, maximum 3600 seconds |

Unknown fields, invalid patterns, relative namespaces, zero slot budgets and
invalid thresholds are rejected. A malformed settings file holds shell admission
until repaired; unreadable saved lease state is never overwritten as empty.

## Queue and lifetime

A classified local shell command returns a background task immediately, even
when the caller requested foreground execution. Its streamed tool output and
retained task output explain that it is queued, show its position and give an
approximate wait when prior duration measurements exist. Otherwise the estimate
is explicitly unavailable. The agent can continue other work. The task can be
stopped through the ordinary background-task controls. `notify: false` retains
normal inspection without an automatic completion notice. Foreground timeout
settings do not time out a queued build; use its background task to stop it.

Admission is FIFO, including resource waits, to avoid starving a large command.
Worker slots are the minimum of CPU, total-memory and available-disk budgets.
The relevant namespace's partition must also have sufficient headroom. Active
leases retain their full estimated memory and disk-growth reservations until
their process groups disappear; shared session/partition observations are not
credited against individual reservations. This deliberately double-counts some
current usage rather than under-reserving concurrent work. No namespace can
have overlapping holders. Missing CPU/memory telemetry holds admission. Returning
headroom or a released holder wakes waiters without model polling.

Disk telemetry is optional **per partition**, not a reason to wait forever.
When the sampler omits the worker-state or lease-namespace partition (for
example an overlay filesystem), admission uses the available CPU and memory
budgets and still excludes overlapping namespaces. That lease has no disk
headroom guarantee: its queue/admission output and Machines page visibly say
**disk headroom unknown**. Known partitions still enforce their disk budgets
and critical-space floors. Completely missing machine telemetry, unknown
memory/CPU capacity, invalid namespace identity, corrupt state or invalid
settings continue to hold admission. If disk telemetry returns, disk checks
resume for new admissions and growth estimates start at the first known sample;
unknown disk space is never treated as zero free space or a measured baseline.

Leases record command, namespace, owning session, start time and process group
in `build-leases.json`. The sampler releases a launched lease **only when the
entire process group is positively absent**, not when its leader exits or the
tool result returns. Permission and unknown-liveness errors retain ownership.
Detached shell processes retain their leases across worker restarts. A launch
that fails before creating a process releases its reservation.

Queue messages name the actual blocker: namespace (and its owning session),
memory (required and available GiB), disk headroom, or occupied slots (in use
and capacity). A FIFO wait behind another queued command is identified separately;
an idle machine is not described as having a busy slot.

An estimate larger than usable machine capacity (total memory minus reserve,
or the namespace partition's total disk minus reserve) cannot become feasible
by waiting. It is admitted **alone** when all active leases have exited. The
lease result and Machines display
"estimate exceeds this machine's capacity; running alone". New leases wait
until that lease exits. This exception bypasses the impossible estimated budget
and derived slot count, not namespace exclusion, positive CPU availability,
memory reserve, known disk reserves/critical floors, worker-state critical
headroom, or the unknown-disk policy. It is admission control, not a guarantee
that a command will fit or an operating-system resource limit.

The saved state stores bounded estimates (up to 4096 exact command/namespace
pairs). Each estimate is the maximum of the **last three observed runs**, for
memory, partition growth and elapsed duration. Missing telemetry is not a
measured zero: only runs with a process-group RSS observation and known total
RAM advance the memory window, and only runs with observed namespace disk
headroom advance the disk-growth window. A legacy estimate becomes one
observation and ages out after three new runs, rather than remaining a permanent
floor. Memory uses only members of the lease's recorded process group, from
the sampler's existing process-table pass, excluding unrelated session processes.
Summed process RSS can still double-count shared pages (it is not PSS), so each
recorded memory observation and estimate is clamped to total machine RAM. Disk
growth remains a conservative partition-wide signal; unrelated writes can inflate
it. Samples can miss short peaks, and descendants leaving the recorded group
are outside this measurement.

Use **Reset estimate** beside a lease on Machines to forget its exact
command/namespace estimate on the running worker. The console API forwards the
operation to the manager under its admission lock and persists it immediately.
The console-only endpoint is
`POST /api/v1/machines/{id}/build_slots/reset_estimate`, with JSON
`{"command":"compile-widget","namespace":"/workspace/output"}`; both exact
key fields are required. Agents cannot reset admission estimates.
Queued matching commands revert to configured initial budgets and are woken.
An already-active matching run retains its safety reservation, but its old peak
is not learned again at completion; subsequent runs learn normally. Reset does
not discard active leases or namespace ownership. Manual edits to
`build-leases.json` while the worker runs are **unsupported**: the manager owns
that file in memory and rewrites it on observation. Stop the worker before any
manual repair, and preserve live holder ownership.

## Native Bash and the exec wrapper

Local worker sessions also expose the **same lease manager** over a private
Unix socket, `lease.sock` in the worker state directory (mode `0600`, inside the
private state directory). The endpoint is local and same-user, like the worker's
other local execution facilities; it is not a sandbox or a remote network API.
The worker holds its state-directory lock before replacing an old socket.
Unix socket path-length limits apply; an overlong state path requires a shorter
worker state directory, rather than starting a worker without this endpoint.

`c6w lease run [--namespace N] -- <command…>` waits for admission, then **execs**
the supplied argv without shell re-parsing. For example:

```sh
c6w --state-dir /worker/state lease run --namespace /workspace/output -- /workspace/compile-widget
```

Explicit wrapper invocations always request admission, even for an unclassified
command. An omitted namespace uses its classified namespace, or otherwise its
current working directory. The wrapper prints queue position and the learned
ETA (or explicitly unavailable estimate) to stderr every second while waiting.
Stopping a queued wrapper closes its connection and removes its ticket. A
granted wrapper owns a separate process group before exec; its reservation
survives socket loss or a worker restart, and is released by the normal sampler
only after that whole group is absent. Reaping/release can lag command exit by
the sampling interval. If the endpoint is unavailable, the command does not run.

Worker-launched local tools inherit `C6_LEASE_SOCKET` and `C6_LEASE_SESSION`.
Outside a session, the wrapper defaults to the selected worker's state directory
and a `local-wrapper` owner label. That label is not an agent session and cannot
receive reclamation notices. Known session secrets are redacted from saved
command descriptions; do not put literal credentials in standalone wrapper argv.

For local **Claude Code Bash**, carbon6 adds a command `PreToolUse` hook to the
process's `--settings`, preserving existing hooks and leaving `~/.claude`
untouched. The hook asks the socket endpoint to classify the original Bash
script using current settings. Unclassified commands return empty hook output.
Classified commands use the documented JSON output fields
`hookSpecificOutput.hookEventName: "PreToolUse"` and
`hookSpecificOutput.updatedInput.command` to replace the script with an exec of
the lease wrapper followed by `/bin/bash -c` and the original, shell-quoted
script. Other Bash input fields are retained; the hook does not grant permission
with `permissionDecision`. The original script runs in a fresh Bash process,
with inherited environment/cwd, not undocumented provider shell state.

The documented hook interface was checked against the installed CLI
`2.1.314` and the official Claude Code Hooks reference. A read-only, bounded
`--version` probe permits input updates only for that version or newer. This is
a conservative known-supported floor, **not** a claim that older versions lack
the feature. Older, unknown or unresponsive versions are blocked (hook exit 2)
with the exact wrapper invocation to run instead. That canonical invocation is
recognized as a single wrapper command so broad classifiers do not recursively
wrap it. Endpoint/protocol failures also block, with an internal hook deadline
shorter than its configured CLI hook timeout. No paid model call is involved.

Carbon6's own shell tools retain their in-process admission path; do not wrap an
already-classified carbon6 shell-tool command a second time. Both paths share
the worker queue, namespace locks, settings, saved holders and learned estimates.
New lease environment defaults change the existing launch fingerprint; held
Claude Code processes adopt the hook through the normal safe replacement
barrier, not by changing a running CLI's settings retroactively.

A remote shell can use this wrapper **only if `c6w` and a running local worker
endpoint are installed on that target**. Select that target's state directory
or `C6_LEASE_SOCKET`; do not forward the originating machine's socket path.
If no target-side wrapper/worker exists, remote commands remain uncovered.
There is no automatic target installation, SSH hook injection or cross-machine
lease accounting in this slice.

The current inventory sample exposes slots and queued/running leases on Machines,
with command, namespace, session link and age. Session tool results expose the
queue and completion. Lease attribution is filtered to the caller's realm, just
like attributed process usage; compacted history retains the latest lease
snapshot, not a synthetic peak combination. Capacity changes produce a quiet
session notice and recompute slots.

The throughput watcher can flag a **possible serial build chain** when a
recorded integration build matches a running lease by session and command,
and adjacent Machine samples show the entire machine below 25% CPU for more
than half the build's elapsed time. It also requires the time-weighted average
over the observed intervals to be below 25%. Machine-wide CPU bounds the
build's CPU usage from above; it is not a per-lease counter. Queued leases,
missing samples, indeterminate lease matches and long gaps do not count as
low CPU. The signal is evidence for a human-reviewed topology proposal, not
proof of a serial dependency or a change to lease admission.

## Guardian and cleanup

The guardian forecasts disk and memory from successive samples. It independently
tracks build-folder growth during the existing bounded maintenance scan. Forecasts
warn; observed critical disk or memory headroom holds new leases and new
subagents. Existing work and existing subagent continuations are not canceled.
Unrelated sampled partitions are excluded from worker-wide guardian admission.

At warning level, each attributed session receives **only its own folders**,
sorted by last use and size, including sizes, last-use timestamps and active or
partial flags. Shared folders appear for each owner. The editable `machine.reclaim`
prompt asks the session to check what is still live and delete only what it no
longer needs. Delivery is once per session per pressure episode and uses normal
automatic-notice guards, not a bypass of spending or loop protection.

Managed, unattributed output is considered only inside the worker's own storage,
under the existing cleanup policy: a complete scan, worker-wide quiescence,
fresh attribution and the configured archive grace remain mandatory. Recognized
unreferenced managed output starts that grace at its observed last modification.
No source directory, active output, partial inventory or symlink is authorized
for automatic deletion. External or uncertain unowned folders become a grouped
cleanup follow-up card in the console. A card is not permission to delete.

Maintenance retains its existing five-minute cadence and bounded scanner. It
does not recursively investigate the user's entire home or arbitrary foreign
storage; unknown folders outside scanned/attributed scopes remain unknown.

## Boundaries and recovery

This slice covers the worker's own local shell tools and their profile adapters,
local Claude Code Bash through its documented hook, and explicit target-local
wrapper invocations. Other provider-native execution tools are not intercepted.
Remote commands without a target-side wrapper/worker remain uncovered. It does
not parse arbitrary shell scripts to discover output-directory overrides or
enforce a contract's role policy.

An interrupted launch with no recorded process identity remains held, rather
than guessing it is safe to run a second writer. Likewise, corrupt persisted
lease data requires operator review. Verify held-process/journal ownership before
repairing state; never discard a lease merely to clear a queue. Queued tasks
whose worker dies before launch are not automatically replayed; the owning
session's existing task-loss recovery reports their loss.

Tests use synthetic command strings, fake samples, injected clocks and injected
process-group liveness. They cover namespace exclusion and visible waiting,
learned memory headroom, holder death and restart, disk critical/recovery,
capacity changes, canceled waiters, opt-in classification, corrupted state,
ownership-separated reclaim plans, orphan cleanup policy, foreign cleanup cards,
forecasting and notice deduplication. Shell tests cover a visible cancelable
queued task; console route tests cover authorization and forwarding. Socket
tests cover wrapper waiting and post-release execution with a synthetic shell
command. Stand-in Claude Code scripts cover hook installation, classified input
rewriting, unchanged unclassified input, and unsupported-version fallback. No
model evaluation or real build is needed.
