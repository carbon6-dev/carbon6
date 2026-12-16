#!/usr/bin/env python3
"""Size telemetry never gates; artifact integrity has its own guard tests."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent


class SizeReport(unittest.TestCase):
    def test_sizes_above_former_ceilings_report_deltas_without_failing(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name, raw, br in [("current", 20_000_000, 5_000_000), ("previous", 10, 7)]:
                dist = root / name
                dist.mkdir()
                for suffix, size in [("", raw), (".br", br)]:
                    with (dist / ("test_bg.wasm" + suffix)).open("wb") as file:
                        file.truncate(size)
            env = dict(os.environ, UI_DIST=str(root / "current"),
                       UI_SIZE_PREVIOUS_DIST=str(root / "previous"), UI_SIZE_PREVIOUS_COMMIT="synthetic")
            result = subprocess.run(["bash", "scripts/ui-size.sh"], cwd=ROOT, env=env, text=True, capture_output=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("raw 20000000 bytes (+19999990 vs previous accepted build synthetic: 10 bytes)", result.stdout)
            self.assertIn("brotli 5000000 bytes (+4999993 vs previous accepted build synthetic: 7 bytes)", result.stdout)
            env["UI_DIST"], env["UI_SIZE_PREVIOUS_DIST"] = env["UI_SIZE_PREVIOUS_DIST"], env["UI_DIST"]
            result = subprocess.run(["bash", "scripts/ui-size.sh"], cwd=ROOT, env=env, text=True, capture_output=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("-19999990", result.stdout)
            self.assertIn("-4999993", result.stdout)

    def test_missing_measurements_are_not_gates(self):
        with tempfile.TemporaryDirectory() as directory:
            env = dict(os.environ, UI_DIST=directory, UI_SIZE_PREVIOUS_DIST="")
            for files in [[], ["one_bg.wasm"], ["one_bg.wasm", "two_bg.wasm"]]:
                for name in files:
                    (Path(directory) / name).touch()
                result = subprocess.run(["bash", "scripts/ui-size.sh"], cwd=ROOT, env=env, text=True, capture_output=True)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("measurement unavailable", result.stdout)


if __name__ == "__main__":
    unittest.main()
