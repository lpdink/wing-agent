#!/usr/bin/env python3
"""集成（probe）覆盖率的 A/B 编排器：merge-base 与 PR head 两侧各测一遍。

**为什么是 A/B，而不是与一个写死的基线比**：覆盖率基线的数字会随场景集、平台分支、
Python 版本漂移；写进仓库的那份很快变成"没人知道它代表什么"。拿 merge-base 当基线，
两侧在同一次 run 的同类 runner 上跑，各自安装 lockfile 里的依赖，差异对应
「这个 PR 改的东西」。与 ``scripts/perf/ab.py`` 同一个范式，但不做交错多轮：
覆盖率对「同一份代码 + 同一套场景」是确定性的（±0.1pt 来自时序相关场景），
一轮足够，判定只看量级（见 ``probe_coverage_report.py`` 的持平阈值）。

    # 本地：origin/develop 的 merge-base vs 当前工作区
    uv run python scripts/ci/probe_coverage_ab.py --out-json probe-coverage-ab.json
    # 两侧同 rev（验链路通不通，应得 ~0 差异）
    uv run python scripts/ci/probe_coverage_ab.py --base-ref HEAD
    # 离线自检（不建 worktree、不跑场景）
    uv run python scripts/ci/probe_coverage_ab.py --selftest

CI 用 ``--measure-side`` 在各自的 runner 采集，再用 ``--from-artifacts`` 合成报告。
两侧都跑**各自那一版**的 ``make test-probe-cov``（同一份命令行见 Makefile 的
``PROBE_PYTEST_ARGS``）：base 侧用的是自己那份场景集与网关。代价是"PR 新增场景"
会同时出现在 head 的代码与场景里，收益是两侧都各自自洽（base 跑不动 head 的新场景）。

场景红不算基础设施故障：产物照样导出（覆盖率最需要看的正是"红在哪"），失败次数进
``notes``。缺产物（采集链路自己坏了）才让 CI 红。
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
from collections.abc import Callable
from pathlib import Path
from typing import Any

from coverage_report import python_packages

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[1]

#: 两侧产物文件名（``make test-probe-cov`` 的 ``--out-json``）。
ARTIFACT = "coverage-probe.json"
PATCH_ARTIFACT = "probe-patch.json"
#: 基线侧 worktree 的落点（复用：同一 workdir 下重复跑只换 sha）。
#: 必须与 `probe_coverage.py --data-dir`（单侧采集的临时目录，每轮整个 rmtree）**分开**：
#: 两者撞在一起时，head 侧开跑前的清理会把 base worktree 连 .venv 一起删掉。
DEFAULT_WORKDIR = "target/probe-coverage-ab"
#: 两侧都要的 uv 安装命令（``wing-cli`` 是 maturin 编译，probe 不需要它）。
UV_SYNC = ("uv", "sync", "--frozen", "--no-install-package", "wing-cli")


def git(repo: Path, *args: str) -> str:
    result = subprocess.run(
        ["git", "-C", str(repo), *args], capture_output=True, text=True, check=False
    )
    if result.returncode != 0:
        raise SystemExit(f"git {' '.join(args)} failed: {result.stderr.strip()}")
    return result.stdout.strip()


def _short(sha: str) -> str:
    return sha[:8]


def relpath(path: str) -> str:
    """覆盖率产物里的绝对路径 → 仓库相对路径（两侧 worktree 的路径不同，必须归一）。

    ``.../<tree>/libs/core/wing/x.py`` → ``core/wing/x.py``。面外路径原样返回
    （统计面由 pyproject 的 ``source`` 决定，这里不做过滤）。
    """
    if path.startswith("libs/"):
        return path[len("libs/") :]
    marker = "/libs/"
    return path.split(marker, 1)[1] if marker in path else path


def source_lines(tree: Path, rel: str) -> list[str] | None:
    """一侧某文件的源码行（读不到返回 None：文件不在这一侧）。"""
    try:
        return (tree / "libs" / rel).read_text(encoding="utf-8").splitlines()
    except OSError:
        return None


def normalize(data: dict[str, Any]) -> dict[str, Any]:
    """``coverage json`` → 与路径无关的形状（行集合 + 总数）。

    行集合是**细节对比的唯一依据**：三个桶（新增未覆盖 / 掉落 / 新增覆盖）都要
    逐行求差，光有覆盖率数字分不清"加了代码"与"场景变弱了"。
    """
    files: dict[str, Any] = {}
    for path, entry in (data.get("files") or {}).items():
        if not isinstance(entry, dict):
            continue
        executed = sorted(int(line) for line in entry.get("executed_lines", []))
        missing = sorted(int(line) for line in entry.get("missing_lines", []))
        files[relpath(path)] = {
            "executed": executed,
            "missing": missing,
            "statements": len(executed) + len(missing),
        }
    totals = data.get("totals") or {}
    return {
        "totals": {
            key: totals.get(key)
            for key in (
                "percent_covered",
                "percent_statements_covered",
                "percent_branches_covered",
                "num_statements",
                "num_branches",
            )
        },
        "files": files,
        "packages": {name: percent for name, percent, _, _ in python_packages(data)},
    }


def _sets(entry: dict[str, Any] | None) -> tuple[set[int], set[int]]:
    if not entry:
        return set(), set()
    return set(entry.get("executed", [])), set(entry.get("missing", []))


def diff(
    base: dict[str, Any],
    head: dict[str, Any],
    *,
    same_text: Callable[[str], bool] | None = None,
) -> dict[str, Any]:
    """逐文件逐行求差 → 三个桶 + 只在单侧存在的文件。

    - ``new_uncovered``：**head 才有的语句**且没被执行——"该补场景"的清单；
    - ``regressed``：两侧都有、base 执行过、head 没执行——回归信号；
    - ``gained``：base 没执行、head 执行了（含新语句被覆盖）——PR 打通的路径；
    - ``changed``：**源码两侧不同**的文件，只给计数口径（语句 / 覆盖 / 未覆盖）。
      行号只在「两侧源码逐字相同」的文件上可比：插一行就能让整份文件的行号错位，
      按行号求差会把稳定的覆盖读成"掉了 + 新增"两堆假信号。``same_text`` 是判定口
      （默认全按不可比处理，自检里显式给）。
    - ``added_files`` / ``removed_files``：只在一侧存在的文件。

    文件在面内而某一侧读不到源码（产物陈旧 / 树不完整）时按不可比处理。
    """
    base_files, head_files = base["files"], head["files"]
    buckets: dict[str, list[dict[str, Any]]] = {
        "new_uncovered": [],
        "regressed": [],
        "gained": [],
        "changed": [],
        "added_files": [],
        "removed_files": [],
    }
    comparable = same_text or (lambda _path: False)
    for path in sorted(set(base_files) | set(head_files)):
        b_exec, b_miss = _sets(base_files.get(path))
        h_exec, h_miss = _sets(head_files.get(path))
        if path not in head_files:
            buckets["removed_files"].append({"path": path})
            continue
        added = path not in base_files
        if added:
            buckets["added_files"].append({"path": path})
        # 新增文件没有"跨版本对齐"问题（base 侧为空，全部语句都算新增）；只有
        # 两侧都存在的文件才需要源码判等。
        if not added and not comparable(path):
            before = _counts(base_files[path])
            after = _counts(head_files[path])
            if before != after:
                buckets["changed"].append({"path": path, "base": before, "head": after})
            continue
        b_stmts, h_stmts = b_exec | b_miss, h_exec | h_miss
        new_uncovered = (h_stmts - b_stmts) & h_miss
        regressed = (b_stmts & h_stmts) & b_exec & h_miss
        gained = ((b_stmts & h_stmts) & b_miss & h_exec) | (
            (h_stmts - b_stmts) & h_exec
        )
        for name, lines in (
            ("new_uncovered", new_uncovered),
            ("regressed", regressed),
            ("gained", gained),
        ):
            if lines:
                buckets[name].append({"path": path, "lines": sorted(lines)})
    for name in ("new_uncovered", "regressed", "gained"):
        buckets[name].sort(key=lambda item: (-len(item["lines"]), item["path"]))
    return buckets


def _counts(entry: dict[str, Any]) -> dict[str, int]:
    """一个文件的计数口径（行号不可比时的替代读法）。"""
    executed, missing = _sets(entry)
    return {
        "statements": len(executed) + len(missing),
        "covered": len(executed),
        "missing": len(missing),
    }


#: 跑一侧所需的子进程环境：`uv run` 默认会重新同步、把显式跳过的 wing-cli
#: （maturin / Rust 编译）装回来 —— `UV_NO_SYNC=1` 是本仓库明文约定（ci.yml / perf.yml）。
NO_SYNC_ENV = {"UV_NO_SYNC": "1"}


def _run(
    command: list[str], cwd: Path, label: str, env: dict[str, str] | None = None
) -> int:
    print(f"[probe-ab] {label}: {' '.join(command)} (cwd={cwd})", flush=True)
    return subprocess.call(command, cwd=str(cwd), env=dict(os.environ, **(env or {})))


def measure(side_dir: Path, artifact: Path) -> dict[str, Any]:
    """一侧的采集：install → ``make test-probe-cov`` → 读产物。

    **基线侧不可测是合法状态**：采集链路本身也是被引入的代码，第一次落地时
    merge-base 上还没有 ``test-probe-cov`` 这个 target（更早的分支同理）。那时基线侧
    返回 ``available: False``，报告退化成"只有本 PR 的读数"，而不是把它当成基础设施
    故障——判断依据就是产物在不在：场景红照样有产物，链路缺失没有。
    """
    if _run(list(UV_SYNC), side_dir, "uv sync") != 0:
        return {"available": False, "run_status": None, "reason": "uv sync failed"}
    artifact.unlink(missing_ok=True)  # 残留的旧产物会让失败的一侧看起来"有数据"
    status = _run(
        ["make", "test-probe-cov"], side_dir, "probe coverage", env=NO_SYNC_ENV
    )
    if not artifact.is_file():
        return {
            "available": False,
            "run_status": status,
            "reason": f"no {ARTIFACT} (make exit status {status})",
        }
    data = json.loads(artifact.read_text(encoding="utf-8"))
    return {"available": True, "coverage": data, "run_status": status}


def require_head(head: dict[str, Any]) -> None:
    if not head["available"]:
        raise SystemExit(
            f"head side produced no {ARTIFACT} ({head['reason']}) — "
            "the probe coverage lane itself is broken"
        )


def write_json(path: Path, payload: dict[str, Any]) -> None:
    path.write_text(
        json.dumps(payload, ensure_ascii=False, indent=1) + "\n", encoding="utf-8"
    )


def read_measurements(
    directory: Path, head_sha: str
) -> tuple[dict[str, Any], dict[str, Any]]:
    base = json.loads(
        (directory / "probe-coverage-base.json").read_text(encoding="utf-8")
    )
    head = json.loads(
        (directory / "probe-coverage-head.json").read_text(encoding="utf-8")
    )
    if head["sha"] != head_sha or base["head_sha"] != head_sha:
        raise SystemExit("coverage measurements do not match the checked-out head")
    require_head(head)
    return base, head


def patch_input(coverage: dict[str, Any], measured_tree: Path) -> dict[str, Any]:
    """把 head 采集路径转成仓库相对路径，供另一 runner 上的 patch 门禁读取。"""
    files: dict[str, Any] = {}
    for name, entry in (coverage.get("files") or {}).items():
        path = Path(name)
        if path.is_relative_to(measured_tree):
            name = path.relative_to(measured_tree).as_posix()
        files[name] = entry
    return {"files": files}


def materialize_worktree(repo: Path, path: Path, sha: str) -> None:
    """``--detach`` 摆一份基线代码（与 ``scripts/perf/ab.py`` 同一套做法）。"""
    if path.exists():
        subprocess.run(
            ["git", "-C", str(repo), "worktree", "remove", "--force", str(path)],
            capture_output=True,
            check=False,
        )
        shutil.rmtree(path, ignore_errors=True)
    git(repo, "worktree", "prune")
    git(repo, "worktree", "add", "--detach", str(path), sha)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        prog="probe_coverage_ab.py",
        description="Measure integration (probe) coverage on merge-base vs head.",
        epilog=("example:\n  probe_coverage_ab.py --out-json probe-coverage-ab.json"),
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument(
        "--base-ref",
        default="origin/develop",
        help="baseline revision (default: origin/develop; `HEAD` = head, for a smoke run)",
    )
    parser.add_argument(
        "--head-ref", default="HEAD", help="head revision (default: HEAD)"
    )
    parser.add_argument(
        "--head-worktree",
        default=str(REPO_ROOT),
        help="worktree to measure as head (default: this repository)",
    )
    parser.add_argument(
        "--workdir",
        default=str(REPO_ROOT / DEFAULT_WORKDIR),
        help="scratch dir for the base worktree + raw artifacts",
    )
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument(
        "--measure-side", choices=("base", "head"), help="measure one side for CI"
    )
    modes.add_argument(
        "--from-artifacts", type=Path, help="compare the two CI measurement JSON files"
    )
    parser.add_argument(
        "--out-json", type=Path, help="output payload (required unless --selftest)"
    )
    parser.add_argument(
        "--selftest", action="store_true", help="offline self-checks, nothing measured"
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.selftest:
        return _run_selftest()
    if not args.out_json:
        raise SystemExit("--out-json is required (unless --selftest)")

    head_dir = Path(args.head_worktree).resolve()
    workdir = Path(args.workdir).resolve()
    workdir.mkdir(parents=True, exist_ok=True)
    base_dir = workdir / "base"
    head_sha = git(head_dir, "rev-parse", args.head_ref)
    print(f"[probe-ab] head {args.head_ref} → {head_sha}", flush=True)

    notes: list[str] = []
    if git(head_dir, "status", "--porcelain", "--untracked-files=no"):
        notes.append("head 工作区有未提交改动：head 侧数字对应工作区，不对应任何 sha")
    head_artifact = head_dir / ARTIFACT
    if args.measure_side == "head":
        head = measure(head_dir, head_artifact)
        require_head(head)
        write_json(args.out_json, {"sha": head_sha, "worktree": str(head_dir), **head})
        return 0

    if args.from_artifacts:
        base, head = read_measurements(args.from_artifacts, head_sha)
        base_sha = base["sha"]
        base_ref = base["ref"]
        if base["available"]:
            materialize_worktree(head_dir, base_dir, base_sha)
        head_artifact = workdir / ARTIFACT
        write_json(head_artifact, patch_input(head["coverage"], Path(head["worktree"])))
    else:
        base_ref = args.base_ref
        base_sha = git(head_dir, "merge-base", base_ref, head_sha)
        print(f"[probe-ab] base {base_ref} → {base_sha}", flush=True)
        materialize_worktree(head_dir, base_dir, base_sha)
        print("[probe-ab] measuring base side …", flush=True)
        base = measure(base_dir, base_dir / ARTIFACT)
        if args.measure_side == "base":
            write_json(
                args.out_json,
                {"sha": base_sha, "ref": base_ref, "head_sha": head_sha, **base},
            )
            return 0
        print("[probe-ab] measuring head side …", flush=True)
        head = measure(head_dir, head_artifact)
        require_head(head)

    patch: dict[str, Any] | None = None
    # 增量（改动行 ∩ 集成覆盖率）：head 侧的产物 + merge-base 的 diff。口径与单测
    # 增量门禁**完全一致**（复用 patch_coverage.py），差别只在数据源，以及本轮
    # `--min 0`（只算数字、不判定）。
    status = _run(
        [
            sys.executable,
            str(HERE / "patch_coverage.py"),
            "--lang",
            "python",
            "--coverage",
            str(head_artifact),
            "--base",
            base_sha,
            "--min",
            "0",
            "--out-json",
            str(workdir / PATCH_ARTIFACT),
        ],
        head_dir,
        "incremental probe coverage",
    )
    patch_path = workdir / PATCH_ARTIFACT
    if status == 0 and patch_path.is_file():
        patch = json.loads(patch_path.read_text(encoding="utf-8"))
    else:
        notes.append(
            "增量（集成）覆盖率没有算出来（`patch_coverage.py` 退出码 "
            f"{status}）—— 未覆盖的改动行清单缺失"
        )

    if not base["available"]:
        notes.append(
            f"基线侧不可测（`{_short(base_sha)}` 上还没有采集链路：{base['reason']}）"
            "——本轮只报本 PR 的读数，没有对比"
        )
    for side, name in ((base, "base"), (head, "head")):
        if side["available"] and side["run_status"] != 0:
            notes.append(
                f"{name} 侧场景有失败（`make test-probe-cov` 退出码 {side['run_status']}）"
                "——数字可能不完整，见该侧日志"
            )

    head_normalized = normalize(head["coverage"])
    if base["available"]:

        def same_text(rel: str) -> bool:
            """行号可比 = 两侧同一文件的源码逐字相同。"""
            before = source_lines(base_dir, rel)
            after = source_lines(head_dir, rel)
            return before is not None and before == after

        base_normalized = normalize(base["coverage"])
        changes = diff(base_normalized, head_normalized, same_text=same_text)
        base_payload: dict[str, Any] | None = {
            "sha": base_sha,
            "ref": base_ref,
            **base_normalized,
        }
    else:
        changes = {}
        base_payload = None
    payload = {
        "base": base_payload,
        "head": {"sha": head_sha, "ref": args.head_ref, **head_normalized},
        "changes": changes,
        "patch": patch,
        "notes": notes,
    }
    write_json(args.out_json, payload)
    print(f"[probe-ab] wrote {args.out_json}", flush=True)
    return 0


# ─── 自检 ────────────────────────────────────────────────────────


def _run_selftest() -> int:
    """离线自检：路径归一 + 三个桶的行级判定（不建 worktree、不跑场景）。"""
    failures: list[str] = []

    def check(name: str, condition: bool, detail: str = "") -> None:
        if condition:
            print(f"[selftest] ok   {name}")
        else:
            failures.append(name)
            print(f"[selftest] FAIL {name}: {detail}")

    check(
        "relpath strips the tree prefix",
        relpath("/w/tree-a/libs/core/wing/x.py") == "core/wing/x.py",
    )
    check(
        "relpath keeps out-of-face paths",
        relpath("/w/tree-a/scripts/x.py") == "/w/tree-a/scripts/x.py",
    )
    check(
        "relpath passes through json-relative keys",
        relpath("libs/core/wing/x.py") == "core/wing/x.py",
    )
    measured_tree = Path("/runner/head")
    check(
        "patch input is portable across runner worktrees",
        patch_input(
            {
                "files": {
                    "/runner/head/libs/core/wing/x.py": {"executed_lines": [3]},
                    "libs/wing-sdk/wing_sdk/y.py": {"missing_lines": [4]},
                    "/runner/head-other/z.py": {"executed_lines": [1]},
                }
            },
            measured_tree,
        )
        == {
            "files": {
                "libs/core/wing/x.py": {"executed_lines": [3]},
                "libs/wing-sdk/wing_sdk/y.py": {"missing_lines": [4]},
                "/runner/head-other/z.py": {"executed_lines": [1]},
            }
        },
    )

    with tempfile.TemporaryDirectory() as tmp:
        artifacts = Path(tmp)
        base_file = artifacts / "probe-coverage-base.json"
        head_file = artifacts / "probe-coverage-head.json"
        base_measurement = {
            "head_sha": "a" * 40,
            "available": False,
            "reason": "no coverage",
        }
        head_measurement = {
            "sha": "a" * 40,
            "available": True,
            "coverage": {"files": {}},
        }
        write_json(base_file, base_measurement)
        write_json(head_file, head_measurement)
        check(
            "read both side artifacts even when the base is unavailable",
            read_measurements(artifacts, "a" * 40)
            == (base_measurement, head_measurement),
        )
        write_json(base_file, {**base_measurement, "head_sha": "b" * 40})
        try:
            read_measurements(artifacts, "a" * 40)
        except SystemExit as exc:
            check("reject an artifact for a different head", "do not match" in str(exc))
        else:
            check("reject an artifact for a different head", False)

    def side(executed: dict[str, list[int]], missing: dict[str, list[int]]) -> dict:
        paths = set(executed) | set(missing)
        return {
            "files": {
                path: {
                    "executed": executed.get(path, []),
                    "missing": missing.get(path, []),
                }
                for path in paths
            }
        }

    base = side({"a.py": [1, 2]}, {"a.py": [3], "b.py": [10]})
    head = side(
        {"a.py": [1], "b.py": [10], "c.py": [20]},
        {"a.py": [2, 3], "c.py": [21]},
    )
    buckets = diff(base, head, same_text=lambda _path: True)
    check(
        "regressed line (covered in base, missing in head)",
        buckets["regressed"] == [{"path": "a.py", "lines": [2]}],
        str(buckets["regressed"]),
    )
    check(
        "gained lines (missing in base, covered in head; incl. new covered statements)",
        buckets["gained"]
        == [{"path": "b.py", "lines": [10]}, {"path": "c.py", "lines": [20]}],
        str(buckets["gained"]),
    )
    check(
        "new uncovered line (new statement, not executed)",
        buckets["new_uncovered"] == [{"path": "c.py", "lines": [21]}],
        str(buckets["new_uncovered"]),
    )
    check(
        "added file recorded",
        buckets["added_files"] == [{"path": "c.py"}],
        str(buckets["added_files"]),
    )
    check("no removed files", buckets["removed_files"] == [])

    counts = diff(
        side({"a.py": [1, 2, 3]}, {}),
        side({"a.py": [1]}, {"a.py": [2, 3]}),
        same_text=lambda _path: False,
    )
    check(
        "changed file falls back to counts",
        counts["changed"]
        == [
            {
                "path": "a.py",
                "base": {"statements": 3, "covered": 3, "missing": 0},
                "head": {"statements": 3, "covered": 1, "missing": 2},
            }
        ],
        str(counts["changed"]),
    )
    check("changed file produces no line buckets", counts["regressed"] == [])

    class _Sides(dict):
        """假的 base/head 源码（只实现 diff 需要的接口）。"""

    removed = diff(side({"d.py": [1]}, {}), side({}, {}), same_text=lambda _p: True)
    check(
        "removed file recorded",
        removed["removed_files"] == [{"path": "d.py"}],
        str(removed["removed_files"]),
    )
    check("removed file is not a regression", removed["regressed"] == [])

    normalized = normalize(
        {
            "totals": {"percent_covered": 50.0, "num_statements": 2},
            "files": {
                "/w/libs/core/wing/x.py": {
                    "executed_lines": [3],
                    "missing_lines": [4],
                    "summary": {"covered_lines": 1, "num_statements": 2},
                },
                "libs/wing-sdk/wing_sdk/x.py": {
                    "summary": {
                        "covered_lines": 2,
                        "num_statements": 2,
                        "covered_branches": 1,
                        "num_branches": 2,
                    },
                },
            },
        }
    )
    check(
        "normalize keeps line sets and totals",
        normalized["files"]["core/wing/x.py"]["missing"] == [4]
        and normalized["totals"]["percent_covered"] == 50.0
        and normalized["packages"] == {"wing": 50.0, "wing_sdk": 75.0},
        str(normalized),
    )

    if failures:
        print(f"[selftest] {len(failures)} failure(s)", file=sys.stderr)
        return 1
    print("[selftest] all checks passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
