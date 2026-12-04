#!/usr/bin/env python3
"""Exercise the prebuilt UI guard without Rust, Trunk or a real UI build."""

import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import tempfile
import tarfile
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

    def test_placeholder_is_rejected_in_prebuilt_mode(self):
        artifact.placeholder(self.root, create=True)
        artifact.placeholder(self.root)
        with self.assertRaisesRegex(ValueError, "placeholder UI"):
            self.run_guard()
        with self.assertRaisesRegex(ValueError, "placeholder UI"):
            self.run_guard("seal")

    def test_placeholder_mode_rejects_real_ui(self):
        with self.assertRaises(FileNotFoundError):
            artifact.placeholder(self.root)

    def test_placeholder_requires_its_exact_file_set_and_token(self):
        artifact.placeholder(self.root, create=True)
        (self.dist / "extra").write_text("unexpected")
        with self.assertRaisesRegex(ValueError, "exactly"):
            artifact.placeholder(self.root)
        (self.dist / "extra").unlink()
        (self.dist / "index.html").write_text("wrong token")
        with self.assertRaisesRegex(ValueError, "run token"):
            artifact.placeholder(self.root)

    def test_placeholder_tokens_are_unique(self):
        artifact.placeholder(self.root, create=True)
        first = (self.dist / artifact.PLACEHOLDER).read_text()
        artifact.placeholder(self.root, create=True)
        self.assertNotEqual(first, (self.dist / artifact.PLACEHOLDER).read_text())

    def test_packaging_refuses_placeholder_flag_even_with_real_ui(self):
        with patch.dict(os.environ, C6_UI_PLACEHOLDER="1"):
            with self.assertRaisesRegex(ValueError, "packaging refuses"):
                artifact.package_guard(self.root)

    def package(self, name="c6h", data=None):
        out = self.root / "packages"
        out.mkdir(exist_ok=True)
        if data is None:
            data = b"binary" + b"".join(p.read_bytes() for p in self.dist.rglob("*") if p.is_file())
        with tarfile.open(out / "c6h-test.tar.gz", "w:gz") as archive:
            entry = tarfile.TarInfo(name)
            entry.size = len(data)
            archive.addfile(entry, io.BytesIO(data))
        return out

    def test_packaged_ui_matches_manifest(self):
        with patch.dict(os.environ, C6_UI_PREBUILT="1"):
            artifact.packages(self.root, self.package())

    def test_packaged_ui_missing_manifest_bytes_is_rejected(self):
        with patch.dict(os.environ, C6_UI_PREBUILT="1"):
            with self.assertRaisesRegex(ValueError, "does not embed"):
                artifact.packages(self.root, self.package(data=b"stale binary"))

    def test_package_containing_sentinel_is_rejected(self):
        for name, data in ((artifact.PLACEHOLDER, b"token"), ("c6h", artifact.PLACEHOLDER.encode())):
            with self.subTest(name=name), self.assertRaisesRegex(ValueError, "placeholder UI"):
                artifact.packages(self.root, self.package(name, data))

    def test_packaging_requires_a_head(self):
        with self.assertRaisesRegex(ValueError, "no c6h"):
            artifact.packages(self.root, self.package(name="c6w"))

    def test_identical_native_command_and_ui_replacement(self):
        repo = Path(__file__).resolve().parent.parent
        makefile = (repo / "Makefile").read_text()
        early = makefile.split("\nbuild-before-ui:", 1)[1].split("\n\n", 1)[0]
        final = makefile.split("\nbuild: ui", 1)[1].split("\n\n", 1)[0]
        self.assertIn("C6_UI_PREBUILT=0 C6_UI_PLACEHOLDER=1 $(NATIVE_BUILD)", early)
        self.assertIn("\n\t$(NATIVE_BUILD)", final)
        self.assertNotIn("cargo ", early + final)
        self.assertIn("cargo build --release --locked -p c6h -p c6w -p c6\n", makefile)
        workflow = (repo / ".github/workflows/ci.yml").read_text()
        self.assertEqual(workflow.count("run: rm -rf crates/c6-ui/dist crates/c6-ui/ui-manifest.json"), 2)


if __name__ == "__main__":
    unittest.main()
