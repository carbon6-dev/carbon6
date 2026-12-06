#!/usr/bin/env python3
"""Wait for this run's immutable UI upload, not for the workflow to finish."""

import json
import os
import re
import subprocess
import sys
import time


def api(path, key):
    pages = json.loads(subprocess.check_output(
        ["gh", "api", "--paginate", "--slurp", path], text=True, timeout=60, stderr=subprocess.PIPE,
    ))
    return [item for page in pages for item in page[key]]


def wait(repo, run, timeout=45 * 60, interval=20):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            # Check failure before accepting an artifact, including post-upload failures.
            # filter=latest also handles reruns where the successful UI wasn't rerun.
            jobs = api(f"repos/{repo}/actions/runs/{run}/jobs?filter=latest&per_page=100", "jobs")
            for job in jobs:
                if job["name"] == "Web UI (once)" and job["status"] == "completed":
                    if job["conclusion"] != "success":
                        raise ValueError(f"UI job concluded {job['conclusion']}; refusing to package")
            artifacts = api(f"repos/{repo}/actions/runs/{run}/artifacts?per_page=100", "artifacts")
            matches = [item for item in artifacts if item["name"] == "ui-dist"]
            if matches:
                if len(matches) != 1 or matches[0]["expired"]:
                    raise ValueError("UI artifact is ambiguous or expired")
                return matches[0]["id"]
            print("Waiting for this run's ui-dist upload...", flush=True)
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
            # Retry only transient API failures, within the existing overall
            # deadline. Never turn auth errors or invalid artifacts into absence.
            if not isinstance(error, subprocess.TimeoutExpired) and not re.search(r"\(HTTP (429|5\d\d)\)", error.stderr or ""):
                raise
            print("Transient GitHub API failure; retrying within the UI wait deadline...", flush=True)
        time.sleep(min(interval, max(0, deadline - time.monotonic())))
    raise ValueError("timed out after 45 minutes waiting for ui-dist; no rebuild fallback")


def main():
    artifact_id = wait(os.environ["GITHUB_REPOSITORY"], os.environ["GITHUB_RUN_ID"])
    with open(os.environ["GITHUB_OUTPUT"], "a") as output:
        output.write(f"artifact-id={artifact_id}\n")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        sys.exit(f"wait-ui-artifact: {error}")
