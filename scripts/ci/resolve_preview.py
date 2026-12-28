"""Resolve a non-publishing wheel version for a matching pull request."""

import os
import re
import subprocess
import sys
from pathlib import Path

import yaml

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from scripts.sync_version import pep440_to_semver


def preview_version(run_id: str) -> str:
    # Run IDs survive retries. This dev series sorts above the 0.10.0 upgrade fixture.
    if not re.fullmatch(r"[1-9][0-9]*", run_id):
        raise ValueError("expected a positive decimal GITHUB_RUN_ID")
    version = f"1.0.0.dev{run_id}"
    pep440_to_semver(version)
    return version


def main() -> None:
    workflow = yaml.load(
        Path(".github/workflows/publish.yml").read_text(), Loader=yaml.BaseLoader
    )
    paths = workflow["on"]["pull_request"]["paths"]
    if (
        not isinstance(paths, list)
        or not paths
        or not all(re.fullmatch(r"[\w./-]+", p) for p in paths)
    ):
        raise ValueError("expected literal release paths")
    diff = os.environ["PR_BASE"] + "...HEAD"
    files = subprocess.check_output(
        ["git", "diff", "--name-only", "--no-renames", "-z", diff, "--"]
    )
    if not set(files.split(b"\0")) & {os.fsencode(p) for p in paths}:
        print("No wheel packaging changes. Skipping native builds.")
        return
    version = preview_version(os.environ["GITHUB_RUN_ID"])
    print(f"Resolved PR preview {version}")
    with open(os.environ["GITHUB_OUTPUT"], "a") as output:
        print(f"version={version}", file=output)


if __name__ == "__main__":
    main()
