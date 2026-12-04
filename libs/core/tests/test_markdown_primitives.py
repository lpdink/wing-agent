"""`_markdown` 的解析原语（文档类门禁共用的那一层）。

单独钉住是因为三个门禁都靠它：`~~` 围栏、未闭合围栏、多反引号 span 这些边界一旦错，
上层门禁的「通过」就不可信（例如把围栏内容当正文会让标题扫描提前截断，反过来把正文当
代码会让整棵结构树从检查范围里消失）。
"""

from __future__ import annotations

import pytest
from _markdown import fence_flags, heading_level, split_fences, strip_code


def test_fence_flags_marks_the_opening_marker_and_the_content() -> None:
    text = "a\n```\n# 注释\n```\nb\n"
    assert fence_flags(text) == [False, True, True, False, False]


def test_fence_flags_supports_tilde_fences_and_unclosed_blocks() -> None:
    assert fence_flags("~~~\nx\n") == [True, True]
    assert fence_flags("x\n~~~\ny\n~~~\nz\n") == [False, True, True, False, False]


def test_split_fences_counts_blocks_and_keeps_inner_text_out() -> None:
    text = "a\n```\ninner\n```\nb\n~~~\nc\n~~~\n"
    prose, blocks = split_fences(text)
    assert "inner" not in prose and "c" not in prose
    assert "a" in prose and "b" in prose
    assert blocks == 2


def test_strip_code_drops_inline_spans_and_leaves_prose() -> None:
    text = "见 [架构](docs/x.md) 与 `![alt](a.png)`\n"
    assert "a.png" not in strip_code(text)
    assert "docs/x.md" in strip_code(text)


def test_heading_level_reads_atx_headings_only() -> None:
    assert heading_level("## 标题") == 2
    assert heading_level("#### deep") == 4
    assert heading_level("  # 缩进也算") == 1
    assert heading_level("正文 # 不是标题") is None
    assert heading_level("") is None


@pytest.mark.parametrize(
    ("source", "expected"),
    [("no fences", 0), ("```\nonly one\n", 1), ("```\na\n```\n```\nb\n```\n", 2)],
)
def test_fence_block_count(source: str, expected: int) -> None:
    assert split_fences(source)[1] == expected
