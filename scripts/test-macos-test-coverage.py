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
        self.assertFalse(self.select())

    def test_unix_not_linux_cfg(self):
        self.change("crates/new/src/lib.rs", '#[cfg(all(unix, not(target_os = "linux")))]\nfn platform() {}\n')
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
        self.change("Cargo.lock", 'version = 4\n[[package]]\nname = "security-framework"\nversion = "1.0.0"\n')
        self.assertTrue(self.select())

    def test_pure_rust_lockfile_bump(self):
        lock = 'version = 4\n[[package]]\nname = "serde"\nversion = "{}"\n'
        self.change("Cargo.lock", lock.format("1.0.0"))
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("Cargo.lock", lock.format("1.0.1"))
        self.assertFalse(self.select())

    def test_pure_rust_manifest_bump(self):
        self.change("Cargo.toml", '[dependencies]\nserde = "1.0"\n')
        self.assertFalse(self.select())

    def test_target_manifest_change(self):
        self.change("Cargo.toml", '[target.\'cfg(target_os = "macos")\'.dependencies]\nserde = "1.0"\n')
        self.assertTrue(self.select())

    def test_lockfile_target_dependency_bump(self):
        lock = 'version = 4\n[[package]]\nname = "new-platform-dep"\nversion = "{}"\n'
        self.change("Cargo.toml", '[target.\'cfg(target_vendor = "apple")\'.dependencies]\nnew-platform-dep = "1"\n')
        self.change("Cargo.lock", lock.format("1.0.0"))
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("Cargo.lock", lock.format("1.0.1"))
        self.assertTrue(self.select())

    def test_workspace_version_bump_with_unchanged_native_dependency(self):
        lock = 'version = 4\n[[package]]\nname = "c6-core"\nversion = "{}"\ndependencies = ["libc"]\n'
        self.change("Cargo.lock", lock.format("1.0.0"))
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("Cargo.lock", lock.format("1.0.1"))
        self.assertFalse(self.select())

    def shared_source(self):
        # The platform function is long enough to put its attribute outside the
        # changed hunk, and has misleading braces in literals and comments.
        return ('fn shared() {\n    let unrelated = 1;\n}\n'
                '#[cfg(target_os = "macos")]\nfn platform() {\n'
                '    let raw = r###"{ raw }"###;\n    /* { nested /* } */ } */\n'
                + '    // padding\n' * 15 + '    let specific = 1;\n}\n')

    def test_session_hunk_outside_platform_cfg(self):
        source = self.shared_source()
        self.change("crates/c6-worker/src/session.rs", source)
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("crates/c6-worker/src/session.rs", source.replace("unrelated = 1", "unrelated = 2"))
        self.assertFalse(self.select())

    def test_session_hunk_inside_platform_cfg(self):
        source = self.shared_source()
        self.change("crates/c6-worker/src/session.rs", source)
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("crates/c6-worker/src/session.rs", source.replace("specific = 1", "specific = 2"))
        self.assertTrue(self.select())

    def test_platform_function_array_parameter(self):
        source = '#[cfg(target_os = "macos")]\nfn platform(input: [u8; 32]) {\n    let x = 1;\n}\n'
        self.change("crates/new/src/lib.rs", source)
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("crates/new/src/lib.rs", source.replace("x = 1", "x = 2"))
        self.assertTrue(self.select())

    def test_platform_function_const_generic(self):
        source = '#[cfg(target_os = "macos")]\nfn platform<T>() where T: Trait<{ 2 }> {\n    let x = 1;\n}\n'
        self.change("crates/new/src/lib.rs", source)
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("crates/new/src/lib.rs", source.replace("x = 1", "x = 2"))
        self.assertTrue(self.select())

    def test_platform_impl_trailing_where_comma(self):
        source = ('#[cfg(target_os = "macos")]\nimpl<T> Wrapper<T> where T: Clone, {\n'
                  '    fn method() { let x = 1; }\n}\n')
        self.change("crates/new/src/lib.rs", source)
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("crates/new/src/lib.rs", source.replace("x = 1", "x = 2"))
        self.assertTrue(self.select())

    def test_preceding_attribute_controls_platform_item(self):
        source = '#[cfg(feature = "a")]\n#[cfg(target_os = "macos")]\nfn platform() {}\n'
        self.change("crates/new/src/lib.rs", source)
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("crates/new/src/lib.rs", source.replace('feature = "a"', 'feature = "b"'))
        self.assertTrue(self.select())

    def test_function_containing_platform_branch(self):
        source = ('fn shared() {\n    let common = 1;\n'
                  '    #[cfg(target_os = "macos")]\n    {\n        platform();\n    }\n}\n')
        self.change("crates/c6-worker/src/session.rs", source)
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("crates/c6-worker/src/session.rs", source.replace("common = 1", "common = 2"))
        self.assertTrue(self.select())

    def test_platform_constant_does_not_select_unrelated_function(self):
        source = 'const MAC: bool = cfg!(target_os = "macos");\nfn common() { let x = 1; }\n'
        self.change("crates/c6-worker/src/resource_pressure.rs", source)
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("crates/c6-worker/src/resource_pressure.rs", source.replace("x = 1", "x = 2"))
        self.assertFalse(self.select())

    def test_platform_constant_itself_selects(self):
        self.change("crates/new/src/lib.rs", 'const MAC: bool = cfg!(target_os = "macos");\n')
        self.assertTrue(self.select())

    def test_function_branching_on_platform_constant(self):
        source = ('const MAC: bool = cfg!(target_os = "macos");\n'
                  'fn common() { if MAC { let x = 1; } }\n')
        self.change("crates/new/src/lib.rs", source)
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("crates/new/src/lib.rs", source.replace("x = 1", "x = 2"))
        self.assertTrue(self.select())

    def test_function_compound_qualified_platform_constant(self):
        source = ('const MAC: bool = cfg!(target_os = "macos");\n'
                  'fn common(enabled: bool) { if enabled && self::MAC { let x = 1; } }\n')
        self.change("crates/new/src/lib.rs", source)
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("crates/new/src/lib.rs", source.replace("x = 1", "x = 2"))
        self.assertTrue(self.select())

    def test_nested_unix_but_not_linux_region(self):
        self.change("crates/new/src/lib.rs", '#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]\nfn platform() {}\n')
        self.assertTrue(self.select())

    def test_non_linux_fallback_used_on_macos(self):
        source = '#[cfg(not(target_os = "linux"))]\nfn fallback() {\n    let x = 1;\n}\n'
        self.change("crates/c6-core/src/machines.rs", source)
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("crates/c6-core/src/machines.rs", source.replace("x = 1", "x = 2"))
        self.assertTrue(self.select())

    def test_unix_not_linux_target_lock_bump(self):
        lock = 'version = 4\n[[package]]\nname = "custom-platform"\nversion = "{}"\n'
        self.change("Cargo.toml", '[target.\'cfg(all(unix, not(target_os = "linux")))\'.dependencies]\ncustom-platform = "1"\n')
        self.change("Cargo.lock", lock.format("1.0.0"))
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("Cargo.lock", lock.format("1.0.1"))
        self.assertTrue(self.select())

    def test_apple_silicon_arch_predicate(self):
        self.change("Cargo.toml", '[target.\'cfg(all(target_arch = "aarch64", not(target_arch = "x86_64")))\'.dependencies]\nlibc = "0.2"\n')
        self.assertTrue(self.select())

    def test_native_dependency_patch_override(self):
        self.change("Cargo.toml", '[patch.crates-io]\nlibc = { path = "local-libc" }\n')
        self.assertTrue(self.select())

    def test_shared_unix_comment_does_not_select(self):
        self.change("crates/new/src/lib.rs", '#[cfg(unix /* shared with macos */)]\nfn common() {}\n')
        self.assertFalse(self.select())

    def test_cfg_attr_and_struct_field_do_not_select_other_function(self):
        source = ('struct Record {\n    #[cfg_attr(unix, cfg(target_os = "macos"))]\n'
                  '    field: u32,\n}\nfn other() { let x = 1; }\n')
        self.change("crates/new/src/lib.rs", source)
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("crates/new/src/lib.rs", source.replace("x = 1", "x = 2"))
        self.assertFalse(self.select())

    def test_adjacent_insertion_does_not_touch_unchanged_platform_function(self):
        source = '#[cfg(target_os = "macos")]\nfn platform() {}\n'
        self.change("crates/new/src/lib.rs", source)
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("crates/new/src/lib.rs", source + 'fn other() {}\n')
        self.assertFalse(self.select())

    def test_shared_unix_native_dependency(self):
        self.change("Cargo.toml", '[target.\'cfg(unix)\'.dependencies]\nlibc = "0.2"\n')
        self.assertTrue(self.select())

    def test_linux_only_native_dependency(self):
        self.change("Cargo.toml", '[target.\'cfg(all(unix, target_os = "linux"))\'.dependencies]\nlibc = "0.2"\n')
        self.assertFalse(self.select())

    def test_workspace_aliased_apple_target(self):
        manifest = ('[workspace.dependencies]\nrenamed = {{ package = "custom-platform", version = "{}" }}\n'
                    '[target.\'cfg(target_vendor = "apple")\'.dependencies]\nrenamed.workspace = true\n')
        self.change("Cargo.toml", manifest.format("1.0"))
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("Cargo.toml", manifest.format("1.1"))
        self.assertTrue(self.select())

    def test_native_dependency_aliases_do_not_overwrite(self):
        manifest = ('[dependencies]\none = {{ package = "libc", version = "{}" }}\n'
                    'two = {{ package = "libc", version = "0.2" }}\n')
        self.change("Cargo.toml", manifest.format("0.1"))
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("Cargo.toml", manifest.format("0.3"))
        self.assertTrue(self.select())

    def test_pure_rust_lock_bump_with_native_parent_reference(self):
        lock = ('version = 4\n[[package]]\nname = "bitflags"\nversion = "{}"\n'
                '[[package]]\nname = "nix"\nversion = "0.30.0"\ndependencies = ["bitflags {}"]\n')
        self.change("Cargo.lock", lock.format("2.0.0", "2.0.0"))
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("Cargo.lock", lock.format("2.0.1", "2.0.1"))
        self.assertFalse(self.select())

    def test_macos_module_does_not_select_unrelated_module(self):
        source = '#[cfg(target_os = "macos")]\nmod platform { fn inner() {} }\nfn common() { let x = 1; }\n'
        self.change("crates/new/src/lib.rs", source)
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("crates/new/src/lib.rs", source.replace("x = 1", "x = 2"))
        self.assertFalse(self.select())

    def test_makefile_shared_target(self):
        source = 'build:\n\techo common\nbrew-dist:\n\techo bottle\n'
        self.change("Makefile", source)
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("Makefile", source.replace("echo common", "echo other"))
        self.assertFalse(self.select())

    def test_makefile_brew_recipe(self):
        source = 'build:\n\techo common\nbrew-dist:\n\techo bottle\n'
        self.change("Makefile", source)
        self.base = self.git("rev-parse", "HEAD").strip()
        self.change("Makefile", source.replace("echo bottle", "echo changed"))
        self.assertTrue(self.select())

    def test_uncertain_relevant_scope_fails_open(self):
        self.change("crates/new/src/lib.rs", '#[cfg(target_os = "macos")]\nfn platform() {\n')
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
