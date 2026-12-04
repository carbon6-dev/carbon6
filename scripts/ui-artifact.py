#!/usr/bin/env python3
"""Seal/verify CI's UI output; the manifest stays outside the embedded dist."""

import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys


def manifest(root, profile):
    dist = root / "crates/c6-ui/dist"
    if dist.is_symlink():
        raise ValueError("symlink UI artifact root")
    if not (dist / "index.html").is_file() or len(list(dist.glob("*_bg.wasm"))) != 1:
        raise ValueError("expected index.html and exactly one *_bg.wasm")
    files = {}
    for path in sorted(dist.rglob("*")):
        if path.is_symlink():
            raise ValueError(f"symlink in UI artifact: {path}")
        if path.is_file():
            files[path.relative_to(dist).as_posix()] = hashlib.sha256(path.read_bytes()).hexdigest()
    for name in files:
        if name.endswith((".wasm", ".js", ".mjs", ".css", ".html")) and name + ".br" not in files:
            raise ValueError(f"missing Brotli sidecar: {name}.br")
    return {
        "schema": 1,
        "commit": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip(),
        "profile": profile,
        "files": files,
    }


def main():
    if len(sys.argv) != 2 or sys.argv[1] not in ("seal", "verify"):
        raise ValueError("usage: ui-artifact.py seal|verify")
    profile = os.environ.get("UI_CARGO_PROFILE", "")
    if profile not in ("ui-edge", "ui-release"):
        raise ValueError("UI_CARGO_PROFILE must be ui-edge or ui-release for a prebuilt UI")
    root = Path(__file__).resolve().parent.parent
    actual = manifest(root, profile)
    path = root / "crates/c6-ui/ui-manifest.json"
    if sys.argv[1] == "seal":
        path.write_text(json.dumps(actual, indent=2, sort_keys=True) + "\n")
    elif json.loads(path.read_text()) != actual:
        raise ValueError("manifest mismatch (commit, profile, file set or SHA-256); refusing stale UI")
    print(f"UI artifact {sys.argv[1]}: {actual['commit']} / {profile}, {len(actual['files'])} files")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(f"ui-artifact: {error}")
