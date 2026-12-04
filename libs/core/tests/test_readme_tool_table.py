"""README 的内置工具表 ↔ Rust 侧工具名常量。

README 的「Built-in Tools」表是给还没跑起来的人看的工具全集；名字的唯一事实源是
`crates/wing/src/shared/constants.rs` 的 `TOOL_*`（前端按这些常量认工具、渲染卡片）。
两处名字对不上时，读者会照着 README 写一条 `tools:` 配置然后静默不生效。

语言无关：只读文件比对名字集合（Python 侧不依赖 Rust 构建产物）。README 或 contexts 文件
缺席（消融条件的极简文本状态 / 非完整 checkout）即跳过。
"""

from __future__ import annotations

import re
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[3]
README = REPO_ROOT / "README.md"
CONSTANTS = REPO_ROOT / "crates" / "wing" / "src" / "shared" / "constants.rs"

_TOOL_CONST = re.compile(r'pub const TOOL_\w+: &str = "([^"]+)";')
_TOOL_ROW = re.compile(r"^\|\s*`([^`]+)`\s*\|")


def rust_tool_names() -> set[str]:
    return set(_TOOL_CONST.findall(CONSTANTS.read_text(encoding="utf-8")))


def readme_tool_rows() -> set[str]:
    """README「Built-in Tools」小节表格里的工具名。"""
    lines = README.read_text(encoding="utf-8").splitlines()
    start = next(
        (
            index
            for index, line in enumerate(lines)
            if line.startswith("## Built-in Tools")
        ),
        None,
    )
    if start is None:
        return set()
    names: set[str] = set()
    for line in lines[start + 1 :]:
        if line.startswith("## "):
            break
        match = _TOOL_ROW.match(line)
        if match is not None:
            names.add(match.group(1))
    return names


def test_readme_tool_table_matches_the_constants() -> None:
    if not (README.is_file() and CONSTANTS.is_file()):
        pytest.skip("README or the Rust tool constants are absent")
    documented = readme_tool_rows()
    if not documented:
        pytest.skip("README has no built-in tools table")
    declared = rust_tool_names()
    assert documented == declared, (
        "README 的内置工具表与 crates/wing/src/shared/constants.rs 不一致："
        f"\n  只在 README：{sorted(documented - declared)}"
        f"\n  只在常量：{sorted(declared - documented)}"
    )
