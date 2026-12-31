"""Compare line coverage from two verified, strict Go gateway probe runs."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
from dataclasses import asdict
from pathlib import Path
from typing import Any

from go_probe_coverage import EXECUTION, PROFILE, check_spawns, verify_execution
from patch_coverage import PatchResult, compute_counts, diff_lines, judge
from patch_coverage_go import profile_line_counts

COLLECTOR = Path(__file__).with_name("go_probe_coverage.py").resolve()
HUNK = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@", re.MULTILINE)
LineCounts = dict[str, dict[int, int]]


def git(tree: Path, *args: str) -> str:
    result = subprocess.run(
        ["git", "-C", str(tree), *args], capture_output=True, check=False
    )
    if result.returncode:
        detail = result.stderr.decode("utf-8", errors="replace").strip()
        raise ValueError(f"git {args[0]} failed: {detail}")
    # Git delimits hunks with LF and can emit literal CR bytes inside source lines.
    return result.stdout.decode("utf-8", errors="surrogateescape")


def load_measurement(
    tree: Path, evidence: Path, sha: str
) -> tuple[dict[str, int], LineCounts]:
    report = json.loads((evidence / EXECUTION).read_text(encoding="utf-8"))
    try:
        nodes, scenarios = verify_execution(report)
        coverage = report["coverage"]
        records = coverage["processes"]
        check_spawns(report, records)
        if coverage["commit"] != sha or not re.fullmatch(
            r"[0-9a-f]{64}", coverage["binary_sha256"]
        ):
            raise ValueError(f"expected gateway built from {sha}")
        digest = coverage["profile_sha256"]
    except (AttributeError, KeyError, TypeError, ValueError) as error:
        raise ValueError(f"invalid {EXECUTION}: {error}") from error
    profile = evidence / PROFILE
    with profile.open(encoding="utf-8") as stream:
        if stream.readline() != "mode: atomic\n":
            raise ValueError(f"{PROFILE}: expected atomic Go coverage")
    if hashlib.sha256(profile.read_bytes()).hexdigest() != digest:
        raise ValueError(f"{PROFILE}: profile digest mismatch")
    # Match the gateway build's file selection when go list resolves profile paths.
    cgo = os.environ.get("CGO_ENABLED")
    os.environ["CGO_ENABLED"] = "0"
    try:
        counts = profile_line_counts(tree, profile)
    finally:
        if cgo is None:
            del os.environ["CGO_ENABLED"]
        else:
            os.environ["CGO_ENABLED"] = cgo
    covered = sum(count > 0 for lines in counts.values() for count in lines.values())
    if not covered:
        raise ValueError(f"{PROFILE}: no executed Go lines")
    return {
        "covered": covered,
        "total": sum(map(len, counts.values())),
        "files": len(counts),
        "nodes": nodes,
        "processes": len(records),
        "scenarios": scenarios,
    }, counts


def measure(tree: Path, evidence: Path, sha: str) -> tuple[dict[str, Any], LineCounts]:
    side: dict[str, Any] = {"sha": sha, "evidence": evidence.name}
    try:
        evidence.mkdir()
        env = dict(os.environ, UV_NO_SYNC="1", GO_PROBE_STRICT="1")
        env.pop("UV_PROJECT_ENVIRONMENT", None)
        with (evidence / "collection.log").open("w", encoding="utf-8") as log:
            for cmd in (
                ["uv", "sync", "--project", "libs/wing-probe", "--locked"],
                [
                    sys.executable,
                    str(COLLECTOR),
                    "--tree",
                    str(tree),
                    "--out-dir",
                    str(evidence),
                ],
            ):
                print(f"[{evidence.name} {sha}] {' '.join(cmd)}", file=log, flush=True)
                result = subprocess.run(
                    cmd,
                    cwd=tree,
                    stdout=log,
                    stderr=subprocess.STDOUT,
                    env=env,
                )
                if result.returncode:
                    raise ValueError(
                        f"{Path(cmd[0]).name} {cmd[1]} exited {result.returncode}"
                    )
            if git(tree, "rev-parse", "HEAD").strip() != sha or git(
                tree, "status", "--porcelain"
            ):
                raise ValueError(f"source tree changed during measurement of {sha}")
            totals, counts = load_measurement(tree, evidence, sha)
            print(f"Verified {totals}", file=log)
    except (OSError, ValueError) as error:
        side["error"] = str(error)
        print(f"[probe-ab] {evidence.name} {sha}: {error}", file=sys.stderr)
        return side, {}
    side["totals"] = totals
    return side, counts


def source_changes(
    tree: Path, merge_base: str, head: str
) -> list[tuple[str, str, str]]:
    fields = iter(
        git(tree, "diff", "--name-status", "-z", "-M", merge_base, head).split("\0")
    )
    changes = []
    for status in fields:
        if not status:
            break
        path = next(fields)
        previous = path
        if status.startswith("R"):
            path = next(fields)
        changes.append((status[0], previous, path))
    return changes


def align(before: dict[int, int], diff: str) -> dict[int, int]:
    """Project unchanged base lines onto head line numbers using zero-context hunks."""
    aligned = {}
    base_cursor = head_cursor = 1
    for match in HUNK.finditer(diff):
        old, old_count, new, new_count = (
            int(value) if value is not None else 1 for value in match.groups()
        )
        old += old_count == 0
        new += new_count == 0
        for line in range(base_cursor, old):
            if line in before:
                aligned[head_cursor + line - base_cursor] = before[line]
        base_cursor, head_cursor = old + old_count, new + new_count
    aligned.update(
        (head_cursor + line - base_cursor, count)
        for line, count in before.items()
        if line >= base_cursor
    )
    return aligned


def gateway_source(path: str) -> bool:
    return (
        path.startswith("gateway/")
        and path.endswith(".go")
        and not path.endswith("_test.go")
    )


def compare(
    tree: Path,
    merge_base: str,
    head_sha: str,
    head: LineCounts,
    base: LineCounts | None,
) -> dict[str, Any]:
    if git(tree, "rev-parse", "HEAD").strip() != head_sha:
        raise ValueError("head changed before computing coverage diff")
    _, diff = diff_lines(tree, merge_base)
    changes = source_changes(tree, merge_base, head_sha)
    patch = judge(
        PatchResult(
            lang="go",
            base=merge_base,
            merge_base=merge_base,
            min=0,
            files=compute_counts(diff.added, head),
        )
    )
    unmeasured = [
        {"path": path, "lines": len(diff.added.get(path, ()))}
        for kind, _, path in changes
        if kind != "D" and gateway_source(path) and path not in head
    ]
    result: dict[str, Any] = {"patch": asdict(patch) | {"unmeasured": unmeasured}}
    if base is None:
        return result

    renames = {path: old for kind, old, path in changes if kind == "R"}
    modified = {path for kind, _, path in changes if kind not in {"A", "D"}}
    added = {path for kind, _, path in changes if kind == "A"}
    buckets: dict[str, list[dict[str, Any]]] = {
        "new_uncovered": [],
        "regressed": [],
        "gained": [],
        "head_only_measured": [],
        "base_only_measured": [],
    }
    paired_base = set()
    for path, after in sorted(head.items()):
        old = renames.get(path, path)
        before = base.get(old, {}) if path not in added else {}
        if before:
            paired_base.add(old)
            if path in modified:
                text = git(
                    tree,
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--unified=0",
                    f"{merge_base}:{old}",
                    f"{head_sha}:{path}",
                )
                before = align(before, text)
        else:
            buckets["head_only_measured"].append({"path": path})

        new = after.keys() & diff.added.get(path, set())
        comparable = (before.keys() & after.keys()) - new
        for bucket, lines in (
            ("new_uncovered", {line for line in new if after[line] == 0}),
            (
                "regressed",
                {line for line in comparable if before[line] > 0 and after[line] == 0},
            ),
            (
                "gained",
                {line for line in comparable if before[line] == 0 and after[line] > 0}
                | {line for line in new if after[line] > 0},
            ),
        ):
            if lines:
                buckets[bucket].append({"path": path, "lines": sorted(lines)})
    buckets["base_only_measured"] = [
        {"path": path} for path in sorted(base.keys() - paired_base)
    ]
    for bucket in ("new_uncovered", "regressed", "gained"):
        buckets[bucket].sort(key=lambda entry: (-len(entry["lines"]), entry["path"]))
    return result | {"changes": buckets}


def baseline_gap(tree: Path, sha: str) -> str | None:
    paths = ("gateway/go.mod", "libs/wing-probe/uv.lock")
    present = git(tree, "ls-tree", "--name-only", sha, "--", *paths).splitlines()
    if paths[0] not in present:
        return "no_gateway"
    if paths[1] not in present:
        return "pre_standalone_probe"
    return None


def check_tree(tree: Path, sha: str) -> None:
    if git(tree, "rev-parse", "HEAD").strip() != sha or git(
        tree, "status", "--porcelain"
    ):
        raise ValueError(f"Go probe A/B requires a clean worktree checked out at {sha}")


def require_head_lock(tree: Path) -> None:
    if not (tree / "libs/wing-probe/uv.lock").is_file():
        raise ValueError("head requires a standalone locked Probe project")


def collect_side(
    args: argparse.Namespace, tree: Path, evidence: Path
) -> dict[str, Any]:
    # CI checks out each revision at the workspace root so both builds can restore target/.
    side = args.side
    result: dict[str, Any] = {
        "head_sha": args.head_ref,
        "target_sha": args.base_ref,
        "errors": [],
    }
    try:
        if not all(
            re.fullmatch(r"[0-9a-f]{40}", result[key])
            for key in ("head_sha", "target_sha")
        ):
            raise ValueError("CI measurements require pinned head and target SHAs")
        sha = args.head_ref
        if side == "base":
            sha = git(tree, "merge-base", args.base_ref, args.head_ref).strip()
        check_tree(tree, sha)
        if side == "head":
            require_head_lock(tree)
        if side == "base" and (gap := baseline_gap(tree, sha)):
            result.update(merge_base=sha, baseline_gap=gap)
        else:
            result[side], _ = measure(tree, evidence / side, sha)
            if error := result[side].get("error"):
                result["errors"].append(error)
    except (
        OSError,
        ValueError,
        LookupError,
        TypeError,
        AttributeError,
        subprocess.SubprocessError,
    ) as error:
        result["errors"].append(f"{type(error).__name__}: {error}")
    return result


def read_side(
    tree: Path, evidence: Path, sha: str, pins: dict[str, Any]
) -> tuple[dict[str, Any], LineCounts]:
    name = evidence.name
    try:
        data = json.loads((evidence / "side.json").read_text(encoding="utf-8"))
        for key in ("head_sha", "target_sha"):
            if data[key] != pins[key]:
                raise ValueError(f"{key} does not match pinned revision")
        if name == "head":
            require_head_lock(tree)
        if data["errors"] != []:
            raise ValueError("measurement failed: " + "; ".join(data["errors"]))
        if name == "base" and "baseline_gap" in pins:
            if (
                data["merge_base"] != sha
                or data["baseline_gap"] != pins["baseline_gap"]
                or name in data
            ):
                raise ValueError("baseline gap does not match pinned history")
            return {}, {}
        if not (evidence / "collection.log").stat().st_size:
            raise ValueError("empty collection.log")
        totals, counts = load_measurement(tree, evidence, sha)
        side = {"sha": sha, "evidence": name, "totals": totals}
        if data[name] != side or "baseline_gap" in data:
            raise ValueError("side summary does not match verified evidence")
        return side, counts
    except (OSError, ValueError, KeyError, TypeError, AttributeError) as error:
        return {"sha": sha, "evidence": name, "error": str(error)}, {}


def run(args: argparse.Namespace) -> int:
    tree = Path(args.head_worktree).resolve()
    work = Path(args.workdir).resolve()
    if args.side:
        evidence = work / "evidence"
        evidence.mkdir(parents=True)
        payload = collect_side(args, tree, evidence)
        (evidence / args.side).mkdir(exist_ok=True)
    else:
        payload = comparison(args, tree, work)
    Path(args.out_json).write_text(
        json.dumps(payload, indent=1) + "\n", encoding="utf-8"
    )
    for error in payload["errors"]:
        print(f"[probe-ab] {error}", file=sys.stderr)
    return int(bool(payload["errors"]))


def comparison(args: argparse.Namespace, tree: Path, work: Path) -> dict[str, Any]:
    evidence = work / "evidence"
    base_tree = (
        Path(args.base_worktree).resolve() if args.base_worktree else work / "base"
    )
    payload: dict[str, Any] = {"errors": []}

    def collect(source: Path, name: str, sha: str) -> tuple[dict[str, Any], LineCounts]:
        if args.combine:
            return read_side(source, evidence / name, sha, payload)
        return measure(source, evidence / name, sha)

    try:
        evidence.mkdir(parents=True, exist_ok=args.combine)
        if not args.combine:
            require_head_lock(tree)
        head = git(
            tree,
            "rev-parse",
            "--verify",
            "--end-of-options",
            f"{args.head_ref}^{{commit}}",
        ).strip()
        payload["head_sha"] = head
        check_tree(tree, head)

        base_counts = {}
        merge_base = None
        try:
            if re.fullmatch(r"[0-9a-f]{40}", args.base_ref):
                payload["target_sha"] = args.base_ref
            target = git(
                tree,
                "rev-parse",
                "--verify",
                "--end-of-options",
                f"{args.base_ref}^{{commit}}",
            ).strip()
            payload["target_sha"] = target
            merge_base = git(tree, "merge-base", target, head).strip()
            payload["merge_base"] = merge_base
            gap = baseline_gap(tree, merge_base)
            if gap:
                payload["baseline_gap"] = gap
                if args.combine:
                    status, _ = collect(tree, "base", merge_base)
                    if error := status.get("error"):
                        payload["errors"].append(f"base: {error}")
                print(
                    f"[probe-ab] {merge_base}: {gap}, measuring head only", flush=True
                )
            else:
                if base_tree.exists():
                    raise ValueError(f"base worktree path already exists: {base_tree}")
                git(tree, "worktree", "add", "--detach", str(base_tree), merge_base)
                try:
                    payload["base"], base_counts = collect(
                        base_tree, "base", merge_base
                    )
                finally:
                    git(tree, "worktree", "remove", "--force", str(base_tree))
        except (OSError, ValueError) as error:
            payload["errors"].append(f"base worktree: {error}")
        payload["head"], head_counts = collect(tree, "head", head)
        for name in ("base", "head"):
            if error := payload.get(name, {}).get("error"):
                payload["errors"].append(f"{name}: {error}")
        if merge_base and head_counts and "baseline_gap" not in payload:
            payload.update(
                compare(tree, merge_base, head, head_counts, base_counts or None)
            )
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        payload["errors"].append(str(error))
    return payload


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--side", choices=("base", "head"), help="collect one pinned CI checkout"
    )
    mode.add_argument(
        "--combine",
        action="store_true",
        help="verify and compare downloaded CI evidence",
    )
    parser.add_argument("--base-ref", required=True, help="pinned PR target revision")
    parser.add_argument("--head-ref", default="HEAD")
    parser.add_argument("--head-worktree", type=Path, default=COLLECTOR.parents[2])
    parser.add_argument(
        "--base-worktree", type=Path, help="unused path for detached merge-base"
    )
    parser.add_argument(
        "--workdir",
        type=Path,
        required=True,
        help="fresh scratch directory, or downloaded evidence root for --combine",
    )
    parser.add_argument("--out-json", type=Path, required=True)
    return run(parser.parse_args(argv))


if __name__ == "__main__":
    raise SystemExit(main())
