#!/usr/bin/env python3
"""Publish only missing, verified wheels. No network or credentials in dry-run.

python scripts/ci/publish_wheels.py dry-run DIST --version 0.11.0
DIST/{linux,macos} each contains its original three wheels. Pass --existing
with a JSON map of file names to SHA-256 to rehearse a retry. Real uploads
require both native GitHub Actions manifests and the matching event.
Retry failed jobs with the same artifacts. Rebuilding may change digests.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

from assert_wheel_commit import git, require, semver, unique_object, verify

INDEXES = {
    "pypi": ("https://pypi.org", "https://upload.pypi.org/legacy/"),
    "testpypi": ("https://test.pypi.org", "https://test.pypi.org/legacy/"),
}


def resolve() -> tuple[str, str]:
    event = os.environ["GITHUB_EVENT_NAME"]
    if event == "workflow_dispatch":
        version = os.environ["INPUT_VERSION"]
        semver(version)
        return "testpypi", version
    ref = os.environ["GITHUB_REF"]
    require(event == "push" and ref.startswith("refs/tags/v"), "expected a v* tag push")
    version = ref.removeprefix("refs/tags/v")
    semver(version)
    head = git("rev-parse", "HEAD")
    require(
        git("rev-parse", "--verify", ref + "^{commit}") == head,
        "tag does not point to HEAD",
    )
    pushed = git("rev-parse", "--verify", os.environ["GITHUB_SHA"] + "^{commit}")
    require(pushed == head, "pushed commit does not match checkout")
    git("merge-base", "--is-ancestor", head, "refs/remotes/origin/develop")
    return "pypi", version


def pending(wheels: dict[Path, str], existing: dict[str, str]) -> list[Path]:
    expected = {p.name: digest for p, digest in wheels.items()}
    for name, digest in existing.items():
        require(name in expected, f"unexpected remote file {name}")
        require(digest == expected[name], f"remote SHA-256 mismatch for {name}")
    return [path for path in wheels if path.name not in existing]


def index_files(index: str, project: str, version: str) -> dict[str, str]:
    url = f"{index}/pypi/{project}/{version}/json"
    try:
        with urllib.request.urlopen(url, timeout=30) as response:
            data = json.load(response, object_pairs_hook=unique_object)
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return {}
        raise
    info = data["info"]
    require(
        info["name"].lower().replace("_", "-") == project
        and info["version"] == version,
        f"wrong index response for {url}",
    )
    files = {}
    for file in data["urls"]:
        name = file["filename"]
        require(
            name.startswith(project.replace("-", "_") + "-")
            and name not in files
            and not file["yanked"],
            f"unexpected index entry {name}",
        )
        files[name] = file["digests"]["sha256"]
    return files


def publish_index(target: str, version: str, wheels: dict[Path, str]) -> None:
    index, upload = INDEXES[target]
    existing = {}
    for project in ("wing-cli", "wing-gateway", "wing-agent"):
        existing.update(index_files(index, project, version))
    # Preflight all three projects before the first write. Each upload must
    # succeed before starting the next, with the dependency pins always last.
    for path in pending(wheels, existing):
        subprocess.run(
            [
                sys.executable,
                "-m",
                "twine",
                "upload",
                "--non-interactive",
                "--repository-url",
                upload,
                str(path),
            ],
            check=True,
        )


def gh(*args: str) -> str:
    return subprocess.check_output(["gh", *args], text=True)


def pages(endpoint: str) -> list[dict[str, Any]]:
    raw = gh(
        "api",
        "--paginate",
        "--slurp",
        f"repos/{{owner}}/{{repo}}/releases{endpoint}?per_page=100",
    )
    return [item for page in json.loads(raw) for item in page]


def assets(release_id: int) -> dict[str, str]:
    files = {}
    for asset in pages(f"/{release_id}/assets"):
        name = asset["name"]
        digest = asset["digest"]
        require(
            name not in files
            and asset["state"] == "uploaded"
            and isinstance(digest, str)
            and digest.startswith("sha256:"),
            f"unverifiable release asset {name}",
        )
        files[name] = digest.removeprefix("sha256:")
    return files


def publish_release(version: str, wheels: dict[Path, str]) -> None:
    tag = f"v{version}"
    prerelease = semver(version) != version
    # Listing with contents:write also finds an unpublished draft left by a
    # failed upload. A lookup by tag alone can return 404 for that draft.
    matches = [r for r in pages("") if r["tag_name"] == tag]
    if not matches:
        gh(
            "release",
            "create",
            tag,
            "--verify-tag",
            "--draft",
            "--generate-notes",
            "--title",
            tag,
            f"--prerelease={str(prerelease).lower()}",
        )
        matches = [r for r in pages("") if r["tag_name"] == tag]
    require(
        len(matches) == 1 and matches[0]["prerelease"] is prerelease,
        f"ambiguous or inconsistent release for {tag}",
    )
    release = matches[0]
    release_id = release["id"]
    missing = pending(wheels, assets(release_id))
    for path in missing:
        gh("release", "upload", tag, str(path))
    if missing:
        require(
            not pending(wheels, assets(release_id)),
            "release assets incomplete after upload",
        )
    if release["draft"]:
        gh(
            "api",
            "--method",
            "PATCH",
            f"repos/{{owner}}/{{repo}}/releases/{release_id}",
            "-F",
            "draft=false",
        )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=["resolve", "dry-run", *INDEXES, "github"])
    parser.add_argument("dist", type=Path, nargs="?")
    parser.add_argument("--version")
    parser.add_argument(
        "--existing",
        type=Path,
        help="offline dry-run inventory (filename to SHA-256 JSON)",
    )
    args = parser.parse_args()
    if args.existing and args.command != "dry-run":
        parser.error("--existing is only allowed for dry-run")
    if args.command == "resolve":
        target, version = resolve()
        print(f"Resolved {target} {version}")
        with Path(os.environ["GITHUB_OUTPUT"]).open("a") as stream:
            print(f"version={version}", file=stream)
        return
    if args.dist is None or not args.version:
        parser.error("dist and --version required")
    if args.command == "dry-run":
        wheels = verify(args.dist, args.version, local=True)
        existing = {}
        if args.existing:
            existing = json.loads(
                args.existing.read_bytes(), object_pairs_hook=unique_object
            )
            require(isinstance(existing, dict), "expected file name to SHA-256 map")
        missing = pending(wheels, existing)
        print(f"Dry run: {len(existing)} matched, {len(missing)} missing")
        for path in missing:
            print(f"Would publish {path.name} SHA-256 {wheels[path]}")
        return
    target, version = resolve()
    expected = "pypi" if args.command == "github" else args.command
    require(
        target == expected and version == args.version,
        "publication does not match event",
    )
    wheels = verify(args.dist, version, local=False)
    if args.command == "github":
        publish_release(version, wheels)
    else:
        publish_index(target, version, wheels)


if __name__ == "__main__":
    main()
