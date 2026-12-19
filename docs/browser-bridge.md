# Browser bridge: the user's running Chrome

This prototype is separate from `browser`, which launches an isolated browser.
Chrome 136+ ignores remote-debugging switches on the default data directory.
Instead, the user installs a Manifest V3 extension in the profile they want to
share. No debugging port, profile copy or cloud browser is involved.

## Try it on macOS or Linux

1. Run an enrolled `c6w run` as the desktop user. Use the same state directory
   and a stable absolute location for the binary when installing the host.
2. Open `chrome://extensions`, enable Developer mode, choose **Load unpacked**,
   select `extensions/chrome` and copy its 32-character ID. Pin the extension.
3. Run `c6w browser install --extension-id ID` with that ID. For a custom state
   directory put `--state-dir PATH` before `browser`. Reload the extension.
   Reinstall after moving the binary or changing the extension ID. The installer
   writes `dev.carbon6.browser.json` inside `NativeMessagingHosts` under
   `~/Library/Application Support/{Google/Chrome,Chromium}` on macOS or
   `${XDG_CONFIG_HOME:-~/.config}/{google-chrome,chromium}` on Linux. It pins
   one origin and a private launcher in `STATE/browser-bridge`.
4. Start a non-incognito managed-loop or Claude Code session on that worker.
   In the realm's **Settings → Browser**, turn on **Enable browser access** and
   save the policy from your signed-in browser. Access defaults to disabled,
   including saved policies from the grant-based prototype. Only trusted
   user-started conversation trees qualify; mail, chat, trigger, watcher and
   realm-token starts never qualify. Start a new turn after enabling. For Claude
   Code, use automatic tool selection or include the desired `browser_*` names
   in the manually selected tool list.
5. Ask for `browser_tabs` list, then open `https://example.org`, attach, read,
   snapshot and screenshot it. Check the group, debugger banner and badge.
   For an existing tab, select the session in the popup on that tab and choose
   **Give this tab to session**. Listing only shows leased tabs. Try another
   tab ID without handing it over: access must fail.
6. **Stop all control** in the popup revokes leases and pauses new requests
   until resumed. It does not undo actions already dispatched or close tabs.
   Disable realm browser access after testing. Remove the extension and both host manifests
   to uninstall. The head's `browser_audit` table should show action, session,
   realm, time, origin when applicable and outcome, not page contents.

## Routing and trust

The worker advertises `browser_bridge_v1` and `browser_profile:<profile>:<version>`
in the existing Hello capability list and reconnects when attachment changes.
The profile is a local pseudonymous label (Chrome does not expose the profile
directory name here), and the browser version comes from the user agent. Only
one profile is served at once. Chrome launches `c6w browser-host` over stdio;
the host checks the caller and relays to a same-UID Unix socket (0600 in a
0700 directory). Only the worker contacts the head. This trusts the OS user,
including other software and shell tools running as that user, not merely the
extension. Do not put untrusted agents with shell access on this machine.

The worker uses existing session RPCs and capability strings; there are no
protobuf fields or tag changes. `session.browser.policy` checks eligibility;
`begin` rechecks the actual session, worker, archive state, trusted root and enabled realm policy and inserts
an audit row **before** dispatch. `finish` updates only its pending row. A null
outcome means unknown, not safe to retry. Audit metadata is minimal, but tool
responses (including screenshots and URLs) can enter model context and logs.
Claude Code gets the same tools via the session's `mcp__carbon6__*` registration,
including screenshot image blocks. Its launch tool list changes with eligibility;
an already running process cannot bypass the per-call check. Remote workers cannot
borrow this connection. Explicit remote routing is future work.

The private wire is little-endian u32 length plus JSON. The extension introduces
itself with `{profile,version}`. One request at a time carries `id`, `method`,
`params`, `session`, `worker`, and current `policy`. Replies carry `id`, `result`,
`error`, `origin`. Large replies use ordered `{id,index,chunk,last}` frames;
each frame is at most 1 MiB, reassembly at most 32 MiB. Disconnect clears leases.
Actor exit releases the session; while idle the worker rechecks authorization
every ten seconds for archive or policy disablement. A request already in flight
can finish. The popup is the immediate local stop.

## Tools and boundaries

* `browser_tabs`: list, open, focus, close. Only created tabs in their original
  session group or explicit popup handovers qualify. Dragging an unrelated tab
  into the group does not confer a lease. Incognito is excluded at both ends.
* `browser_attach` uses debugger protocol 1.3; `browser_detach` releases the
  lease. `browser_snapshot` exposes bounded AX roles/names and backend-node refs,
  excluding values and editable descendants. Re-snapshot after navigation.
* `browser_read` extracts top-level text, links and form metadata, not submitted
  values. `browser_screenshot` returns JPEG. Neither is a secret scrubber.
* `browser_act`: click, type, select, press, scroll or navigate. `browser_wait`:
  selector, completed navigation or observed network idle, with a timeout.
  `browser_eval` is absent unless explicitly enabled; it runs page JavaScript.

Realm settings (`GET/PUT /api/v1/settings/browser`) are `enabled` (default false),
`deny`, `readOnly` and `eval`. Changes require your signed-in browser, never an
agent or token. Case-insensitive whole-host globs use `*`; include both apex and
subdomains. Deny wins. Defaults heuristically exclude banking, vault/password
and admin hostnames; they cannot identify every sensitive site. Read-only
prevents active commands, not side effects from loading a page. Checks apply
to top-level and pending URLs and explicit navigation targets, not to every
subresource, frame, redirect or race with user navigation. Screenshots can
contain embedded content. Do not rely on this as a network sandbox.

## Choices and next steps

A Playwright MCP extension bridge would add another server and consent model;
a direct extension-to-head WebSocket would need separate credentials, exposure
and routing. A debug profile would lose existing tabs and logins. OS automation
depends on focus and screen layout rather than Chrome tab identity.

1. Prototype: unpacked extension, native host, local tools, trusted-start checks, audit,
   basic handover and policy controls. Rust tests live alongside the bridge,
   tools and head authority; JS fakes: `node --test extensions/chrome/bridge.test.mjs`.
2. Refine consent, handover and rule editing, including clearer per-origin state.
3. Carbon6 secrets and form filling with per-site policy. Do not supply secrets now.
4. Package, install and surface connection/profile status in Machines.
