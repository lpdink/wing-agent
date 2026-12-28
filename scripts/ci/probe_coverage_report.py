#!/usr/bin/env python3
"""Render strict Go probe evidence as a standalone PR comment."""

from __future__ import annotations

import argparse
import html
import json
import sys
from pathlib import Path
from typing import Any

from coverage_report import go_noise_note

MARKER = "<!-- wing-probe-coverage -->"
BASELINE_GAPS = {
    "no_gateway": "merge-base 没有 Go 网关（缺少 gateway/go.mod）",
    "pre_standalone_probe": "merge-base 的 Go 网关使用旧探针环境（缺少 libs/wing-probe/uv.lock）",
}
NOISE_LINES = 15
#: 每个桶最多列出的文件数（超出只计数）与每文件最多列出的行段数。
MAX_FILES_PER_BUCKET = 15
MAX_LINE_ENTRIES = 12

BUCKETS = (
    ("new_uncovered", "新增未覆盖行"),
    ("regressed", "掉了的覆盖"),
    ("gained", "新增覆盖"),
)


def _fmt_lines(lines: list[int]) -> str:
    """[12, 13, 14, 33] → "12-14, 33"（连续段压缩；超长截断）。"""
    spans: list[str] = []
    start = prev = None
    for line in lines:
        if prev is None:
            start = prev = line
        elif line == prev + 1:
            prev = line
        else:
            spans.append(f"{start}" if start == prev else f"{start}-{prev}")
            start = prev = line
    if start is not None:
        spans.append(f"{start}" if start == prev else f"{start}-{prev}")
    if len(spans) > MAX_LINE_ENTRIES:
        return ", ".join(spans[:MAX_LINE_ENTRIES]) + ", …"
    return ", ".join(spans)


def _patch_section(patch: Any) -> list[str]:
    out = ["", "### 增量（集成 · 改动行，参考 · 不门禁）", ""]
    if not isinstance(patch, dict):
        out.append("—（本轮没有算出增量集成覆盖率）")
        return out
    if patch.get("skipped"):
        out.append(f"—（未判定：`{patch['skipped']}`）")
        return out
    percent = patch.get("percent")
    if percent is None:
        out.append("统计面内的可执行改动行 0 / 0。")
    else:
        out += [
            "| 改动行覆盖 | 覆盖 / 可执行 |",
            "| --- | --- |",
            f"| {float(percent):.1f}% | {patch.get('covered')} / {patch.get('total')} |",
        ]
        out.append("")
        out.append("口径为 merge-base 至 PR head 的新增侧行与 Go 网关可执行行的交集。")
    files = [entry for entry in patch.get("files", []) if entry.get("missing")]
    missing_total = sum(len(entry.get("missing") or []) for entry in files)
    if missing_total:
        out += [
            "",
            "<details>",
            f"<summary><b>未覆盖的改动行</b>：{missing_total} 行 / {len(files)} 个文件"
            "（补场景直接照这张表来）</summary>",
            "",
            "| 文件 | 未覆盖行 |",
            "| --- | --- |",
        ]
        for entry in files[:MAX_FILES_PER_BUCKET]:
            path = _safe(entry["path"])
            out.append(f"| `{path}` | {_fmt_lines(entry.get('missing') or [])} |")
        if len(files) > MAX_FILES_PER_BUCKET:
            out.append(f"| … | 其余 {len(files) - MAX_FILES_PER_BUCKET} 个文件省略 |")
        out += ["", "</details>"]
    unmeasured = patch.get("unmeasured") or []
    if unmeasured:
        shown = "、".join(
            f"`{_safe(f['path'])}`（{f['lines']} 行）" for f in unmeasured[:6]
        )
        more = f"，另 {len(unmeasured) - 6} 个" if len(unmeasured) > 6 else ""
        out += [
            "",
            f"改动的 {len(unmeasured)} 个文件不在覆盖率统计面内（不判定）：{shown}{more}。",
        ]
        out.append(
            "例如未链接的包、构建条件排除的文件或没有可执行行的文件。括号为新增侧行数。"
        )
    return out


def _short(sha: str | None) -> str:
    return (sha or "?")[:8]


def _safe(text: str) -> str:
    return (
        html.escape(" ".join(text.splitlines()))
        .replace("`", "&#96;")
        .replace("|", "\\|")
    )


def _go_buckets(changes: dict[str, Any]) -> list[str]:
    out = [
        "",
        "### 逐行变化",
        "",
        "行号取 PR head。Git 按原文对齐位移和重命名，删除行不计入。"
        "保留行比较两侧计数，新增行按本 PR 的命中情况归类。",
    ]
    for key, title in BUCKETS:
        entries = changes[key]
        total = sum(len(entry["lines"]) for entry in entries)
        note = (
            f"（≤ {NOISE_LINES} 行，可能含时序噪声）"
            if 0 < total <= NOISE_LINES
            else ""
        )
        out += ["", f"**{title}**（{total} 行 / {len(entries)} 个文件）{note}"]
        if entries:
            out += ["", "| 文件 | 行 |", "| --- | --- |"]
            out += [
                f"| `{_safe(entry['path'])}` | {_fmt_lines(entry['lines'])} |"
                for entry in entries[:MAX_FILES_PER_BUCKET]
            ]
            if len(entries) > MAX_FILES_PER_BUCKET:
                out.append(
                    f"| … | 其余 {len(entries) - MAX_FILES_PER_BUCKET} 个文件见归档 |"
                )
    for key, label in (
        ("base_only_measured", "仅基线有计数"),
        ("head_only_measured", "仅本 PR 有计数"),
    ):
        entries = changes[key]
        if entries:
            shown = "、".join(f"`{_safe(entry['path'])}`" for entry in entries[:6])
            more = f"，另 {len(entries) - 6} 个见归档" if len(entries) > 6 else ""
            out += ["", f"{label}（{len(entries)} 个文件） {shown}{more}。"]
    return out


def render_go(payload: dict[str, Any], issues: list[str]) -> list[str]:
    gap = payload.get("baseline_gap")
    out = [MARKER, "", "## 🧪 Go 集成覆盖率", ""]
    if all(payload.get(key) for key in ("target_sha", "merge_base", "head_sha")):
        out.append(
            f"PR 目标提交 `{_short(payload['target_sha'])}` · "
            f"merge-base `{_short(payload['merge_base'])}` · PR head `{_short(payload['head_sha'])}`。"
        )
    if gap:
        out += [
            "",
            f"**无可比基线**。{BASELINE_GAPS[gap]}。仅测 PR head，不计算 A/B 差值或增量覆盖率。",
        ]
    out += [
        "",
        "### 总量",
        "",
        "| 版本 | 已覆盖 / 可执行 | 覆盖率 | 文件 | 严格节点（场景） | 网关进程 |",
        "| --- | --- | --- | --- | --- | --- |",
    ]
    totals = {}
    for name, label in (("base", "基线"), ("head", "本 PR")):
        if gap and name == "base":
            continue
        side = payload.get(name, {})
        if (
            (data := side.get("totals"))
            and 0 < data["covered"] <= data["total"]
            and data["nodes"] >= data["scenarios"] > 0
            and data["processes"] >= data["scenarios"]
        ):
            totals[name] = data
            percent = 100 * data["covered"] / data["total"]
            out.append(
                f"| {label} | {data['covered']} / {data['total']} | {percent:.2f}% | "
                f"{data['files']} | {data['nodes']}（{data['scenarios']}） | {data['processes']} |"
            )
        else:
            if not issues:
                issues.append(f"{label}没有有效的严格 Go 测量。")
            out.append(f"| {label} | 缺失 | — | — | — | — |")
    if len(totals) == 2:
        base, head = totals["base"], totals["head"]
        covered = head["covered"] - base["covered"]
        total = head["total"] - base["total"]
        delta = 100 * (
            head["covered"] / head["total"] - base["covered"] / base["total"]
        )
        out += [
            "",
            f"变化 **{delta:+.2f} 个百分点**{go_noise_note(delta)}，覆盖行 {covered:+d}，可执行行 {total:+d}。",
        ]
        if payload["merge_base"] == payload["head_sha"]:
            out += ["", "merge-base 与 PR head 相同，两侧独立运行，用于观察测量噪声。"]
    out += [
        "",
        "统计面为各侧严格 Go probe 启动的网关二进制。"
        "只统计 profile 中正语句数区块触及的代码行，同一行涉及的区块全部命中才算覆盖。",
    ]
    if issues:
        out += ["", "### ❌ Go A/B 数据不完整", ""]
        out += [f"- {_safe(issue[:500])}" for issue in issues]
    if not gap:
        out += _patch_section(payload.get("patch"))
    if not gap and (changes := payload.get("changes")):
        out += _go_buckets(changes)
    out += [
        "",
        "完整 SHA、覆盖率 profile、严格执行报告（含进程与场景映射）和采集日志见 `probe-coverage-ab` 归档。",
    ]
    return out


def compose(args: argparse.Namespace) -> tuple[str, bool]:
    issues = []
    if args.measure_result != "success":
        issues.append(f"测量 job 结果为 {args.measure_result}。")
    if args.download_result == "skipped":
        issues.append("测量 job 没有上传对比归档。")
    elif args.download_result != "success":
        issues.append(f"对比归档下载结果为 {args.download_result}。")
    else:
        try:
            payload = json.loads(Path(args.json).read_text(encoding="utf-8"))
            if not isinstance(payload, dict) or not payload:
                raise ValueError("对比数据为空或格式无效")
            errors = payload["errors"]
            if not isinstance(errors, list) or any(
                not isinstance(error, str) for error in errors
            ):
                raise ValueError("Go 对比错误字段格式无效")
            issues.extend(errors)
            for key, pinned in (
                ("head_sha", args.head_sha),
                ("target_sha", args.base_sha),
            ):
                if pinned and pinned != payload.get(key):
                    raise ValueError(f"{key} 与事件提交不一致")
            for name, key in (("head", "head_sha"), ("base", "merge_base")):
                if name in payload and (
                    not payload.get(key) or payload[name]["sha"] != payload[key]
                ):
                    raise ValueError(f"{name} 的 SHA 与测量目标不一致")
            if gap := payload.get("baseline_gap"):
                if (
                    gap not in BASELINE_GAPS
                    or not payload.get("merge_base")
                    or any(key in payload for key in ("base", "patch", "changes"))
                ):
                    raise ValueError("基线不可比的说明与归档不一致")
            elif not issues and not (payload.get("patch") and payload.get("changes")):
                issues.append("缺少 Go 增量或逐行对比数据。")
            out = render_go(payload, issues)
            if args.run_url:
                out += ["", f"[run 日志]({args.run_url})"]
            return "\n".join([*out, ""]), bool(issues)
        except (OSError, ValueError, TypeError, AttributeError, KeyError) as error:
            issues.append(f"对比数据读取失败：{error}")
    out = [MARKER, "", "### ❌ Go 集成覆盖率没有产出对比数据", ""]
    out += [f"- {_safe(issue[:500])}" for issue in issues]
    if args.run_url:
        out += ["", f"[run 日志]({args.run_url})"]
    return "\n".join([*out, ""]), True


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        prog="probe_coverage_report.py",
        description="Render the integration (probe) coverage comment from the A/B payload.",
    )
    parser.add_argument("--json", required=True, metavar="PATH", help="A/B payload")
    parser.add_argument("--out-md", required=True, metavar="PATH", help="comment body")
    parser.add_argument("--run-url", metavar="URL", help="link to the CI run")
    parser.add_argument("--head-sha")
    parser.add_argument("--base-sha")
    parser.add_argument("--measure-result", default="success")
    parser.add_argument("--download-result", default="success")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    body, failed = compose(args)
    Path(args.out_md).write_text(body, encoding="utf-8")
    print(f"comment body written to {args.out_md} ({len(body)} chars)")
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
