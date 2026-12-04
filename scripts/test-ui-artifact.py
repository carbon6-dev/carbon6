#!/usr/bin/env python3
"""Exercise the prebuilt UI guard without Rust, Trunk or a real UI build."""

import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("ui_artifact", Path(__file__).with_name("ui-artifact.py"))
artifact = importlib.util.module_from_spec(spec)
spec.loader.exec_module(artifact)


class UiArtifactTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        contexts = contextlib.ExitStack()
        self.addCleanup(contexts.close)
        self.dist = self.root / "crates/c6-ui/dist"
        self.dist.mkdir(parents=True)
        for name in ("index.html", "app_bg.wasm", "nested/app.js"):
            path = self.dist / name
            path.parent.mkdir(exist_ok=True)
            path.write_bytes(b"asset")
            path.with_name(path.name + ".br").write_bytes(b"sidecar")
        contexts.enter_context(patch.object(artifact, "__file__", str(self.root / "scripts/ui-artifact.py")))
        contexts.enter_context(patch.dict(os.environ, UI_CARGO_PROFILE="ui-release"))
        self.git = contexts.enter_context(patch.object(artifact.subprocess, "check_output", return_value="abc123\n"))
        contexts.enter_context(contextlib.redirect_stdout(io.StringIO()))
        self.run_guard("seal")

    def run_guard(self, mode="verify"):
        with patch.object(artifact.sys, "argv", ["ui-artifact.py", mode]):
            artifact.main()

    def test_roundtrip_release_profile(self):
        self.run_guard()

    def test_changed_commit(self):
        self.git.return_value = "other\n"
        with self.assertRaisesRegex(ValueError, "manifest mismatch"):
            self.run_guard()

    def test_changed_profile(self):
        path = self.dist.parent / "ui-manifest.json"
        manifest = json.loads(path.read_text())
        manifest["profile"] = "ui-edge"
        path.write_text(json.dumps(manifest))
        with self.assertRaisesRegex(ValueError, "manifest mismatch"):
            self.run_guard()

    def test_rejects_removed_edge_profile(self):
        with patch.dict(os.environ, UI_CARGO_PROFILE="ui-edge"):
            with self.assertRaisesRegex(ValueError, "UI_CARGO_PROFILE must be ui-release"):
                self.run_guard()

    def test_missing_profile(self):
        with patch.dict(os.environ, UI_CARGO_PROFILE=""):
            with self.assertRaisesRegex(ValueError, "UI_CARGO_PROFILE"):
                self.run_guard()

    def test_changed_bytes(self):
        (self.dist / "index.html").write_bytes(b"changed")
        with self.assertRaisesRegex(ValueError, "manifest mismatch"):
            self.run_guard()

    def test_extra_file(self):
        (self.dist / "stale.txt").write_bytes(b"old asset")
        with self.assertRaisesRegex(ValueError, "manifest mismatch"):
            self.run_guard()

    def test_missing_file(self):
        (self.dist / "nested/app.js").unlink()
        with self.assertRaisesRegex(ValueError, "manifest mismatch"):
            self.run_guard()

    def test_missing_sidecar(self):
        (self.dist / "index.html.br").unlink()
        with self.assertRaisesRegex(ValueError, "missing Brotli"):
            self.run_guard()

    def test_missing_manifest(self):
        (self.dist.parent / "ui-manifest.json").unlink()
        with self.assertRaises(FileNotFoundError):
            self.run_guard()

    def test_malformed_manifest(self):
        (self.dist.parent / "ui-manifest.json").write_text("not JSON")
        with self.assertRaises(ValueError):
            self.run_guard()

    def test_missing_dist(self):
        (self.dist / "index.html").unlink()
        with self.assertRaisesRegex(ValueError, "expected index.html"):
            self.run_guard()

    def test_extra_wasm(self):
        (self.dist / "stale_bg.wasm").write_bytes(b"stale")
        with self.assertRaisesRegex(ValueError, "exactly one"):
            self.run_guard()

    def test_symlink(self):
        (self.dist / "alias").symlink_to("index.html")
        with self.assertRaisesRegex(ValueError, "symlink"):
            self.run_guard()

    def test_symlink_root(self):
        physical = self.dist.with_name("physical-dist")
        self.dist.rename(physical)
        self.dist.symlink_to(physical, target_is_directory=True)
        with self.assertRaisesRegex(ValueError, "symlink"):
            self.run_guard()


if __name__ == "__main__":
    unittest.main()
