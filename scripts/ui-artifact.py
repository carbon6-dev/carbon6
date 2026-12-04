#!/usr/bin/env python3
"""Seal/verify CI's UI output; the manifest stays outside the embedded dist."""

import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import uuid


PLACEHOLDER = ".c6-ui-placeholder"


def reject_placeholder(name, data=b""):
    if PLACEHOLDER in name or PLACEHOLDER.encode() in data:
        raise ValueError(f"placeholder UI must never be sealed or packaged: {name}")


def placeholder(root, create=False):
    dist = root / "crates/c6-ui/dist"
    if dist.is_symlink():
        raise ValueError("symlink UI artifact root")
    if create:
        if dist.exists():
            shutil.rmtree(dist)
        dist.mkdir(parents=True)
        token = str(uuid.uuid4())
        (dist / PLACEHOLDER).write_text(token + "\n")
        (dist / "index.html").write_text(f"<!doctype html><title>{PLACEHOLDER}:{token}</title>\n")
    token = (dist / PLACEHOLDER).read_text().strip()
    if str(uuid.UUID(token)) != token:
        raise ValueError("invalid placeholder run token")
    expected = {PLACEHOLDER, "index.html"}
    if any(p.is_symlink() for p in dist.rglob("*")) or {p.name for p in dist.iterdir()} != expected:
        raise ValueError("placeholder mode requires exactly the placeholder file set")
    if (dist / "index.html").read_text() != f"<!doctype html><title>{PLACEHOLDER}:{token}</title>\n":
        raise ValueError("placeholder HTML does not match its run token")


def manifest(root, profile):
    dist = root / "crates/c6-ui/dist"
    if dist.is_symlink():
        raise ValueError("symlink UI artifact root")
    for path in dist.rglob("*"):
        reject_placeholder(path.relative_to(dist).as_posix())
    if not (dist / "index.html").is_file() or len(list(dist.glob("*_bg.wasm"))) != 1:
        raise ValueError("expected index.html and exactly one *_bg.wasm")
    files = {}
    for path in sorted(dist.rglob("*")):
        if path.is_symlink():
            raise ValueError(f"symlink in UI artifact: {path}")
        if path.is_file():
            data = path.read_bytes()
            reject_placeholder(path.name, data)
            files[path.relative_to(dist).as_posix()] = hashlib.sha256(data).hexdigest()
    for name in files:
        if name.endswith((".wasm", ".js", ".mjs", ".css", ".html")) and name + ".br" not in files:
            raise ValueError(f"missing Brotli sidecar: {name}.br")
    return {
        "schema": 1,
        "commit": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip(),
        "profile": profile,
        "files": files,
    }


def verify(root):
    profile = os.environ.get("UI_CARGO_PROFILE", "")
    if profile != "ui-release":
        raise ValueError("UI_CARGO_PROFILE must be ui-release for a prebuilt UI")
    actual = manifest(root, profile)
    path = root / "crates/c6-ui/ui-manifest.json"
    if json.loads(path.read_text()) != actual:
        raise ValueError("manifest mismatch (commit, profile, file set or SHA-256); refusing stale UI")
    return actual


def package_guard(root):
    if os.environ.get("C6_UI_PLACEHOLDER") == "1":
        raise ValueError("packaging refuses C6_UI_PLACEHOLDER=1")
    if os.environ.get("C6_UI_PREBUILT") == "1":
        return verify(root)
    return None


def check_binary(root, name, data, sealed):
    reject_placeholder(name, data)
    if sealed and Path(name).name == "c6h":
        # rust-embed stores the exact identity and Brotli bytes in release
        # binaries (no rust-embed compression feature). Check the *packaged*,
        # possibly stripped binary, not just target/release or the dist tree.
        for asset in sealed["files"]:
            if (root / "crates/c6-ui/dist" / asset).read_bytes() not in data:
                raise ValueError(f"packaged c6h does not embed the sealed UI: {asset}")


def check_archive(root, archive, sealed):
    heads = 0
    for member in archive:
        reject_placeholder(member.name)
        reject_placeholder(member.linkname)
        if member.isfile():
            data = archive.extractfile(member).read()
            check_binary(root, member.name, data, sealed)
            heads += Path(member.name).name == "c6h"
    return heads


def packages(root, out):
    sealed = package_guard(root)
    archives = sorted(out.glob("*.tar.gz")) + sorted(out.glob("*.deb"))
    if not archives:
        raise ValueError("no produced packages to check")
    heads = 0
    for path in archives:
        if path.suffix == ".deb":
            with subprocess.Popen(["dpkg-deb", "--fsys-tarfile", str(path)], stdout=subprocess.PIPE) as proc:
                with tarfile.open(fileobj=proc.stdout, mode="r|*") as archive:
                    count = check_archive(root, archive, sealed)
                if proc.wait() != 0:
                    raise ValueError(f"cannot inspect package: {path.name}")
        else:
            with tarfile.open(path, "r:gz") as archive:
                count = check_archive(root, archive, sealed)
        if path.name.startswith(("c6h_", "c6h-", "carbon6-")) and not count:
            raise ValueError(f"head package has no c6h: {path.name}")
        heads += count
    if not heads:
        raise ValueError("no packaged c6h to check")
    print(f"UI package check: {len(archives)} archives, {heads} heads; no placeholder sentinel")


def main():
    root = Path(__file__).resolve().parent.parent
    if len(sys.argv) == 2 and sys.argv[1] in ("placeholder-create", "placeholder-verify"):
        placeholder(root, create=sys.argv[1] == "placeholder-create")
    elif len(sys.argv) == 3 and sys.argv[1] == "package-input":
        sealed = package_guard(root)
        for name in ("c6h", "c6w", "c6"):
            check_binary(root, name, (Path(sys.argv[2]) / name).read_bytes(), sealed)
    elif len(sys.argv) == 3 and sys.argv[1] == "packages":
        packages(root, Path(sys.argv[2]))
    elif len(sys.argv) == 2 and sys.argv[1] == "verify":
        actual = verify(root)
        print(f"UI artifact verify: {actual['commit']} / {actual['profile']}, {len(actual['files'])} files")
    elif len(sys.argv) == 2 and sys.argv[1] == "seal":
        profile = os.environ.get("UI_CARGO_PROFILE", "")
        if profile != "ui-release":
            raise ValueError("UI_CARGO_PROFILE must be ui-release for a prebuilt UI")
        actual = manifest(root, profile)
        (root / "crates/c6-ui/ui-manifest.json").write_text(json.dumps(actual, indent=2, sort_keys=True) + "\n")
        print(f"UI artifact seal: {actual['commit']} / {profile}, {len(actual['files'])} files")
    else:
        raise ValueError("usage: ui-artifact.py seal|verify|placeholder-create|placeholder-verify|package-input BIN|packages OUT")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, tarfile.TarError, subprocess.CalledProcessError) as error:
        sys.exit(f"ui-artifact: {error}")
