# Releases and CI

Status: built (2026-10-15); reworked 2026-10-23 so packages are built once per commit and a release publishes them as soon as its commit is green.

## 1. Goals

- **One command cuts a release:** `make release BUMP=minor` pushes a release commit. CI does the rest: tests, every package, smoke tests, then the tag, the GitHub release and the Homebrew tap.
- **Built once, published in minutes.** Every push to `main` builds its packages while its tests run. A release commit is tagged and published from those same packages as soon as all of it is green, without rebuilding them after tagging.
- **CI runs what you run.** Each workflow step is a make target or a script under `packaging/`, so any CI failure can be reproduced with the same command on your machine.
- **Every change is tested** on Linux, on every push to `main` and every pull request. macOS tests run for platform-sensitive changes, nightly, manual runs, releases and version tags (docs/testing.md).
- **Nothing half-done.** A release that fails before its tag leaves nothing behind. One that fails in CI publishes nothing, and the fix is a new patch release.

**Not goals (for now):** an apt repository (so `apt upgrade` would find new versions), signed packages, Docker images on a registry, Windows.

## 2. Workflows

| Workflow | Runs on | Does |
|---|---|---|
| **CI** (`.github/workflows/ci.yml`) | every push to `main`; or by hand, as a dry run | the tests, the packages, and for a release commit the tag and the publication (§4) |
| **Test** (`.github/workflows/test.yml`) | pull requests, from CI, version tags, nightly and manual dispatch | Linux checks and workspace tests; macOS workspace tests when selected or forced, and Linux under load when selected (docs/testing.md) |

**Toolchain:** the Rust version is set in one place, `rust-toolchain.toml`: rustup uses it for local builds, CI installs it through `.github/actions/rust`, and the Makefile passes it to the Docker builds (`RUST_VERSION`). Trunk's version comes from `docker/Dockerfile` (`TRUNK_VERSION`). So local, CI and Docker builds match.

**UI transfer size:** Trunk's `post_build` hook runs `scripts/precompress-ui.sh`
against `TRUNK_STAGING_DIR` before publishing `dist`. It writes Brotli quality-11
`.br` sidecars for WASM, JS, CSS and HTML, leaving originals intact. Thus direct
`trunk build` / `trunk serve`, `make ui`, `make build`, native deb/brew packaging
(both depend on `build`), and both Docker build stages share the same step.
CI's Trunk setup and both Docker toolchains install the Brotli CLI; local builds
need it too. A missing compressor fails the build rather than shipping an
uncompressed release. `sh scripts/precompress-ui.sh [dist-directory]` can also be
used by size checks; an absent dist directory is a no-op. Test with
`sh scripts/test-precompress-ui.sh`.

**One UI per CI run:** the early `ui` job on Ubuntu 24.04 runs `make ui` once,
reports `scripts/ui-size.sh`, then uploads `ui-dist`. Edge, dry-run and release
builds all select the full `ui-release` profile (fat LTO, one codegen unit).
Both Linux architectures and macOS download the very same bytes into
`crates/c6-ui/dist`, including every Brotli sidecar. Native packaging no longer
installs or runs Trunk. `c6-head`'s rust-embed derives its assets from
`../c6-ui/dist`; its build script watches that directory but never builds it.

`C6_UI_PREBUILT=1` makes the `ui` Make target **verify instead of build**.
`scripts/ui-artifact.py` checks a sibling `ui-manifest.json` (outside the embedded
directory), matching the checkout's full commit, `UI_CARGO_PROFILE`, exact file
set and SHA-256 of every file. Missing HTML/WASM/sidecars, symlinks, a missing
manifest, stale extra files or changed bytes fail closed, with no Trunk fallback.
The head build script repeats verification when prebuilt mode is enabled,
including when invoked directly through Cargo. Without that opt-in, local
`make ui`, `make build` and packaging keep rebuilding the UI as before.
Both package builders reject placeholder mode and scan their input binaries
before packaging. After packaging they inspect **every** `.deb`/`.tar.gz`
payload (including bottles), rejecting the placeholder sentinel in member names,
link targets or bytes. In prebuilt mode each packaged `c6h`, after any stripping,
must contain every sealed identity/Brotli asset's exact bytes. This relies on
rust-embed's uncompressed `include_bytes!` storage, not runtime decompression.
The manifest is reverified before these checks; a missing head or empty package
set also fails. The checks need Python 3 (included in the Docker deb toolchain).
Publishing downloads only package artifacts, not `ui-dist`. Guard regressions
run with `python3 scripts/test-ui-artifact.py` (also run in the UI job).

This shares built assets, not source analysis: Test's wasm clippy remains
independent and unchanged. Packaging jobs now wait for `ui`, so their shorter
durations do not equal end-to-end savings; the single UI build remains on the
critical path. Artifact transfer and hashing add overhead, and the shared job
is a dependency for all packages. Raw WASM and Brotli size are tracked, not
gated, for this same profile, including edge. The report prints byte counts
and deltas against the previous successful main build's downloaded UI artifact.
If that artifact cannot be retrieved, it explicitly labels its fallback to the
recorded accepted build (73967bb6: 12,948,602 raw / 3,199,549 Brotli bytes).
Local reports can select a comparison with `UI_SIZE_PREVIOUS_DIST` and identify
it with `UI_SIZE_PREVIOUS_COMMIT`. There are no ceilings or growth-approval
rules. Unavailable measurements do not fail CI. Manifest/seal, compression
completeness, provenance and packaged-asset integrity checks still fail closed.

The head embeds originals and sidecars. It negotiates `Accept-Encoding` qvalues,
explicit exclusions, wildcards and identity, serves Brotli only when acceptable,
and sends `Vary: Accept-Encoding` even for the original representation. MIME and
fingerprinted immutable caching are based on the original path. API JSON uses
tower-http's streaming Brotli/gzip compression; event streams, WebSockets and UI
assets are not dynamically compressed. Native executable settings are unchanged.

**Repeat visits and terminal assets:** embedded assets include an ETag from
rust-embed's SHA-256 metadata (no runtime body hashing). Non-fingerprinted assets
remain `no-cache`, so the browser revalidates them; matching `If-None-Match`
returns an empty 304 with ETag, cache policy and `Vary` intact. Weak tags, lists,
wildcards, HEAD and distinct Brotli/identity representation tags are supported.
Fingerprinted assets retain their year-long immutable cache policy.

The HTML's helper scripts are deferred. xterm JS, fit addon and CSS are fetched
only when a terminal view opens, once per successful asset per page. Concurrent
opens share loading; failed assets can be retried by closing/reopening. Until
loading succeeds, the Rust view does not create xterm or attach the PTY socket.
Closing a view aborts its pending attachment, and disposes the active observer
and terminal before dropping callbacks. Loading failures display a UI error
instead of trapping. Test the loader with
`node --test scripts/test-terminal-assets.cjs`, and HTTP behavior with
`cargo test -p c6-head assets::tests`.

## 3. Versions

- **Semver.** `make release BUMP=patch|minor|major` (default `patch`), or `VERSION=x.y.z`. The first release is `0.2.0` (`make release BUMP=minor`): `0.1.0` has been the unreleased development version.
- **One version for the workspace.** Every crate has `version.workspace = true`, so a release sets `[workspace.package] version` alone. `c6_core::VERSION`, which workers send to the head and which database upgrades record, is that version.
- **Tags:** annotated, `v0.2.0`, made by CI on the release commit once it is green (never by hand).
- **Package versions:**
  - for a release commit: `0.2.0` (deb and brew alike);
  - between releases: `0.2.0+git<commit time>.<commit>` (deb) and `0.2.0.<commit time>` (brew).

  Both sort after `0.2.0` and before `0.2.1`, so upgrades go the right way. The Makefile picks the plain version when `HEAD` carries `v<crate version>`, or when `RELEASE=1` (CI building a release commit before tagging it).

## 4. Cutting a release

`make release [BUMP=… | VERSION=…]` runs `packaging/release/release.sh` on your machine:

1. **Checks:**
   - on `main`, with a clean tree, at `origin/main`;
   - the version is newer than the current one;
   - its tag doesn't exist.
2. **The release commit:**
   - sets the version, and refreshes `Cargo.lock` offline;
   - puts a new section at the top of `CHANGELOG.md` (§5);
   - commits `Release 0.2.0`.

   A failure along the way puts everything back.
3. **Push:** asks first (`YES=1` skips the question), then `git push origin main`. Not pushed, the commit stays local; `git reset --hard HEAD~1` undoes it.

Pushing it is the release. **CI** runs for it as for any push to `main`:

| Job | Runner | Does |
|---|---|---|
| meta | ubuntu-24.04 | the version, whether this is a release commit (`Release <version>`, not tagged yet), and whether its code was already tested (below) |
| test | Test workflow | Linux suite, selected macOS and Linux under-load coverage; releases always run both normal platform suites |
| ui | ubuntu-24.04 | build the UI once with full `ui-release` optimisation, check its size, and upload the assets plus commit/profile/SHA-256 manifest |
| linux | ubuntu-22.04, ubuntu-22.04-arm | `make deb-test`: the .debs and `carbon6-<v>-linux-<arch>.tar.gz`, built on Ubuntu 22.04 itself (its glibc is the minimum) with the cargo cache, then installed under systemd in a container, run, upgraded and removed |
| macos | macos-15 (Apple Silicon) | `make brew-test`: bottles and binary tarballs, with the cargo cache, then installed from a scratch tap, the head started with `brew services`, a worker attached, stopped with SIGTERM |
| publish | ubuntu-24.04, only for a release commit, after all the others | tags `v<version>` on that commit, then `packaging/release/publish.sh` (§6) on the packages the other jobs built |
| edge | ubuntu-24.04, for any other green push to main | `packaging/release/edge.sh`: the rolling `edge` pre-release, replaced with this commit's packages and a signed `release.json`, for machines on the edge channel (docs/updates.md §3a) |

The UI, tests and native package jobs start in parallel after `meta`. Native
jobs restore their release cache, then `make build-before-ui` builds the **entire
final native package graph**, including `c6-head` and `c6h`. Both phases expand
the single `NATIVE_BUILD` Makefile variable: identical Cargo command, package
selection, features, release profile, inherited target/environment and
`C6_BUILD_VERSION`. Selecting fewer workspace roots in the early phase changes
Cargo's feature unification, invalidating otherwise reusable dependencies.

The early phase creates a minimal `dist` containing `index.html` and
`.c6-ui-placeholder`, both bearing a fresh UUID run token. Only this phase sets
`C6_UI_PLACEHOLDER=1` and overrides `C6_UI_PREBUILT=0`; the head build script
accepts only the exact placeholder file set/token in that mode. Placeholder and
prebuilt modes are mutually exclusive. Normal builds reject the sentinel too;
prebuilt verification rejects it even if someone tries sealing it into a manifest.
These early binaries are explicitly **not shippable**. Packaging refuses the
placeholder flag and scans the binaries themselves, even without prebuilt mode.

Each native job then polls this run's jobs and artifacts every 20 seconds, for
at most 45 minutes (`scripts/wait-ui-artifact.py`, with `actions: read` only).
A failed/cancelled/skipped UI job fails the wait immediately. API errors,
ambiguous/expired artifacts, or timeout also fail closed. Pagination is handled.
`upload-artifact@v4` makes its immutable upload available through the REST API
as soon as upload finishes, without waiting for job/workflow completion (see
the action's README, “Improvements”, item 2). The download uses the exact
artifact ID returned by the poll, from this repository and run, not a previous
run or a moving name. A rerun may reuse this run's existing sealed artifact;
its commit/profile/file set/hashes must still verify.

Before download the job removes the entire placeholder dist and old manifest,
so downloading an artifact cannot merge real files with placeholder leftovers.
After download, `ui-artifact.py verify` checks the commit, full `ui-release`
profile, complete file set and SHA-256 hashes. `C6_UI_PREBUILT=1` stays set:
the existing `make deb-test` / `make brew-test` and `c6-head` build script verify
again, with no UI rebuild fallback. The head build script watches the dist
directory recursively, explicitly watches each entry, and tracks both mode flags;
replacing the dist and leaving placeholder mode deterministically invalidates the
embed. Only `c6-head` and its dependent `c6h` should recompile in the second
phase; CI logs must confirm this (not a guarantee of Cargo's cache behaviour).
The early head/link work is deliberately discarded; this trades that extra work
for an unchanged feature graph and moves all other native work before the UI.
These rebuild `c6-head`/`c6h` with the real UI and run the
same package smoke tests as before. Native jobs have a 90-minute overall limit
to accommodate the bounded wait plus compilation. `publish` and `edge`
explicitly require the UI job, tests and both native jobs to succeed, so even
a UI post-upload failure blocks publication. Intel Macs are not built (since
0.3.10).

**Release coverage always runs.** A release commit normally changes only the version (in `Cargo.toml` and `Cargo.lock`) and `CHANGELOG.md`. `meta` still records whether the code already passed CI before that version bump, but this does not skip release tests: Linux and macOS coverage both run, and publication waits for success. The packages are rebuilt too, since the version is compiled into them.

**Dry run:** started by hand (Actions → CI → Run workflow, or `gh workflow run ci.yml`), it tests and builds `main` and keeps the packages on the run. `publish` is skipped.

## 5. Changelog

- **`CHANGELOG.md`, newest first.** Each release adds a section: `## 0.2.0 (2026-10-15)`, then one bullet per commit since the previous tag, its one-line message as written.
- **Release commits are left out** of the list.
- **The first release lists every commit** since the start of the repository.
- **The same section is the GitHub release's notes.**
- **Preview:** `make release-notes` prints the next section without changing anything.

## 6. Publishing

`publish.sh <version> <dir>` runs in CI's publish job, on the packages the other jobs built:

1. **The formulas,** written by `packaging/brew/formulas.sh`:
   - one per binary, for Apple Silicon (`depends_on arch: :arm64`);
   - with a bottle for each;
   - downloading from `https://github.com/carbon6-dev/carbon6/releases/download/v<version>/`.
2. **`SHA256SUMS`** of every file, and **the notes:** the version's section of `CHANGELOG.md`.
   Also **`release.json`**, signed into `release.json.sig` with the secret `RELEASE_SIGNING_KEY` (`manifest.sh`). Without the secret it is unsigned, and machines don't update themselves to that release.
3. **The GitHub release** `v<version>`, with the files below. If the release already exists (a re-run), missing files are uploaded.
4. **The tap:** the formulas are committed to `carbon6-dev/homebrew-carbon6`, so `brew install carbon6-dev/carbon6/c6h` works and `brew upgrade` finds new releases.
   - This needs the repository secret `TAP_TOKEN`: a fine-grained token with *Contents: read and write* on the tap repository only.
   - Without the secret, the formulas are only attached to the release, and the run says so.

The files on a release:

| File | What it is |
|---|---|
| `c6h_<v>_amd64.deb`, `_arm64.deb` (and `c6w`, `c6`; `c6m` until 0.2.2, since the memex is part of the head) | Ubuntu packages with systemd units, for 22.04 and later |
| `carbon6-<v>-linux-amd64.tar.gz`, `-arm64` | the four binaries, for Linux without packages. For Claude Code OAuth tokens install both sandbox dependencies separately on the head and workers (`sudo apt-get install -y bubblewrap socat`). |
| `c6h-<v>.arm64_big_sur.bottle.tar.gz` (and the others) | Homebrew bottles for Apple Silicon, macOS 11 and later |
| `c6h-<v>-darwin-arm64.tar.gz` (and the others) | each binary for macOS without Homebrew; also the formulas' source |
| `c6h.rb` and the other formulas | the formulas, as pushed to the tap |
| `SHA256SUMS` | checksums of all of the above |
| `release.json`, `release.json.sig` | the manifest carbon6 updates itself from, and its Ed25519 signature ([docs/updates.md](updates.md) §2) |

## 7. Make targets

| Target | Does |
|---|---|
| `make release [BUMP=… \| VERSION=…]` | §4: checks, release commit, push (CI tags and publishes) |
| `make release-notes` | prints the next changelog section |
| `make docker-deb-test [ARCH=…]` | the Linux job: builds and tries the .debs under systemd |
| `make brew-test` | the macOS job: builds and tries the bottles. It installs into this Mac's Homebrew, so it refuses where c6h etc. are installed or :7700 is in use, and removes all it installed |
| `make brew-dist` | bottles and formulas (with `file://` URLs) into `dist/brew/`, without a tap |

## 8. Setting it up (once)

1. **Dry run:** run CI by hand on `main` (§4) and check that every job passes.
2. **Tap repository:** create a public, empty `carbon6-dev/homebrew-carbon6`.
3. **Token:** make a fine-grained token for it with *Contents: read and write*, and add it to `carbon6-dev/carbon6` as the Actions secret `TAP_TOKEN`.
4. **Release:** `make release BUMP=minor` cuts `0.2.0`.
5. **Signing key** for self-updates: `gh secret set RELEASE_SIGNING_KEY < ~/.config/carbon6-release/signing-key.pem`. Its public half is `c6_core::update::RELEASE_KEYS`.

## 9. Open questions

- **Upgrade check across releases.** A release could keep a small `c6h.db` and `memex.db` (`packaging/release/fixtures/<version>/`), and CI could run `c6h upgrade --check` from the previous release's copies (and of its knowledge store). That catches a migration that breaks upgrades before it ships.
- **The commit in `--version` between releases.** Today a build after `0.2.0` reports `0.2.0`. A build script could add `+git<commit>`.
- **An apt repository.** A signed one, on GitHub Pages, would let `apt upgrade` pick up releases. It needs a signing key in the repository's secrets.
- **Docker images.** `carbon6/c6h` and `carbon6/c6w` could be pushed to `ghcr.io` by CI's publish job.
