#!/usr/bin/env python3
"""Select macOS workspace coverage; uncertainty always selects it."""

import json
import os
from pathlib import PurePosixPath
import re
import subprocess


# Existing platform branches and their callers: keep in sync with docs/testing.md.
# Include Unix-only code conservatively: signals/process/filesystem semantics
# need not differ syntactically to behave differently on Darwin.
MACOS_FILES = set("""
bins/c6/src/main.rs
crates/c6-core/src/lib.rs
crates/c6-core/src/machines.rs
crates/c6-core/src/update.rs
crates/c6-head/src/card_chat.rs
crates/c6-head/src/config.rs
crates/c6-head/src/machines.rs
crates/c6-head/src/session_moves.rs
crates/c6-head/src/updates.rs
crates/c6-memex/tests/it/main.rs
crates/c6-testkit/src/lib.rs
crates/c6-tools/src/background.rs
crates/c6-tools/src/background/introspection.rs
crates/c6-tools/src/bash.rs
crates/c6-tools/src/kits.rs
crates/c6-tools/src/remote.rs
crates/c6-worker/src/attachments.rs
crates/c6-worker/src/build_folders.rs
crates/c6-worker/src/checkpoint_process.rs
crates/c6-worker/src/claude_code.rs
crates/c6-worker/src/claude_trim.rs
crates/c6-worker/src/codex_limits.rs
crates/c6-worker/src/codex_limits/discovery.rs
crates/c6-worker/src/compile_cache.rs
crates/c6-worker/src/disk.rs
crates/c6-worker/src/journal.rs
crates/c6-worker/src/move_files.rs
crates/c6-worker/src/place_files.rs
crates/c6-worker/src/resource_pressure.rs
crates/c6-worker/src/rpc.rs
crates/c6-worker/src/session.rs
crates/c6-worker/src/update.rs
""".split())

# Search diff bodies (including context, removals and cfg! expressions), not
# just filenames. Multiline cfg(any/all/not(...)) is deliberately supported.
MACOS_CFG = re.compile(
    r"\bcfg!?\s*\([^#;{}]*?(?:target_os\s*=\s*\"macos\"|"
    r"target_vendor\s*=\s*\"apple\"|\bunix\b)", re.DOTALL
)


def sensitive_path(path):
    parts = PurePosixPath(path).parts
    return (
        any(re.search(r"(^|[-_.])(macos|apple|darwin)([-_.]|$)", p, re.I) for p in parts)
        or path in MACOS_FILES
        or PurePosixPath(path).name in {"Cargo.toml", "Cargo.lock", "rust-toolchain", "rust-toolchain.toml"}
        or path in {".config/nextest.toml", ".github/workflows/test.yml", ".github/workflows/ci.yml", "Makefile"}
        or path.startswith((".github/actions/rust/", ".cargo/", "packaging/brew/", "scripts/test-"))
        or path == "scripts/macos-test-coverage.py"
        or path.endswith(".plist")
    )


def git(*args):
    return subprocess.check_output(["git", *args], text=True, stderr=subprocess.DEVNULL)


def select(env):
    if env.get("FORCE_MACOS") == "true" or env.get("GITHUB_REF", "").startswith("refs/tags/"):
        return True, "release/tag"
    event = env.get("EVENT", "")
    if event not in {"push", "pull_request"}:
        return True, "nightly/manual/unknown event"
    base = env.get("PR_BASE" if event == "pull_request" else "BEFORE", "")
    head = env.get("PR_HEAD" if event == "pull_request" else "GITHUB_SHA", "")
    try:
        if not base or not head:
            return True, "missing base/head"
        git("cat-file", "-e", f"{base}^{{commit}}")
        git("cat-file", "-e", f"{head}^{{commit}}")
        if "[macos]" in git("log", "--format=%B", f"{base}..{head}").lower():
            return True, "[macos] commit token"
        # Disable rename detection so both old and new paths are inspected.
        paths = git("diff", "--no-renames", "--name-only", "-z", base, head).split("\0")
        if any(sensitive_path(p) for p in paths if p):
            return True, "platform/dependency/test infrastructure path"
        rust_paths = [p for p in paths if p.endswith(".rs")]
        if rust_paths:
            diff = git("diff", "--no-ext-diff", "--no-textconv", "--no-renames", "--unified=5", base, head, "--", *rust_paths)
            body = "\n".join(line[1:] for line in diff.splitlines() if line.startswith(("+", "-", " ")))
            if MACOS_CFG.search(body):
                return True, "macOS/Apple/Unix cfg in Rust diff"
        return False, "unrelated change"
    except (OSError, subprocess.SubprocessError, UnicodeError):
        return True, "history/diff unavailable"


def main():
    required, reason = select(os.environ)
    systems = [] if os.environ.get("EVENT") == "schedule" else ["ubuntu-24.04"]
    if required:
        systems.append("macos-15")
    print(f"macOS tests required: {required} ({reason})")
    with open(os.environ["GITHUB_OUTPUT"], "a") as output:
        output.write(f"required={str(required).lower()}\n")
        output.write(f"os={json.dumps(systems)}\n")


if __name__ == "__main__":
    main()
