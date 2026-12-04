#!/usr/bin/env python3
"""Selector regressions using real git diffs, without builds or dependencies."""

import importlib.util
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("coverage", Path(__file__).with_name("macos-test-coverage.py"))
coverage = importlib.util.module_from_spec(spec)
spec.loader.exec_module(coverage)


class MacosCoverageTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.cwd = os.getcwd()
        os.chdir(self.root)
        self.addCleanup(os.chdir, self.cwd)
        self.git("init", "-q")
        self.git("config", "user.name", "Selector test")
        self.git("config", "user.email", "selector@example.invalid")
        self.git("commit", "-qm", "base", "--allow-empty")
        self.base = self.git("rev-parse", "HEAD").strip()

    def git(self, *args):
        return subprocess.check_output(["git", *args], text=True, stderr=subprocess.DEVNULL)

    def change(self, path, content, message="change"):
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content)
        self.git("add", "--", path)
        self.git("commit", "-qm", message)

    def select(self, **extra):
        env = {"EVENT": "push", "BEFORE": self.base, "GITHUB_SHA": self.git("rev-parse", "HEAD").strip()}
        env.update(extra)
        return coverage.select(env)[0]

    def test_macos_cfg_diff_in_new_file(self):
        self.change("crates/new/src/lib.rs", '#[cfg(target_os = "macos")]\nfn platform() {}\n')
        self.assertTrue(self.select())

    def test_multiline_apple_cfg(self):
        self.change("crates/new/src/lib.rs", '#[cfg(any(\n    test,\n    target_vendor = "apple"\n))]\nfn platform() {}\n')
        self.assertTrue(self.select())

    def test_unix_cfg(self):
        self.change("crates/new/src/lib.rs", '#[cfg(unix)]\nfn platform() {}\n')
        self.assertTrue(self.select())

    def test_removed_cfg(self):
        self.change("crates/new/src/lib.rs", '#[cfg(target_os = "macos")]\nfn platform() {}\n')
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("crates/new/src/lib.rs", "fn platform() {}\n")
        self.assertTrue(self.select())

    def test_linux_only_diff(self):
        self.change("crates/new/src/lib.rs", '#[cfg(target_os = "linux")]\nfn platform() {}\n')
        self.assertFalse(self.select())

    def test_dependency_change(self):
        for path in ("Cargo.lock", "Cargo.toml", "crates/new/Cargo.toml"):
            with self.subTest(path=path):
                self.assertTrue(coverage.sensitive_path(path))
        self.change("Cargo.lock", "# changed dependency\n")
        self.assertTrue(self.select())

    def test_missing_base(self):
        self.assertTrue(self.select(BEFORE="0" * 40))
        self.assertTrue(self.select(BEFORE=""))

    def test_tags(self):
        self.assertTrue(self.select(GITHUB_REF="refs/tags/v1.0.0"))

    def test_release_and_unconditional_events(self):
        self.assertTrue(self.select(FORCE_MACOS="true"))
        for event in ("schedule", "workflow_dispatch", "unknown"):
            self.assertTrue(self.select(EVENT=event))

    def test_force_token(self):
        self.change("README.md", "text\n", "docs [macos]")
        self.assertTrue(self.select())

    def test_pr_diff(self):
        self.change("README.md", "text\n")
        head = self.git("rev-parse", "HEAD").strip()
        self.assertFalse(self.select(EVENT="pull_request", PR_BASE=self.base, PR_HEAD=head))

    def test_known_platform_paths(self):
        for path in (*coverage.MACOS_FILES, "packaging/brew/c6.rb", "services/c6.plist",
                     "new/apple/mod.rs", "new/macos/mod.rs", "new/darwin/mod.rs",
                     ".github/actions/rust/action.yml", ".github/workflows/test.yml",
                     "scripts/test-lint.sh", ".config/nextest.toml", "rust-toolchain.toml"):
            with self.subTest(path=path):
                self.assertTrue(coverage.sensitive_path(path))

    def test_diff_failure_fails_open(self):
        with patch.object(coverage, "git", side_effect=OSError("git unavailable")):
            self.assertTrue(self.select(GITHUB_SHA=self.base))

    def test_matrix_keeps_linux_when_macos_not_selected(self):
        output = self.root / "output"
        with patch.dict(os.environ, EVENT="push", GITHUB_OUTPUT=str(output)), \
                patch.object(coverage, "select", return_value=(False, "unrelated")):
            coverage.main()
        self.assertIn('os=["ubuntu-24.04"]\n', output.read_text())

    def test_nightly_matrix_includes_macos(self):
        output = self.root / "output"
        with patch.dict(os.environ, EVENT="schedule", GITHUB_OUTPUT=str(output)):
            coverage.main()
        self.assertIn('os=["macos-15"]\n', output.read_text())


if __name__ == "__main__":
    unittest.main()
