#!/usr/bin/env python3
"""把 ``probe_coverage_ab.py`` 的对比载荷渲染成 PR 评论（集成覆盖率，独立一条）。

**独立评论**：marker 是 ``<!-- wing-probe-coverage -->``，与主覆盖率评论
（``<!-- wing-coverage -->``）互不影响——两者的口径、更新节奏与将来的门禁语义都不同，
挤在一条评论里会让「集成面」淹没在增量门禁的数字中间。

报告的骨架是**三个桶**而不是一个百分比：总量只说明"整体没塌"，真正的信号在
「哪些行是 head 才有且没被跑到的」「哪些行以前跑到、现在不跑了」。抖动阈值
``FLAT_PT`` 之内的总量变化在 Python 报告中标 `持平`，Go 保留差值并提示可能的噪声。

    python3 scripts/ci/probe_coverage_report.py --json probe-coverage-ab.json \\
        --out-md comment.md --run-url https://github.com/.../actions/runs/123
"""

from __future__ import annotations

import argparse
import html
import json
import sys
from pathlib import Path
from typing import Any

from coverage_report import FLAT_PT, go_noise_note

#: 评论唯一标识（与主覆盖率评论分开，见模块 docstring）。
MARKER = "<!-- wing-probe-coverage -->"

#: 同 rev 校准下来的**行级抖动**（两侧跑同一份代码时三个桶的大小）：时序相关场景（唤醒 / 逐出 / 中断 / 帧扇出）会让
#: 一两次运行覆盖到不同的分支。两次校准实测 0~15 行，取上界。阈值内的行差异不作结论——这也是它还不能当门禁的原因。
NOISE_LINES = 15
#: 每个桶最多列出的文件数（超出只计数）与每文件最多列出的行段数。
MAX_FILES_PER_BUCKET = 15
MAX_LINE_ENTRIES = 12

BUCKETS = (
    ("new_uncovered", "新增未覆盖行", "head 才有、且没有场景跑到——该补场景的地方"),
    ("regressed", "掉了的覆盖", "两侧都有、以前跑到、现在不跑——回归信号"),
    ("gained", "新增覆盖", "以前没跑到、现在跑到了——PR 打通的路径"),
)


def _fmt(percent: Any) -> str:
    return f"{float(percent):.1f}%" if isinstance(percent, int | float) else "—"


def _delta(current: Any, base: Any) -> str:
    if not isinstance(current, int | float) or not isinstance(base, int | float):
        return "—"
    diff = float(current) - float(base)
    return "持平" if abs(diff) < FLAT_PT else f"{diff:+.1f}pt"


def _fmt_lines(lines: list[int]) -> str:
    """[12, 13, 14, 33] → "12-14, 33"（连续段压缩；超长截断）。"""
    spans: list[str] = []
    start = prev = None
    for line in lines:
        if start is None:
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


def _patch_section(patch: Any, *, go: bool = False) -> list[str]:
    """增量（改动行）**集成**口径 —— 与单测增量门禁同一份实现，只换成集成产物。

    这里**不判定**（`--min 0`）：集成面的总量只有 ~78%，同一把 90% 的尺子会整片假红。
    先把「本 PR 的改动行在集成面跑到多少」与**未覆盖的改动行清单**贴出来，攒分布。
    """
    out = ["", "### 增量（集成 · 改动行，参考 · 不门禁）", ""]
    if not isinstance(patch, dict):
        out.append("—（本轮没有算出增量集成覆盖率）")
        return out
    if patch.get("skipped"):
        out.append(f"—（未判定：`{patch['skipped']}`）")
        return out
    percent = patch.get("percent")
    if percent is None:
        out.append(
            "统计面内的可执行改动行：0 / 0。"
            if go
            else "改动里没有可执行行（纯文档 / 配置 / 测试改动），无需判定。"
        )
    else:
        out += [
            "| 改动行覆盖 | 覆盖 / 可执行 |",
            "| --- | --- |",
            f"| {float(percent):.1f}% | {patch.get('covered')} / {patch.get('total')} |",
        ]
        out.append("")
        out.append(
            "口径为 merge-base 至 PR head 的新增侧行，与对应网关的可执行行取交集。"
            if go
            else "口径：`git diff --unified=0 -M <merge-base> HEAD` 的新增行 ∩ 集成覆盖率"
            "（只算网关子进程跑到的行，不与单测并集）。"
        )
    files = patch.get("files") or []
    if go:
        files = [entry for entry in files if entry.get("missing")]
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
            path = _safe(entry["path"]) if go else entry.get("path")
            out.append(f"| `{path}` | {_fmt_lines(entry.get('missing') or [])} |")
        if len(files) > MAX_FILES_PER_BUCKET:
            out.append(f"| … | 其余 {len(files) - MAX_FILES_PER_BUCKET} 个文件省略 |")
        out += ["", "</details>"]
    unmeasured = patch.get("unmeasured") or []
    if unmeasured:
        shown = "、".join(
            f"`{_safe(f['path']) if go else f['path']}`（{f['lines']} 行）"
            for f in unmeasured[:6]
        )
        more = f"，另 {len(unmeasured) - 6} 个" if len(unmeasured) > 6 else ""
        out += [
            "",
            f"改动的 {len(unmeasured)} 个文件不在覆盖率统计面内（不判定）：{shown}{more}。",
        ]
        if go:
            out.append(
                "例如未链接的包、构建条件排除的文件或没有可执行行的文件。括号为新增侧行数。"
            )
    return out


def _short(sha: str | None) -> str:
    return (sha or "?")[:8]


def render(payload: dict[str, Any], run_url: str | None) -> str:
    base = payload.get("base")
    head = payload.get("head") or {}
    changes = payload.get("changes") or {}
    base_totals = (base or {}).get("totals") or {}
    head_totals = head.get("totals") or {}

    out = [MARKER, "", "## 🧪 集成覆盖率（probe A/B）", ""]
    if base is None:
        out.append(
            f"本 PR `{_short(head.get('sha'))}` —— probe 场景集跑了一遍，"
            "统计网关 `wing` 和参与场景的 `wing_sdk`。"
            "本轮没有对比：基线侧还没有采集链路（见「注意」）。"
        )
    else:
        out.append(
            f"基线 `{_short(base.get('sha'))}`（{base.get('ref', 'merge-base')}） "
            f"vs 本 PR `{_short(head.get('sha'))}` —— 两侧各跑一遍 probe 场景集，"
            "统计网关 `wing` 和参与场景的 `wing_sdk`。"
        )
    base_packages = (base or {}).get("packages") or {}
    head_packages = head.get("packages") or {}
    metrics = [
        (
            "语句 + 分支",
            base_totals.get("percent_covered"),
            head_totals.get("percent_covered"),
        ),
        (
            "语句",
            base_totals.get("percent_statements_covered"),
            head_totals.get("percent_statements_covered"),
        ),
        (
            "分支",
            base_totals.get("percent_branches_covered"),
            head_totals.get("percent_branches_covered"),
        ),
    ]
    metrics.extend(
        (
            f"`{package}`（语句 + 分支）",
            base_packages.get(package),
            head_packages.get(package),
        )
        for package in ("wing", "wing_sdk")
        if package in head_packages or package in base_packages
    )
    out += ["", "### 总量", ""]
    if base is None:
        out += ["| 指标 | 本 PR |", "| --- | --- |"]
        for label, _, after in metrics:
            out.append(f"| {label} | {_fmt(after)} |")
    else:
        out += ["| 指标 | 基线 | 本 PR | 变化 |", "| --- | --- | --- | --- |"]
        for label, before, after in metrics:
            out.append(
                f"| {label} | {_fmt(before)} | {_fmt(after)} | {_delta(after, before)} |"
            )
    statements = head_totals.get("num_statements")
    if isinstance(statements, int):
        out += [
            "",
            f"统计面：{len(head.get('files') or {})} 个文件 / {statements} 条语句 / "
            f"{head_totals.get('num_branches') or 0} 个分支。"
            f"`持平` = 变化在 ±{FLAT_PT:.1f}pt 以内；行级同理——同 rev 校准的抖动是 "
            f"{NOISE_LINES} 行以内（时序相关场景），量级之下的差异不作结论。",
        ]

    added = changes.get("added_files") or []
    removed = changes.get("removed_files") or []
    if added or removed:
        parts = []
        if added:
            parts.append(
                f"新增 {len(added)} 个文件（`{'`、`'.join(f['path'] for f in added[:6])}`"
                + ("…）" if len(added) > 6 else "）")
            )
        if removed:
            parts.append(
                f"删除 {len(removed)} 个文件（`{'`、`'.join(f['path'] for f in removed[:6])}`"
                + ("…）" if len(removed) > 6 else "）")
            )
        out += ["", "文件面变化：" + "；".join(parts) + "。"]

    if base is None:
        # 增量（改动行）只需要 merge-base 与 head 侧产物，与「基线侧能不能测」无关。
        out += _patch_section(payload.get("patch"))
        notes = list(payload.get("notes") or [])
        if notes:
            out += ["", "---", "", "### ⚠️ 注意", ""]
            out += [f"- {note}" for note in notes]
        footer = "口径见采集链路 scripts/ci/probe_coverage.py"
        if run_url:
            footer = f"[run 日志]({run_url}) · {footer}"
        out += ["", f"<sub>{footer}</sub>", ""]
        return "\n".join(out)

    out += _patch_section(payload.get("patch"))

    changed = changes.get("changed") or []
    if changed:
        out += [
            "",
            "<details>",
            f"<summary><b>改动过的文件</b>：{len(changed)} 个"
            "（源码两侧不同，行号不可跨版本对齐——只给计数口径）</summary>",
            "",
            "| 文件 | 语句 | 覆盖行 | 未覆盖行 |",
            "| --- | --- | --- | --- |",
        ]
        for entry in changed[:MAX_FILES_PER_BUCKET]:
            before, after = entry.get("base") or {}, entry.get("head") or {}
            out.append(
                f"| `{entry.get('path')}` "
                f"| {before.get('statements')} → {after.get('statements')} "
                f"| {before.get('covered')} → {after.get('covered')} "
                f"| {before.get('missing')} → {after.get('missing')} |"
            )
        if len(changed) > MAX_FILES_PER_BUCKET:
            out.append(
                f"| … | 其余 {len(changed) - MAX_FILES_PER_BUCKET} 个文件省略 | — | — |"
            )
        out += ["", "</details>"]

    for key, title, hint in BUCKETS:
        entries = changes.get(key) or []
        total_lines = sum(len(entry.get("lines") or []) for entry in entries)
        if not entries:
            out += ["", f"**{title}**：无（{hint}）"]
            continue
        if total_lines <= NOISE_LINES:
            out += [
                "",
                f"**{title}**：{total_lines} 行 / {len(entries)} 个文件"
                f"（在抖动内，不作结论；{hint}）",
            ]
            continue
        out += [
            "",
            "<details>",
            f"<summary><b>{title}</b>：{total_lines} 行 / {len(entries)} 个文件"
            f"（{hint}）</summary>",
            "",
            "| 文件 | 行数 | 行 |",
            "| --- | --- | --- |",
        ]
        for entry in entries[:MAX_FILES_PER_BUCKET]:
            lines = entry.get("lines") or []
            out.append(
                f"| `{entry.get('path')}` | {len(lines)} | {_fmt_lines(lines)} |"
            )
        if len(entries) > MAX_FILES_PER_BUCKET:
            out.append(
                f"| … | 其余 {len(entries) - MAX_FILES_PER_BUCKET} 个文件省略 | — |"
            )
        out += ["", "</details>"]

    notes = list(payload.get("notes") or [])
    if notes:
        out += ["", "---", "", "### ⚠️ 注意", ""]
        out += [f"- {note}" for note in notes]

    footer = (
        "本地复现：`uv run python scripts/ci/probe_coverage_ab.py "
        "--out-json probe-coverage-ab.json` 后跑本脚本"
        "（口径见采集链路 scripts/ci/probe_coverage.py）"
    )
    if run_url:
        footer = f"[run 日志]({run_url}) · {footer}"
    out += ["", f"<sub>{footer}</sub>", ""]
    return "\n".join(out)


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
    for key, title, _ in BUCKETS:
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
    out = [MARKER, "", "## 🧪 Go 集成覆盖率（probe A/B）", ""]
    if all(payload.get(key) for key in ("target_sha", "merge_base", "head_sha")):
        out.append(
            f"PR 目标提交 `{_short(payload['target_sha'])}` · "
            f"merge-base `{_short(payload['merge_base'])}` · PR head `{_short(payload['head_sha'])}`。"
        )
    out += [
        "",
        "### 总量",
        "",
        "| 版本 | 已覆盖 / 可执行 | 覆盖率 | 文件 | 严格节点（场景） |",
        "| --- | --- | --- | --- | --- |",
    ]
    totals = {}
    for name, label in (("base", "基线"), ("head", "本 PR")):
        side = payload.get(name, {})
        if (data := side.get("totals")) and data["total"] > 0:
            totals[name] = data
            percent = 100 * data["covered"] / data["total"]
            out.append(
                f"| {label} | {data['covered']} / {data['total']} | {percent:.2f}% | "
                f"{data['files']} | {data['nodes']}（{data['scenarios']}） |"
            )
        else:
            if not issues:
                issues.append(f"{label}没有有效的严格 Go 测量。")
            out.append(f"| {label} | 缺失 | — | — | — |")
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
            out += ["", "merge-base 与 PR head 相同，两侧复用同一次严格测量。"]
    out += [
        "",
        "统计面为各侧严格 Go probe 启动的网关二进制。"
        "只统计 profile 中正语句数区块触及的代码行，同一行涉及的区块全部命中才算覆盖。",
    ]
    if issues:
        out += ["", "### ❌ Go A/B 数据不完整", ""]
        out += [f"- {_safe(issue[:500])}" for issue in issues]
    out += _patch_section(payload.get("patch"), go=True)
    if changes := payload.get("changes"):
        out += _go_buckets(changes)
    out += [
        "",
        "完整 SHA、覆盖率 profile、严格执行报告和采集日志见 `probe-coverage-ab` 归档。",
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
            if payload.get("backend", "python") != args.backend:
                raise ValueError("对比数据的网关类型与本轮不符")
            if args.backend == "go":
                errors = payload.get("errors", [])
                if not isinstance(errors, list) or any(
                    not isinstance(error, str) for error in errors
                ):
                    raise ValueError("Go 对比错误字段格式无效")
                issues.extend(errors)
                if not issues and not (payload.get("patch") and payload.get("changes")):
                    issues.append("缺少 Go 增量或逐行对比数据。")
                out = render_go(payload, issues)
            else:
                if not (payload.get("head") or {}).get("files"):
                    raise ValueError("本 PR 的 Python 覆盖率数据缺失或为空")
                if issues:
                    payload.setdefault("notes", []).extend(issues)
                return render(payload, args.run_url), bool(issues)
            if args.run_url:
                out += ["", f"[run 日志]({args.run_url})"]
            return "\n".join([*out, ""]), bool(issues)
        except (OSError, ValueError, TypeError, AttributeError, KeyError) as error:
            issues.append(f"对比数据读取失败：{error}")
    label = "Go " if args.backend == "go" else ""
    out = [MARKER, "", f"### ❌ {label}集成覆盖率没有产出对比数据", ""]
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
    parser.add_argument("--backend", choices=("python", "go"), default="python")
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
