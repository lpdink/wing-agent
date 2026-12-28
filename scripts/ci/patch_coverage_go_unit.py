"""Summarize the current CI unit profile and measure its merge-base when needed."""

from __future__ import annotations

import argparse
import io
import json
import subprocess
import tarfile
import tempfile
from pathlib import Path
from typing import Any

from patch_coverage_go import has_gateway, unit_profile_line_counts


def _git(root: Path, *args: str) -> bytes:
    return subprocess.check_output(["git", "-C", str(root), *args])


def resolve_merge_base(
    root: Path, base_sha: str, pr_head_sha: str, current_sha: str
) -> str:
    if _git(root, "rev-parse", "HEAD").decode().strip() != current_sha:
        raise ValueError("Go coverage checkout does not match the event merge commit")
    for parent in (base_sha, pr_head_sha):
        _git(root, "merge-base", "--is-ancestor", parent, "HEAD")
    return _git(root, "merge-base", base_sha, pr_head_sha).decode().strip()


def _totals(root: Path, profile: Path) -> dict[str, int]:
    counts = unit_profile_line_counts(root, profile)
    return {
        "covered": sum(
            count > 0 for lines in counts.values() for count in lines.values()
        ),
        "total": sum(map(len, counts.values())),
    }


def _can_reuse(root: Path, merge_base: str, current: str) -> bool:
    # Gateway tests read shared fixtures outside the module through testdata symlinks.
    changed = _git(
        root, "diff", "--name-only", "--no-renames", "-z", merge_base, current, "--"
    )
    if changed != b"gateway/README.md\0":
        return not changed
    # Only a package at the module root can embed the root README, including via a glob.
    return not any(
        b"//go:embed" in source.read_bytes()
        for source in (root / "gateway").glob("*.go")
    )


def _baseline(root: Path, merge_base: str) -> dict[str, int]:
    with tempfile.TemporaryDirectory(prefix="wing-go-unit-base-") as tmp:
        baseline = Path(tmp)
        archive = _git(root, "archive", "--format=tar", "--", merge_base)
        with tarfile.open(fileobj=io.BytesIO(archive)) as sources:
            sources.extractall(baseline, filter="data")
        # Use the same test recipe, toolchain and flags as the current CI run.
        subprocess.run(
            [
                "make",
                "-C",
                tmp,
                "-f",
                str(root / "Makefile"),
                "test-go-cov",
                "GO_TEST_ARGS=-count=1",
            ],
            check=True,
        )
        return _totals(baseline, baseline / "target/go/coverage-go.out")


def measure(root: Path, profile: Path, merge_base: str) -> dict[str, Any]:
    current_sha = _git(root, "rev-parse", "HEAD").decode().strip()
    report: dict[str, Any] = {"current_sha": current_sha, "merge_base": merge_base}
    try:
        current = _totals(root, profile)
    except (OSError, ValueError) as error:
        print(f"Go unit current coverage unavailable: {error}")
        report["current"] = {"error": str(error)}
        report["baseline"] = {"error": "本轮总量不可用，已跳过基线测试"}
        return report
    report["current"] = current
    if not merge_base:
        report["baseline"] = {"error": "无法解析本轮 PR 的 merge-base"}
        return report
    try:
        if not has_gateway(root, merge_base):
            report["baseline"] = {"error": "基线没有 Go 网关，总量不可比"}
        elif _can_reuse(root, merge_base, current_sha):
            report["baseline"] = {**current, "reused": True}
        else:
            report["baseline"] = _baseline(root, merge_base)
    except (
        OSError,
        ValueError,
        subprocess.CalledProcessError,
        tarfile.TarError,
    ) as error:
        print(f"Go unit baseline coverage unavailable: {error}")
        report["baseline"] = {
            "error": "基线测试未通过或无法读取基线覆盖率，见 Go Check 日志"
        }
    return report


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    resolve = commands.add_parser(
        "resolve", help="resolve the fork point of the PR parents"
    )
    resolve.add_argument("--base-sha", required=True)
    resolve.add_argument("--pr-head-sha", required=True)
    resolve.add_argument("--current-sha", required=True)
    totals = commands.add_parser(
        "measure", help="measure totals from the current profile and merge-base"
    )
    totals.add_argument("--profile", type=Path, required=True)
    totals.add_argument("--merge-base", required=True)
    totals.add_argument("--out-json", type=Path, required=True)
    args = parser.parse_args()
    root = Path.cwd()
    if args.command == "resolve":
        print(
            resolve_merge_base(root, args.base_sha, args.pr_head_sha, args.current_sha)
        )
        return
    report = measure(root, args.profile, args.merge_base)
    args.out_json.write_text(
        json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )


if __name__ == "__main__":
    main()
