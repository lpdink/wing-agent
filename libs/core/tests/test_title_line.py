"""``title_line``：自动标题的**唯一**实现（首条消息 → 会话名）。

规则顺序是契约：**第一条非空行 → 折叠内部空白 → 截 100 字符**（截断在折叠之后）。

两处调用方共用它——写盘时的自动标题（``Session._check_first_message_metadata``）与
列表 / 归档的回退（``store.records.first_user_title``）；它们曾经是同一规则的两份
实现（都是 ``content[:100]``，不认行、不折空白）。

``None`` 与 ``""`` 是两回事：``None`` = 这条消息没有可用于命名的文本，调用方因此
**不赋值**（``session_name`` 保持 None，后续文本消息还能拿到自动标题）。
"""

from __future__ import annotations

import pytest

from wing.store import title_line


class TestTitleLine:
    def test_first_non_blank_line_wins(self) -> None:
        assert title_line("第一行\n第二行") == "第一行"
        assert title_line("  \n  第二行  \n第三行") == "第二行"
        assert title_line("\n\n\n只有一行") == "只有一行"

    def test_inner_whitespace_is_folded(self) -> None:
        # 多行提示词模板的切片撑开 `wing info` 的键值表——折叠成一行就不撑了。
        assert title_line("【任务】\t做一个   事\n\n## 步骤") == "【任务】 做一个 事"
        assert "\n" not in (title_line("a\nb\nc") or "")

    def test_the_cut_happens_after_folding(self) -> None:
        # 前导空白不占 100 字符的预算（先折叠、后截断）。
        assert title_line("  \n  " + "x" * 200) == "x" * 100

    @pytest.mark.parametrize("content", ["", "  ", "  \n  \n\t"])
    def test_blank_content_has_no_title(self, content: str) -> None:
        """全空白 → None（不是空串）：调用方因此**不赋值**，守卫留给后续消息。"""
        assert title_line(content) is None

    def test_rest_of_a_long_first_line_is_kept_up_to_100(self) -> None:
        assert title_line("a" * 150) == "a" * 100
