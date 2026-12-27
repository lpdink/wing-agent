#!/usr/bin/env python3
"""Go、Python 和 Rust 覆盖率数据 → PR 评论 markdown。

CI 的各语言 check job 产出机器可读覆盖率和增量门禁的 patch JSON。本脚本按
PR 目标分支选取 Python + Rust 或 Go + Rust，合成一条 `<!-- wing-coverage -->`
sticky 评论。Go 总量复用本轮单测数据，并与 PR base 和 head 的 merge-base 比较。
Go 的改动行判定直接取 gate JSON，使用 PR base 到本轮合并提交的差异。
数据源缺失时，对应行显示 `—` 并在「注意」里说明。

    python3 scripts/ci/coverage_report.py \
        --python-json coverage-python.json --rust-json coverage-rust.json \
        --patch-python patch-python.json --patch-rust patch-rust.json \
        --out-md comment-body.md --run-url https://github.com/.../actions/runs/123
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from dataclasses import dataclass
from html import escape
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[1]

#: 评论唯一标识：sticky_comment.py 据此查找 / 更新同一条评论。
MARKER = "<!-- wing-coverage -->"

#: 单文件最多列出的未覆盖行条数（超出以 `…` 收尾，避免大 PR 把评论撑爆）。
MAX_MISSING_ENTRIES = 20

#: 未覆盖行的折叠块最多列出的文件数（超出只计数，避免大 PR 把评论撑爆）。
MAX_MISSING_FILES = 30

# Shared display guidance for small differences. Never adjust a coverage gate.
FLAT_PT = 0.2


def go_noise_note(delta: float) -> str:
    if delta and round(abs(delta), 2) < FLAT_PT:
        return f"（变化小于 {FLAT_PT} 个百分点，可能是测量噪声）"
    return ""


def _read_json(path: str) -> dict[str, Any] | None:
    """读一份 JSON 产物；读不出（缺失 / 坏 JSON）返回 None，由调用方走「数据缺失」分支。"""
    try:
        data = json.loads(Path(path).read_text(encoding="utf-8"))
    except (OSError, UnicodeError, json.JSONDecodeError) as error:
        print(f"warning: cannot read {path}: {error}", file=sys.stderr)
        return None
    return data if isinstance(data, dict) else None


def load_patch_min() -> float | None:
    """Makefile 的 PATCH_COV_MIN → 增量覆盖率阈值（门禁与评论的唯一事实来源）。"""
    try:
        text = (REPO_ROOT / "Makefile").read_text(encoding="utf-8")
    except OSError:
        return None
    matched = re.search(r"^PATCH_COV_MIN\s*[:?]?=\s*([0-9.]+)", text, re.M)
    return float(matched.group(1)) if matched else None


def python_totals(data: dict[str, Any]) -> tuple[float, int, int] | None:
    """Python 总计 → (覆盖率, 语句数, 分支数)。

    口径与 `coverage report` 的 Cover 列一致：语句 + 分支合并
    （(covered_lines + covered_branches) / (statements + branches)）；
    `percent_covered` 已是该口径，这里只在聚合分包时重算。
    """
    totals = data.get("totals")
    if not isinstance(totals, dict) or "percent_covered" not in totals:
        return None
    percent = totals.get("percent_covered")
    if not isinstance(percent, int | float):
        return None
    return (
        float(percent),
        int(totals.get("num_statements", 0)),
        int(totals.get("num_branches", 0)),
    )


def python_packages(data: dict[str, Any]) -> list[tuple[str, float, int, int]]:
    """按包聚合（wing / wing_sdk）；返回 [(包名, 覆盖率, 语句数, 分支数)]，覆盖率升序。"""
    files = data.get("files")
    if not isinstance(files, dict):
        return []
    agg: dict[str, list[int]] = {}
    for path, entry in files.items():
        parts = Path(path).parts
        if "wing_sdk" in parts:
            package = "wing_sdk"
        elif "wing" in parts:
            package = "wing"
        else:
            continue
        summary = entry.get("summary", {}) if isinstance(entry, dict) else {}
        numbers = agg.setdefault(package, [0, 0, 0, 0])
        numbers[0] += int(summary.get("covered_lines", 0))
        numbers[1] += int(summary.get("num_statements", 0))
        numbers[2] += int(summary.get("covered_branches", 0))
        numbers[3] += int(summary.get("num_branches", 0))
    rows = []
    for package, (cov_lines, stmts, cov_branches, branches) in agg.items():
        total = stmts + branches
        percent = (cov_lines + cov_branches) * 100.0 / total if total else 0.0
        rows.append((package, percent, stmts, branches))
    return sorted(rows, key=lambda row: row[1])


def rust_totals(data: dict[str, Any]) -> tuple[float, float] | None:
    """Rust 总计 → (行覆盖率, 区域覆盖率)。"""
    try:
        totals = data["data"][0]["totals"]
        return float(totals["lines"]["percent"]), float(totals["regions"]["percent"])
    except (KeyError, IndexError, TypeError, ValueError):
        return None


def rust_crates(data: dict[str, Any]) -> list[tuple[str, float, float]]:
    """按 crate 聚合；返回 [(crate, 行覆盖率, 区域覆盖率)]，行覆盖率升序。"""
    try:
        files = data["data"][0]["files"]
    except (KeyError, IndexError, TypeError):
        return []
    agg: dict[str, list[int]] = {}
    for entry in files:
        if not isinstance(entry, dict):
            continue
        matched = re.search(r"/crates/([^/]+)/", str(entry.get("filename", "")))
        if not matched:
            continue
        summary = entry.get("summary", {})
        numbers = agg.setdefault(matched.group(1), [0, 0, 0, 0])
        numbers[0] += int(summary.get("lines", {}).get("covered", 0))
        numbers[1] += int(summary.get("lines", {}).get("count", 0))
        numbers[2] += int(summary.get("regions", {}).get("covered", 0))
        numbers[3] += int(summary.get("regions", {}).get("count", 0))
    rows = []
    for crate, (cov_lines, lines, cov_regions, regions) in agg.items():
        line_pct = cov_lines * 100.0 / lines if lines else 0.0
        region_pct = cov_regions * 100.0 / regions if regions else 0.0
        rows.append((crate, line_pct, region_pct))
    return sorted(rows, key=lambda row: row[1])


def _fmt(percent: float | None, digits: int) -> str:
    return f"{percent:.{digits}f}%" if percent is not None else "—"


def _fmt_lines(lines: list[int]) -> str:
    """[12, 13, 14, 33] → "12-14, 33"（连续段压缩；超长截断）。"""
    entries: list[str] = []
    start = prev = None
    for line in lines:
        if start is None:
            start = prev = line
        elif line == prev + 1:
            prev = line
        else:
            entries.append(f"{start}" if start == prev else f"{start}-{prev}")
            start = prev = line
    if start is not None:
        entries.append(f"{start}" if start == prev else f"{start}-{prev}")
    if len(entries) > MAX_MISSING_ENTRIES:
        kept = entries[:MAX_MISSING_ENTRIES]
        return ", ".join(kept) + ", …"
    return ", ".join(entries)


def _patch_row(lang: str, patch: dict[str, Any] | None, threshold: float | None) -> str:
    """增量覆盖率表格的一行：语言 | 改动行覆盖 | 覆盖/可执行 | 门禁 | 状态。

    无改动可执行行 = 判过（`✅ 无改动行`）；产物缺失 = 未判定（原因进「注意」区）。
    """
    gate = _fmt(threshold, 1)
    if patch is None:
        return f"| {lang} | — | — | ≥ {gate} | — |"
    percent = patch.get("percent")
    covered, total = patch.get("covered"), patch.get("total")
    if percent is None:
        # 无改动可执行行（纯文档 / 配置 PR）是**判过**；产物缺失才是未判定（原因进「注意」区）。
        status = "⏭️ 未判定" if patch.get("skipped") else "✅ 无改动行"
        return f"| {lang} | — | — | ≥ {gate} | {status} |"
    status = "✅" if patch.get("ok") else "❌"
    return (
        f"| {lang} | {_fmt(float(percent), 1)} | {covered} / {total} "
        f"| ≥ {gate} | {status} |"
    )


def _patch_missing_details(*patches: dict[str, Any] | None) -> list[str]:
    """把未覆盖的改动行放在一个折叠块。"""
    entries: list[str] = []
    total_missing = 0
    omitted = 0
    for patch in patches:
        if not patch:
            continue
        for file in patch.get("files", []):
            missing = file.get("missing") or []
            if not missing:
                continue
            total_missing += len(missing)
            if len(entries) >= MAX_MISSING_FILES:
                omitted += 1
                continue
            entries.append(f"| `{file.get('path')}` | {_fmt_lines(missing)} |")
    if not entries:
        return []
    block = [
        "",
        "<details>",
        f"<summary>未覆盖的改动行（{total_missing} 行）</summary>",
        "",
        "| 文件 | 未覆盖行 |",
        "| --- | --- |",
        *entries,
    ]
    if omitted:
        block.append(f"| … | 其余 {omitted} 个文件省略 |")
    block += ["", "</details>"]
    return block


@dataclass
class GoUnitReport:
    totals: dict[str, Any] | None
    patch: dict[str, Any] | None
    result: str
    unit_result: str
    gate_result: str
    current_sha: str
    pr_head_sha: str
    base_sha: str
    merge_base: str


def _go_numbers(data: Any) -> tuple[int, int] | None:
    if not isinstance(data, dict):
        return None
    covered, total = data.get("covered"), data.get("total")
    if type(covered) is int and type(total) is int and 0 <= covered <= total:
        return covered, total
    return None


def _go_patch(data: dict[str, Any] | None, base_sha: str) -> dict[str, Any] | None:
    if not data or not base_sha or data.get("lang") != "go":
        return None
    if data.get("base") != base_sha or data.get("merge_base") != base_sha:
        return None
    if not isinstance(data.get("min"), int | float) or not isinstance(
        data.get("ok"), bool
    ):
        return None
    numbers = _go_numbers(data)
    files = data.get("files")
    if numbers is None or not isinstance(files, list):
        return None
    for file in files:
        if (
            _go_numbers(file) is None
            or not isinstance(file.get("path"), str)
            or not isinstance(file.get("missing"), list)
            or any(type(line) is not int for line in file["missing"])
        ):
            return None
    if numbers[1] and not isinstance(data.get("percent"), int | float):
        return None
    return data


def _go_patch_row(go: GoUnitReport, patch_min: float | None) -> str:
    patch = go.patch
    threshold = patch["min"] if patch is not None else patch_min
    if patch is not None and patch.get("error"):
        return f"| Go 单测（行） | — | — | ≥ {_fmt(threshold, 1)} | ❌ 判定失败 |"
    if patch is not None and patch["total"] == 0:
        return f"| Go 单测（行） | — | 0 / 0 | ≥ {_fmt(threshold, 1)} | ✅ 无改动行 |"
    return _patch_row("Go 单测（行）", patch, threshold)


def _go_file_details(patch: dict[str, Any] | None) -> list[str]:
    if not patch or not patch["files"]:
        return []
    files = sorted(patch["files"], key=lambda file: not file["missing"])
    missing = patch["total"] - patch["covered"]
    out = [
        "",
        "<details>",
        f"<summary>Go 改动行（{len(files)} 个文件，{missing} 行未覆盖）</summary>",
        "",
        "| 文件 | 覆盖 / 可执行 | 未覆盖行 |",
        "| --- | --- | --- |",
    ]
    for file in files[:MAX_MISSING_FILES]:
        path = escape(file["path"].replace("\n", r"\n")).replace("|", "&#124;")
        out.append(
            f"| <code>{path}</code> | {file['covered']} / {file['total']} "
            f"| {_fmt_lines(file['missing']) or '—'} |"
        )
    if len(files) > MAX_MISSING_FILES:
        out.append(f"| 其余 {len(files) - MAX_MISSING_FILES} 个文件省略 | — | — |")
    return [*out, "", "</details>"]


def _go_sample(data: Any) -> tuple[str, float | None]:
    numbers = _go_numbers(data)
    if numbers is None or numbers[1] == 0 or data.get("error"):
        return "—", None
    covered, total = numbers
    percent = 100.0 * covered / total
    return f"{covered} / {total}（{percent:.2f}%）", percent


def _go_totals(go: GoUnitReport) -> tuple[list[str], list[str]]:
    notes: list[str] = []
    if go.result != "success":
        notes.append(f"- **Go**：Go Check 结果 `{go.result or '未知'}`。")
    if not go.merge_base:
        notes.append("- **Go**：无法解析本轮 PR 的 merge-base，见 Go Check 日志。")
    if go.patch is None:
        notes.append(
            f"- **Go**：缺少有效的增量门禁产物（门禁步骤 `{go.gate_result or '未知'}`）。"
        )
    elif go.patch.get("error"):
        error = escape(str(go.patch["error"]).split("\n", 1)[0][:400])
        notes.append(f"- **Go**：增量门禁无法判定，<code>{error}</code>。")
    elif not go.patch["ok"]:
        notes.append("- **Go**：改动行覆盖率低于门禁，未覆盖行见上。")
    removed_tests = go.patch.get("removed_tests") if go.patch else None
    if removed_tests:
        removed = sum(file["lines"] for file in removed_tests)
        notes.append(f"- **Go**：净删除测试 {removed} 行，删除行不计入增量覆盖率。")

    data = go.totals or {}
    if go.unit_result != "success":
        notes.append(
            f"- **Go**：本轮单测步骤 `{go.unit_result or '未知'}`，总量不可用。"
            "如有增量门禁数字，测试覆盖数据可能不完整。"
        )
        data = {}
    elif (
        not data
        or data.get("current_sha") != go.current_sha
        or data.get("merge_base") != go.merge_base
    ):
        notes.append("- **Go**：缺少与本轮 SHA 匹配的单测总量产物，见 Go Check 日志。")
        data = {}
    current, baseline = data.get("current"), data.get("baseline")
    current_text, current_pct = _go_sample(current)
    baseline_text, baseline_pct = _go_sample(baseline)
    if current_pct is None and data:
        notes.append("- **Go**：本轮覆盖率剖面缺失、为空或不完整，见 Go Check 日志。")
        if isinstance(current, dict) and current.get("error"):
            error = escape(str(current["error"]).split("\n", 1)[0][:400])
            notes[-1] += f" <code>{error}</code>"
    if baseline_pct is None and data and go.merge_base:
        reason = baseline.get("error") if isinstance(baseline, dict) else None
        notes.append(
            f"- **Go**：{escape(str(reason or '基线覆盖率不可用，见 Go Check 日志'))}。"
        )
    diff = "—"
    if current_pct is not None and baseline_pct is not None:
        delta = current_pct - baseline_pct
        diff = f"{delta:+.2f} pp{go_noise_note(delta)}"
    if baseline_pct is not None and baseline.get("reused") is True:
        baseline_text += "（复用本轮）"
    out = [
        "",
        "#### Go 单测可执行行",
        "",
        "| 基线覆盖 / 可执行 | 本轮覆盖 / 可执行 | 变化 |",
        "| --- | --- | --- |",
        f"| {baseline_text} | {current_text} | {diff} |",
        "",
        f"- 基线（merge-base）`{go.merge_base or '—'}`",
        f"- 本轮（门禁测试的合并提交）`{go.current_sha or '—'}`",
        f"- PR head `{go.pr_head_sha or '—'}` · PR base `{go.base_sha or '—'}`",
    ]
    return out, notes


def render(
    python_data: dict[str, Any] | None,
    rust_data: dict[str, Any] | None,
    patch_python: dict[str, Any] | None,
    patch_rust: dict[str, Any] | None,
    python_result: str | None,
    rust_result: str | None,
    run_url: str | None,
    *,
    go: GoUnitReport | None = None,
) -> str:
    patch_min = load_patch_min()
    py_totals = python_totals(python_data) if python_data else None
    rs_totals = rust_totals(rust_data) if rust_data else None

    out: list[str] = [MARKER, "", "## 📊 覆盖率", ""]
    if go is None and py_totals is None and rs_totals is None:
        out += [
            "❌ 本轮没有取到覆盖率数据 —— 两个 job 都没有产出可读的覆盖率产物。",
            "",
        ]

    # 增量（门禁）：这个 PR 的改动行 —— 状态就是 merge 门禁的判定。
    out += ["### 增量覆盖率（门禁）", ""]
    out += [
        "| 语言 | 改动行覆盖 | 覆盖 / 可执行 | 门禁 | 状态 |",
        "| --- | --- | --- | --- | --- |",
    ]
    if go is None:
        out.append(_patch_row("Python（语句行）", patch_python, patch_min))
    else:
        out.append(_go_patch_row(go, patch_min))
    out.append(_patch_row("Rust（行）", patch_rust, patch_min))
    out += _patch_missing_details(patch_python, patch_rust)
    if go is not None:
        out += _go_file_details(go.patch)

    # 总量（参考）：不再是门禁，只看趋势。
    out += ["", "### 总量（参考）", ""]
    out += ["| 范围 | 指标 | 覆盖率 |", "| --- | --- | --- |"]
    if go is None:
        out.append(
            "| Python（`wing` + `wing_sdk`） | 语句 + 分支 | "
            f"{_fmt(py_totals[0] if py_totals else None, 1)} |"
        )
    out.append(
        f"| Rust（workspace） | 行 | {_fmt(rs_totals[0] if rs_totals else None, 2)} |"
    )
    out.append(
        f"| Rust（workspace） | 区域 | {_fmt(rs_totals[1] if rs_totals else None, 2)} |"
    )

    notes: list[str] = []
    if go is not None:
        totals, notes = _go_totals(go)
        out += totals

    if python_data:
        packages = python_packages(python_data)
        if packages:
            files = len(python_data.get("files", {}))
            out += [
                "",
                "<details>",
                f"<summary>Python 分包（{files} 个文件）</summary>",
                "",
                "| 包 | 覆盖率 | 语句 | 分支 |",
                "| --- | --- | --- | --- |",
            ]
            out += [
                f"| `{package}` | {_fmt(percent, 1)} | {stmts} | {branches} |"
                for package, percent, stmts, branches in packages
            ]
            out += ["", "</details>"]

    if rust_data:
        crates = rust_crates(rust_data)
        if crates:
            files = len(rust_data["data"][0].get("files", []))
            out += [
                "",
                "<details>",
                f"<summary>Rust 分 crate（{files} 个文件）</summary>",
                "",
                "| crate | 行 | 区域 |",
                "| --- | --- | --- |",
            ]
            out += [
                f"| {crate} | {_fmt(line_pct, 2)} | {_fmt(region_pct, 2)} |"
                for crate, line_pct, region_pct in crates
            ]
            out += ["", "</details>"]

    languages = [("Rust", rust_data, rust_result, patch_rust)]
    if go is None:
        languages.insert(0, ("Python", python_data, python_result, patch_python))
    for name, data, result, patch in languages:
        if data is None:
            notes.append(
                f"- **{name}**：没有找到覆盖率产物（job 结果：`{result or '未知'}`）"
                " —— 见 run 日志。"
            )
        elif result is not None and result != "success":
            notes.append(
                f"- **{name}**：本轮 job 结果 `{result}` —— 若为测试失败（而非覆盖率不达标），"
                "数字可能不完整。"
            )
        if patch is None:
            notes.append(
                f"- **{name}**：增量覆盖率未判定（没有 patch 产物——门禁 step 未产出，"
                "见 job 日志）。"
            )
        elif patch.get("skipped"):
            notes.append(f"- **{name}**：增量覆盖率未判定 —— `{patch['skipped']}`。")
        elif not patch.get("ok"):
            notes.append(
                f"- **{name}**：增量覆盖率 {_fmt(float(patch['percent']), 1)} "
                f"< 门禁 {_fmt(patch_min, 1)} —— 未覆盖行见上。"
            )
        if patch:
            unmeasured = patch.get("unmeasured") or []
            if unmeasured:
                shown = "、".join(
                    f"`{f['path']}`（{f['lines']} 行）" for f in unmeasured[:6]
                )
                more = f"，另 {len(unmeasured) - 6} 个" if len(unmeasured) > 6 else ""
                notes.append(
                    f"- **{name}**：{len(unmeasured)} 个改动的非测试文件不在覆盖率统计面内"
                    f"（**不参与判定**）：{shown}{more}。"
                )
            removed_tests = patch.get("removed_tests") or []
            if removed_tests:
                total = sum(int(f["lines"]) for f in removed_tests)
                shown = "、".join(
                    f"`{f['path']}`（-{f['lines']}）" for f in removed_tests[:6]
                )
                notes.append(
                    f"- **{name}**：净删除测试 {total} 行（{shown}）——删除行不进增量判定，"
                    "请人工确认。"
                )
    if notes:
        out += ["", "---", "", "### ⚠️ 注意", "", *notes]

    footer = (
        "本地复现：`make test-python-cov` / `make test-rust-cov` 后跑 "
        "`make patch-cov-python` / `make patch-cov-rust`"
        "（基线 `PATCH_BASE`、阈值 `PATCH_COV_MIN`，都在 Makefile）"
    )
    if go is not None:
        footer = (
            "本地复现门禁：检出本轮合并提交，运行 `make test-go-cov` 后，"
            "以 `PATCH_BASE=<PR base SHA>` 运行 `make patch-cov-go`。"
        )
    if run_url:
        footer = f"[run 日志]({run_url}) · {footer}"
    out += ["", f"<sub>{footer}</sub>", ""]
    return "\n".join(out)


def parse_args(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        prog="coverage_report.py",
        description="Render the sticky coverage comment from the coverage artifacts.",
        epilog=(
            "example:\n"
            "  coverage_report.py --python-json coverage-python.json \\\n"
            "      --rust-json coverage-rust.json --patch-python patch-python.json \\\n"
            "      --patch-rust patch-rust.json --out-md comment-body.md"
        ),
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("--python-json", metavar="PATH", help="coverage json artifact")
    parser.add_argument("--rust-json", metavar="PATH", help="llvm-cov export artifact")
    parser.add_argument(
        "--patch-python",
        metavar="PATH",
        help="patch verdict artifact (patch_coverage.py)",
    )
    parser.add_argument(
        "--patch-rust",
        metavar="PATH",
        help="patch verdict artifact (patch_coverage.py)",
    )
    parser.add_argument(
        "--out-md",
        required=True,
        metavar="PATH",
        help="write the comment body here",
    )
    parser.add_argument("--run-url", metavar="URL", help="link to the CI run")
    parser.add_argument(
        "--python-result",
        metavar="RESULT",
        help="python-check job result (success / failure / ...), for the notes section",
    )
    parser.add_argument(
        "--rust-result",
        metavar="RESULT",
        help="rust-check job result (success / failure / ...), for the notes section",
    )
    parser.add_argument(
        "--base-ref", choices=("develop", "develop-v2"), default="develop"
    )
    parser.add_argument("--go-json", metavar="PATH", help="Go unit totals artifact")
    parser.add_argument("--patch-go", metavar="PATH", help="Go gate verdict artifact")
    parser.add_argument("--go-result", default="")
    parser.add_argument("--go-unit-result", default="")
    parser.add_argument("--go-gate-result", default="")
    parser.add_argument("--current-sha", default="")
    parser.add_argument("--pr-head-sha", default="")
    parser.add_argument("--base-sha", default="")
    parser.add_argument("--merge-base", default="")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    python_data = patch_python = go = None
    if args.base_ref == "develop":
        python_data = _read_json(args.python_json) if args.python_json else None
        patch_python = _read_json(args.patch_python) if args.patch_python else None
    else:
        patch_go = _read_json(args.patch_go) if args.patch_go else None
        go = GoUnitReport(
            totals=_read_json(args.go_json) if args.go_json else None,
            patch=_go_patch(patch_go, args.base_sha),
            result=args.go_result,
            unit_result=args.go_unit_result,
            gate_result=args.go_gate_result,
            current_sha=args.current_sha,
            pr_head_sha=args.pr_head_sha,
            base_sha=args.base_sha,
            merge_base=args.merge_base,
        )
    rust_data = _read_json(args.rust_json) if args.rust_json else None
    patch_rust = _read_json(args.patch_rust) if args.patch_rust else None
    body = render(
        python_data,
        rust_data,
        patch_python,
        patch_rust,
        args.python_result,
        args.rust_result,
        args.run_url,
        go=go,
    )
    Path(args.out_md).write_text(body, encoding="utf-8")
    print(f"comment body written to {args.out_md} ({len(body)} chars)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
