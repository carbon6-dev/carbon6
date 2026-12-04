#!/usr/bin/env python3
"""Exercise the CI rendezvous without GitHub, sleeps or a native build."""

import importlib.util
import json
from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("wait_ui", Path(__file__).with_name("wait-ui-artifact.py"))
wait_ui = importlib.util.module_from_spec(spec)
spec.loader.exec_module(wait_ui)


class WaitUiTest(unittest.TestCase):
    def job(self, conclusion=None):
        return {"name": "Web UI (once)", "status": "completed" if conclusion else "in_progress", "conclusion": conclusion}

    def artifact(self, **values):
        return {"name": "ui-dist", "id": 42, "expired": False, **values}

    def test_available_before_ui_job_completes(self):
        with patch.object(wait_ui, "api", side_effect=[[self.job()], [self.artifact()]]):
            self.assertEqual(wait_ui.wait("owner/repo", "123"), 42)

    def test_failures_win_over_an_already_uploaded_artifact(self):
        for conclusion in ("failure", "cancelled", "skipped", "timed_out", "neutral"):
            with self.subTest(conclusion=conclusion):
                with patch.object(wait_ui, "api", return_value=[self.job(conclusion)]) as api:
                    with self.assertRaisesRegex(ValueError, "UI job concluded"):
                        wait_ui.wait("owner/repo", "123")
                    self.assertEqual(api.call_count, 1)

    def test_pending_then_uploaded(self):
        with patch.object(wait_ui, "api", side_effect=[[], [], [self.job("success")], [self.artifact()]]), \
                patch.object(wait_ui.time, "sleep") as sleep:
            self.assertEqual(wait_ui.wait("owner/repo", "123"), 42)
            sleep.assert_called_once()
            self.assertLessEqual(sleep.call_args.args[0], 20)

    def test_timeout_without_fallback(self):
        with patch.object(wait_ui, "api", side_effect=[[], []]), \
                patch.object(wait_ui.time, "monotonic", side_effect=[0, 0, 1, 2700]), \
                patch.object(wait_ui.time, "sleep"):
            with self.assertRaisesRegex(ValueError, "timed out"):
                wait_ui.wait("owner/repo", "123")

    def test_reject_expired_or_ambiguous(self):
        for artifacts in ([self.artifact(expired=True)], [self.artifact(), self.artifact(id=43)]):
            with patch.object(wait_ui, "api", side_effect=[[], artifacts]):
                with self.assertRaisesRegex(ValueError, "ambiguous or expired"):
                    wait_ui.wait("owner/repo", "123")

    def test_api_failure_is_not_an_empty_artifact_list(self):
        with patch.object(wait_ui, "api", side_effect=subprocess.CalledProcessError(1, "gh")):
            with self.assertRaises(subprocess.CalledProcessError):
                wait_ui.wait("owner/repo", "123")

    def test_api_paginates_and_bounds_each_request(self):
        with patch.object(wait_ui.subprocess, "check_output", return_value=json.dumps([
            {"jobs": [self.job()]}, {"jobs": [self.job("failure")]},
        ])) as command:
            self.assertEqual(len(wait_ui.api("repos/owner/repo/actions/runs/123/jobs", "jobs")), 2)
            self.assertIn("--paginate", command.call_args.args[0])
            self.assertEqual(command.call_args.kwargs["timeout"], 60)


if __name__ == "__main__":
    unittest.main()
