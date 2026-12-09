"""压缩节点模板：槽位渲染 / 解析 / 文件清单 / 标签剥离。

契约：节点正文是一条 user 消息，正文按模板承载四个
槽位——``[Compact]`` 摘要 + ``last-user-message`` / ``read-files`` / ``modified-files``。
槽位**有则替换、无则继承（仅 last-user）、空则整块省略**，因此节点不随压缩次数增长。

分两组：纯函数（渲染 / 解析 / 判据 / 文件清单 / 标签剥离）与 ``do_compact`` 的
端到端形状（槽位来源、继承链、连续压缩、请求前缀）。
"""

from __future__ import annotations

from pathlib import Path
from typing import Any, AsyncIterator

import pytest

from _support import default_compactor, make_cm
from wing.context import (
    Compactor,
    ContextManager,
    PendingCompact,
    pick_cut,
    resolve_context_tokens,
)
from wing.context.compaction import (
    COMPACT_IMAGE_MARKER,
    build_compact_node,
    FileOps,
    collect_file_ops,
    is_compact_node,
    parse_last_user_slot,
    render_compact_node,
    strip_compact_tags,
)
from wing.schema import (
    LLMResponse,
    LLMUsage,
    MediaRef,
    Message,
    MessageSender,
    TextBlock,
    ToolUseBlock,
)

SESSION_ID = "test-compact-node-template"


# ── 夹具：provider 替身 / 消息构造 ────────────────────────────


def _provider(summary: str = "Task: done. Next: nothing."):
    """压缩调用的 provider 替身：捕获请求消息，返回带 ``<summary>`` 的响应。"""
    captured: list[list[Message]] = []

    async def _gen(
        self,
        messages: list[Message],
        model: str,
        tools: list | None = None,
        stream: bool = False,
        options: object = None,
    ) -> AsyncIterator[LLMResponse]:
        captured.append(list(messages))
        yield LLMResponse(
            content=f"<summary>{summary}</summary>",
            usage=LLMUsage(prompt_tokens=900, completion_tokens=60),
        )

    return type("MockProvider", (), {"generate": _gen})(), captured


def _node(summary: str, last_user: str | None = None) -> Message:
    """造一条上一轮压缩节点（链根 + 模板正文）。"""
    node = Message(
        role="user",
        parent_uuid=None,
        content=render_compact_node(summary, last_user, FileOps()),
        sender="compaction",
    )
    node.uuid = "compact-node"
    return node


def _user(text: str, sender: MessageSender | None = "user") -> Message:
    return Message(role="user", content=text, sender=sender)


def _reply(text: str) -> Message:
    return Message(role="assistant", content_blocks=[TextBlock(text=text)])


def _call(call_id: str, name: str, **arguments: Any) -> Message:
    return Message(
        role="assistant",
        content_blocks=[ToolUseBlock(id=call_id, name=name, input=arguments)],
    )


def _result(call_id: str, success: bool | None = True) -> Message:
    return Message(
        role="tool", content="ok", tool_call_id=call_id, tool_success=success
    )


def _last_user_block(content: str) -> str:
    """节点正文里 last-user 块的**原字节**（独立提取：取最后一处闭合标签）。"""
    start = content.index("<last-user-message>\n") + len("<last-user-message>\n")
    return content[start : content.rindex("\n</last-user-message>")]


def _make_cm(tmp_dir: Path) -> ContextManager:
    return make_cm(tmp_dir, session_id=SESSION_ID, compactor=default_compactor())


async def _run_compact(cm: ContextManager, provider: Any) -> LLMResponse:
    """对整个窗口跑一次 ``Compactor.do_compact``（两条压缩路径共用的实现）。"""
    compactor: Compactor = cm.compactor
    return await compactor.do_compact(
        [cm.system_prompt, *cm.get_context_window()], "m", provider
    )


async def _compact(cm: ContextManager, summary: str = "Task: done.") -> str:
    """跑一次手动压缩，返回落链的节点正文。"""
    provider, _ = _provider(summary)
    await cm.do_manual_compact(
        model="m", model_provider=provider, current_tools=lambda: []
    )
    return cm.get_context_window()[0].content or ""


# ══════════════════════════════════════════════════════════════
# 1. 模板渲染：空槽整块省略 + 字节形状
# ══════════════════════════════════════════════════════════════


class TestRender:
    def test_empty_slots_render_no_tags(self):
        """无 user、无文件 → 只有 ``[Compact]`` 一行，一个标签都不出现。"""
        assert render_compact_node("only summary", None, FileOps()) == (
            "[Compact] only summary"
        )

    def test_full_template_bytes(self):
        """四个槽位齐全时的正文（块顺序与块间空行是契约）。"""
        rendered = render_compact_node(
            "summary body",
            "do the thing",
            FileOps(read=("a.py", "b.py"), modified=("c.py",)),
        )
        assert rendered == (
            "[Compact] summary body\n"
            "\n"
            "<last-user-message>\n"
            "do the thing\n"
            "</last-user-message>\n"
            "\n"
            "<read-files>\n"
            "a.py\n"
            "b.py\n"
            "</read-files>\n"
            "\n"
            "<modified-files>\n"
            "c.py\n"
            "</modified-files>"
        )

    def test_prefix_is_kept(self):
        assert render_compact_node("s", None, FileOps()).startswith("[Compact] ")

    def test_file_slots_are_independent(self):
        """只会读 → 只有 read-files；只会改 → 只有 modified-files。"""
        only_read = render_compact_node("s", None, FileOps(read=("a.py",)))
        assert "<read-files>\na.py\n</read-files>" in only_read
        assert "<modified-files>" not in only_read

        only_modified = render_compact_node("s", None, FileOps(modified=("a.py",)))
        assert "<modified-files>\na.py\n</modified-files>" in only_modified
        assert "<read-files>" not in only_modified


class TestStripTags:
    def test_strips_every_tag(self):
        dirty = "<summary>a <last-user-message>b</last-user-message></summary>"
        assert strip_compact_tags(dirty) == "a b"

    def test_strips_file_block_tags(self):
        dirty = "<read-files>\na.py\n</read-files><modified-files>b.py</modified-files>"
        assert strip_compact_tags(dirty) == "\na.py\nb.py"

    def test_leaves_plain_text_alone(self):
        text = "Task: keep <3 the [Compact] prefix"
        assert strip_compact_tags(text) == text


# ══════════════════════════════════════════════════════════════
# 2. 压缩节点判据（全仓单点定义）
# ══════════════════════════════════════════════════════════════


class TestIsCompactNode:
    @pytest.mark.parametrize("parent_uuid", [None, "parent"])
    def test_compaction_sender_identifies_the_node(self, parent_uuid):
        node = Message(
            role="user", content="summary", parent_uuid=parent_uuid, sender="compaction"
        )
        assert is_compact_node(node)

    def test_legacy_assistant_node_is_not(self):
        """旧记录（assistant + 块数组）不是压缩节点：自然退化，不特判。"""
        node = Message(
            role="assistant",
            content_blocks=[TextBlock(text="[Compact] x")],
            parent_uuid=None,
        )
        assert not is_compact_node(node)

    @pytest.mark.parametrize(
        "sender", ["user", "agent", "wake", "system", "mixed", None]
    )
    def test_prefix_does_not_identify_the_node(self, sender):
        assert not is_compact_node(_user("[Compact] x", sender))

    def test_user_without_prefix_is_not(self):
        assert not is_compact_node(
            Message(role="user", content="hello", parent_uuid=None)
        )

    def test_empty_content_is_not(self):
        assert not is_compact_node(Message(role="user", content="", parent_uuid=None))


# ══════════════════════════════════════════════════════════════
# 3. 解析（继承的唯一来源）
# ══════════════════════════════════════════════════════════════


class TestParseLastUserSlot:
    def test_round_trip(self):
        rendered = render_compact_node(
            "s", "multi\nline\nquestion", FileOps(read=("a.py",))
        )
        assert parse_last_user_slot(rendered) == "multi\nline\nquestion"

    def test_missing_block(self):
        assert parse_last_user_slot("[Compact] no blocks here") is None

    def test_empty_block(self):
        assert (
            parse_last_user_slot(
                "[Compact] x\n\n<last-user-message>\n\n</last-user-message>"
            )
            is None
        )

    def test_legacy_content(self):
        """老节点正文（单段摘要）解析不出槽位。"""
        assert parse_last_user_slot("[Compact] old summary text") is None

    def test_leading_and_trailing_whitespace_is_kept(self):
        """剥掉的只能是模板补的那对换行：原话的首尾空白逐字节保留。"""
        text = "\n\n   indented block\n  trailing  \n\n"
        rendered = render_compact_node("s", text, FileOps())
        assert parse_last_user_slot(rendered) == text

    def test_a_line_leading_closing_tag_inside_the_text_is_kept(self):
        """原话里行首出现闭合标签：块止于模板自己的闭合标签，不截断、不扩散。

        非贪婪首次匹配会在原话那行截断，而截断值会被后续每一轮继续继承。
        """
        text = "before\n</last-user-message>\nafter"
        rendered = render_compact_node("s", text, FileOps(read=("a.py",)))
        assert parse_last_user_slot(rendered) == text
        second = render_compact_node("s2", parse_last_user_slot(rendered), FileOps())
        assert _last_user_block(second) == _last_user_block(rendered) == text

    def test_round_trip_is_stable_across_renders(self):
        """渲染 → 解析 → 再渲染：块内字节一轮之后仍然完全相同（不再丢空白）。"""
        text = "\n\n   indented block\n  trailing  \n\n"
        first = render_compact_node("s", text, FileOps())
        second = render_compact_node("s2", parse_last_user_slot(first), FileOps())
        assert _last_user_block(second) == _last_user_block(first) == text


# ══════════════════════════════════════════════════════════════
# 4. 文件清单
# ══════════════════════════════════════════════════════════════


class TestCollectFileOps:
    def test_only_successful_calls(self):
        ops = collect_file_ops(
            [
                _call("c1", "Read", path="ok.py"),
                _result("c1", True),
                _call("c2", "Read", path="boom.py"),
                _result("c2", False),
                _call("c3", "Read", path="unknown.py"),
                _result("c3", None),
            ]
        )
        assert ops == FileOps(read=("ok.py",))

    def test_read_then_write_is_modified_only(self):
        """读改互斥：改过的文件不再出现在 read-files。"""
        ops = collect_file_ops(
            [
                _call("c1", "Read", path="a.py"),
                _result("c1"),
                _call("c2", "Edit", path="a.py"),
                _result("c2"),
                _call("c3", "Read", path="a.py"),
                _result("c3"),
            ]
        )
        assert ops == FileOps(modified=("a.py",))

    def test_deduplicates(self):
        ops = collect_file_ops(
            [
                _call("c1", "Read", path="a.py"),
                _result("c1"),
                _call("c2", "Read", path="a.py"),
                _result("c2"),
                _call("c3", "Write", path="b.py"),
                _result("c3"),
                _call("c4", "Write", path="b.py"),
                _result("c4"),
            ]
        )
        assert ops == FileOps(read=("a.py",), modified=("b.py",))

    def test_path_kept_verbatim(self):
        """相对路径不被展开（不绝对化、不归一）。"""
        ops = collect_file_ops(
            [_call("c1", "Write", path="./sub/../a.py"), _result("c1")]
        )
        assert ops.modified == ("./sub/../a.py",)

    def test_recent_first(self):
        ops = collect_file_ops(
            [
                _call("c1", "Read", path="old.py"),
                _result("c1"),
                _call("c2", "Read", path="new.py"),
                _result("c2"),
                _call("c3", "Read", path="old.py"),
                _result("c3"),
            ]
        )
        # old.py 最后一次触碰在最后 → 排最前，且不重复。
        assert ops.read == ("old.py", "new.py")

    def test_only_file_tools(self):
        ops = collect_file_ops(
            [
                _call("c1", "ReadImage", path="pic.png"),
                _result("c1"),
                _call("c2", "Bash", command="sed -i s/a/b/ c.py"),
                _result("c2"),
                _call("c3", "Glob", pattern="*.py"),
                _result("c3"),
            ]
        )
        assert ops == FileOps()

    def test_missing_tool_call_or_path(self):
        ops = collect_file_ops(
            [
                _result("ghost"),  # 区间里没有对应的 assistant tool_call
                _call("c1", "Read"),  # 没有 path 参数
                _result("c1"),
                _call("c2", "Read", path=42),  # path 不是字符串
                _result("c2"),
                _call("c3", "Read", path="   "),  # 纯空白 path
                _result("c3"),
            ]
        )
        assert ops == FileOps()

    def test_orphan_tool_result_ignored(self):
        """工具结果在区间外（区间从 assistant 开始）→ 不当成文件事实。"""
        ops = collect_file_ops([_result("c1")])
        assert ops == FileOps()


# ══════════════════════════════════════════════════════════════
# 5. build_compact_node：纯函数层的组装（继承 / 跳过机器文本）
# ══════════════════════════════════════════════════════════════


class TestBuildCompactNode:
    def test_inherits_from_the_interval_head(self):
        interval = [_node("old summary", "original ask"), _reply("still working")]
        assert build_compact_node(interval, "new summary") == (
            "[Compact] new summary\n"
            "\n"
            "<last-user-message>\n"
            "original ask\n"
            "</last-user-message>"
        )

    def test_a_real_user_message_wins_over_inheritance(self):
        interval = [_node("old summary", "original ask"), _user("later ask")]
        assert parse_last_user_slot(build_compact_node(interval, "s")) == "later ask"

    @pytest.mark.parametrize("sender", ["wake", "system", "compaction"])
    def test_machine_text_does_not_fill_the_slot(self, sender):
        machine = _user("machine text", sender)
        interval = [_user("please fix the parser"), _reply("ok"), machine]
        assert parse_last_user_slot(build_compact_node(interval, "s")) == (
            "please fix the parser"
        )
        assert build_compact_node([machine], "s") == "[Compact] s"

    def test_textless_user_messages_are_skipped(self):
        """纯图（content 空）与纯空白的 user 消息没有原话可留，继续往前找。"""
        interval = [
            _user("the real ask"),
            _reply("ok"),
            Message(role="user", content=""),
            Message(role="user", content="   \n"),
        ]
        assert parse_last_user_slot(build_compact_node(interval, "s")) == "the real ask"

    def test_textless_only_leaves_no_slot(self):
        interval = [Message(role="user", content="")]
        assert build_compact_node(interval, "s") == "[Compact] s"

    @pytest.mark.parametrize("sender", ["user", "agent", "mixed", None])
    @pytest.mark.parametrize("prefix", ["[Compact]", "[System Reminder]", "[wing]"])
    def test_sender_allows_quoting_original_text_with_any_prefix(self, sender, prefix):
        text = f"{prefix} original text"
        assert (
            parse_last_user_slot(build_compact_node([_user(text, sender)], "s")) == text
        )

    def test_untagged_summary_like_record_is_quoted_in_full(self):
        text = render_compact_node("old summary", "original ask", FileOps())
        assert (
            parse_last_user_slot(build_compact_node([_user(text, None)], "s")) == text
        )


# ══════════════════════════════════════════════════════════════
# 6. do_compact：槽位来源 / 继承 / 不增长 / 请求前缀
# ══════════════════════════════════════════════════════════════


class TestDoCompactSlots:
    @pytest.mark.asyncio
    async def test_last_user_replaced_by_this_round(self, tmp_dir):
        """本轮有 user 消息 → last-user 就是它（替换，不累积）。"""
        cm = _make_cm(tmp_dir)
        cm.add_message(_user("first question"))
        cm.add_message(_reply("first reply"))
        cm.add_message(_user("second question"))
        cm.add_message(_reply("second reply"))

        content = await _compact(cm)

        assert content == (
            "[Compact] Task: done.\n"
            "\n"
            "<last-user-message>\n"
            "second question\n"
            "</last-user-message>"
        )

    @pytest.mark.asyncio
    async def test_last_user_inherited_when_round_has_none(self, tmp_dir):
        """本轮区间只有上一轮节点 → 沿用它的 last-user。"""
        cm = _make_cm(tmp_dir)
        cm.add_message(_node("old summary", "original ask"))
        cm.add_message(_reply("work in progress"))

        content = await _compact(cm, "second summary")

        assert parse_last_user_slot(content) == "original ask"
        assert content.startswith("[Compact] second summary")

    @pytest.mark.asyncio
    async def test_last_user_disappears_without_any(self, tmp_dir):
        """上一轮没有继承值、本轮也没有 → 整块消失。"""
        cm = _make_cm(tmp_dir)
        cm.add_message(_node("old summary"))
        cm.add_message(_reply("work in progress"))

        content = await _compact(cm, "second summary")

        assert content == "[Compact] second summary"
        assert "<" not in content

    @pytest.mark.asyncio
    async def test_single_turn_long_task_never_quotes_the_summary(self, tmp_dir):
        """单轮长任务再压一次：区间首条是压缩节点，不得把整份摘要当 last-user。"""
        long_summary = "Task: refactor. State: " + "x" * 400
        cm = _make_cm(tmp_dir)
        cm.add_message(_node(long_summary, "the original ask"))
        for index in range(3):
            cm.add_message(_reply(f"step {index}"))

        content = await _compact(cm, "updated summary")

        block = content.split("<last-user-message>\n")[1].split(
            "\n</last-user-message>"
        )[0]
        assert block == "the original ask"
        assert long_summary not in content
        assert content.count("<last-user-message>") == 1

    @pytest.mark.asyncio
    async def test_three_compactions_do_not_grow(self, tmp_dir):
        """连续压缩 N 次：正文长度不随次数增长（槽位替换保证）。"""
        cm = _make_cm(tmp_dir)
        cm.add_message(_user("the original ask"))
        cm.add_message(_reply("first reply"))

        first = await _compact(cm, "summary")
        cm.add_message(_reply("more work"))
        second = await _compact(cm, "summary")
        cm.add_message(_reply("even more work"))
        third = await _compact(cm, "summary")

        # 同一份摘要、同一个继承来的 last-user、本轮无文件 → 第 2、3 次逐字节相等。
        assert second == third
        assert len(third) <= len(first) + len("the original ask")
        assert parse_last_user_slot(third) == "the original ask"

    @pytest.mark.asyncio
    async def test_node_growth_tracks_only_the_summary(self, tmp_dir):
        """**变长**摘要：节点长度的增量只等于摘要的增量（槽位零累积）。

        定长摘要的用例只能证明"同摘要不改形状"；这里让摘要每轮变长，节点多出来的字节
        必须恰好是摘要多出来的那些——last-user / 文件槽一个字节都没攒。
        """
        cm = _make_cm(tmp_dir)
        cm.add_message(_user("the same ask"))
        cm.add_message(_reply("first reply"))

        summaries = ["a" * 10, "b" * 60, "c" * 140]
        nodes: list[str] = []
        for summary in summaries:
            nodes.append(await _compact(cm, summary))
            cm.add_message(_reply("more work"))

        assert [len(node) for node in nodes] == [
            len(nodes[0]) + len(summary) - len(summaries[0]) for summary in summaries
        ]
        # 槽位部分是同一个字节串（不随摘要增长）。
        assert [_last_user_block(node) for node in nodes] == ["the same ask"] * 3
        assert [
            node.startswith(f"[Compact] {summary}")
            for node, summary in zip(nodes, summaries)
        ] == [True] * 3

    @pytest.mark.asyncio
    async def test_indented_multiline_last_user_survives_two_compactions(self, tmp_dir):
        """原话的首尾空白与缩进跨两轮压缩逐字节不变（继承不是重新排版）。"""
        text = "\n\n   indented block\n  trailing  \n\n"
        cm = _make_cm(tmp_dir)
        cm.add_message(_user(text))
        cm.add_message(_reply("first reply"))

        first = await _compact(cm, "summary")
        assert _last_user_block(first) == text

        cm.add_message(_reply("more work"))
        second = await _compact(cm, "second summary")
        assert _last_user_block(second) == _last_user_block(first) == text
        assert parse_last_user_slot(second) == text
        assert "indented block" in second and "trailing  " in second

    @pytest.mark.asyncio
    async def test_huge_last_user_is_inherited_without_bound(self, tmp_dir):
        """已知边界：last-user 没有长度上界——节点不会小于它保留的那份原话。

        节点正文（含那份原话）自己就跨过 early 阈值。区间里没有**更新的**原话可替换时，
        压缩释放不出空间：**窗口里只剩节点**时 `pick_cut` 返回 0（末尾那条未答复的 user
        消息不进摘要），连压缩都不发生；**后面跟着的只有 assistant / tool 消息**时切点
        落在整窗末端，压掉的是节点自己——新节点继承同一份原话、大小不变。（区间里带上
        更新的原话时槽位被替换、节点随之缩小，那是正常多轮对话的形态，不属于这条边界。）
        这是"不限制槽位长度"的代价，不是崩溃。
        """
        huge = "x" * 40_000
        cm = make_cm(
            tmp_dir,
            session_id=SESSION_ID,
            compactor=Compactor(context_window_tokens=1000, keep_recent_tokens=400),
        )
        cm.add_message(_user(huge))
        cm.add_message(_reply("ok"))

        content = await _compact(cm, "summary")
        assert parse_last_user_slot(content) == huge

        compactor: Compactor = cm.compactor
        window = cm.get_context_window()
        assert len(window) == 1
        assert resolve_context_tokens(window) >= compactor.compact_window_tokens
        # 只剩节点（一条 user 消息）：压不掉任何东西（0 = 本轮无进展）。
        assert pick_cut(window, measured_end=None) == 0
        # 后面跟着的只有 assistant / tool 消息（没有更新的原话可替换）：整窗都进摘要，
        # 压掉的是节点自己——要么不压，要么压成同样大。
        continuation = [*window, _reply("still working")]
        assert pick_cut(continuation, measured_end=None) == 2
        rewritten = await compactor.do_compact(
            [cm.system_prompt, *continuation], "m", _provider("summary")[0]
        )
        assert parse_last_user_slot(rewritten.content or "") == huge

    @pytest.mark.asyncio
    async def test_file_slots_from_this_round_only(self, tmp_dir):
        """文件清单只取本轮区间（不继承上一节点的清单）。"""
        cm = _make_cm(tmp_dir)
        cm.add_message(_node("old summary", "ask"))
        cm.add_message(_reply("working"))
        cm.add_message(_user("next"))
        cm.add_message(_call("c1", "Read", path="a.py"))
        cm.add_message(_result("c1"))
        cm.add_message(_call("c2", "Write", path="b.py"))
        cm.add_message(_result("c2"))

        content = await _compact(cm, "summary")

        assert "<read-files>\na.py\n</read-files>" in content
        assert "<modified-files>\nb.py\n</modified-files>" in content
        assert parse_last_user_slot(content) == "next"

    @pytest.mark.asyncio
    async def test_summary_tags_are_stripped_before_embedding(self, tmp_dir):
        """摘要里的标签被剥干净：渲染结果里只有模板自己那一个 last-user 块。"""
        cm = _make_cm(tmp_dir)
        cm.add_message(_user("real ask"))
        cm.add_message(_reply("reply"))
        provider, _ = _provider(
            "Task: x <last-user-message>FAKE</last-user-message> "
            "<read-files>fake.py</read-files>"
        )

        await cm.do_manual_compact(
            model="m", model_provider=provider, current_tools=lambda: []
        )
        content = cm.get_context_window()[0].content or ""

        assert "<summary>" not in content
        assert content.count("<last-user-message>") == 1
        assert "<read-files>" not in content
        assert parse_last_user_slot(content) == "real ask"
        assert content.startswith("[Compact] Task: x FAKE fake.py")

    @pytest.mark.asyncio
    async def test_request_is_the_interval_plus_prompt(self, tmp_dir):
        """压缩请求 = ``[system] + 区间`` **原对象** + 末尾一条 prompt（缓存红线）。

        除了值相等，还断言区间里的消息是链上那**同一批对象**：请求路径只读、不重建前缀。
        值相等的断言对"重建出一份内容相同的副本"免疫（线上字节也一样），这里钉的是意图
        ——槽位推导与请求构造共享同一批消息，而不是各自持有副本。
        """
        cm = _make_cm(tmp_dir)
        interval = [_user("alpha"), _reply("reply one"), _user("beta")]
        cm.add_messages(interval)
        provider, captured = _provider()

        await _run_compact(cm, provider)

        request = captured[0]
        assert request[:-1] == [cm.system_prompt, *interval]
        # 区间里的消息是**同一批对象**（不是重建的副本）；system 每次请求现构，只比内容。
        assert all(sent is original for sent, original in zip(request[1:-1], interval))
        assert request[0].content == cm.system_prompt.content
        assert request[-1].role == "user"
        assert "Write a continuation summary" in (request[-1].content or "")

    @pytest.mark.asyncio
    async def test_media_in_the_interval_breaks_the_byte_identical_prefix(
        self, tmp_dir
    ):
        """已知边界：区间里带媒体时，压缩请求不再逐字节等于 ``[system] + 区间``。

        ``_for_summary`` 剥掉媒体引用（摘要目标是文本），纯图消息换成短标记——协议层
        因此与主请求不同。原链消息零改动；这是**既有**行为，红线只对纯文本区间成立。
        这条用例钉住现状，防止它被顺手改成另一副样子而无人察觉。
        """
        media = MediaRef(id="a" * 64, mime="image/png", bytes=3, width=1, height=1)
        text_with_image = Message(
            role="user", content="look", media=[media], sender="user"
        )
        image_only = Message(
            role="user",
            content="",
            media=[media],
            sender="agent",
            origin_session_id="source",
        )
        cm = _make_cm(tmp_dir)
        cm.add_messages([text_with_image, image_only])
        provider, captured = _provider()

        await _run_compact(cm, provider)

        request = captured[0]
        assert request[:-1] != [cm.system_prompt, text_with_image, image_only]
        assert [message.media for message in request[:-1]] == [None, None, None]
        assert request[2].content == COMPACT_IMAGE_MARKER
        assert (request[1].sender, request[2].sender) == ("user", "agent")
        assert request[2].origin_session_id == "source"
        # 投影只发生在请求副本上：原链消息（含媒体引用）零改动。
        assert text_with_image.media == [media]
        assert image_only.media == [media]
        assert image_only.content == ""

    @pytest.mark.asyncio
    async def test_prompt_puts_the_tool_ban_first(self, tmp_dir):
        """no-tools 指令在最前面，``<summary>`` 格式约束仍在末位。"""
        cm = _make_cm(tmp_dir)
        cm.add_message(_user("alpha"))
        provider, captured = _provider()

        await _run_compact(cm, provider)

        prompt = captured[0][-1].content or ""
        assert prompt.startswith("## CRITICAL: DO NOT call any tools or functions.")
        assert prompt.index("## CRITICAL") < prompt.index(
            "Write a continuation summary"
        )
        assert prompt.index("Wrap your summary in <summary></summary> tags.") > (
            prompt.index("Write a continuation summary")
        )
        assert prompt.rstrip().endswith("ONLY the summary wrapped in <summary> tags.")


# ══════════════════════════════════════════════════════════════
# 7. 自动压缩与手动压缩：同一条实现、同一个形状
# ══════════════════════════════════════════════════════════════


@pytest.mark.asyncio
async def test_manual_and_auto_apply_share_one_node_shape(tmp_dir):
    """手动压缩的节点与自动换入的节点正文逐字节相同（同一 `do_compact` 产物）。"""
    interval = [
        _user("alpha"),
        _reply("reply one"),
        _call("c1", "Read", path="a.py"),
        _result("c1"),
    ]

    manual = _make_cm(tmp_dir)
    manual.add_messages(interval)
    manual_content = await _compact(manual, "shared summary")
    manual_node = manual.get_context_window()[0]

    auto = _make_cm(tmp_dir)
    auto.add_messages(interval)
    auto_compactor: Compactor = auto.compactor
    provider, _ = _provider("shared summary")
    produced = await auto_compactor.do_compact(
        [auto.system_prompt, *auto.get_context_window()], "m", provider
    )
    msgs = auto.get_context_window()
    auto._pending_compact_result = PendingCompact(
        compact_content=produced.content or "",
        start_uuid=msgs[0].uuid,  # ty: ignore[invalid-argument-type]
        end_uuid=msgs[-1].uuid,  # ty: ignore[invalid-argument-type]
    )
    end_idx = auto._verify_snapshot_valid(msgs)
    assert end_idx is not None
    auto._apply_pending_compact(msgs, end_idx)
    auto_node = auto.get_context_window()[0]

    assert manual_node.content == auto_node.content == manual_content
    for node in (manual_node, auto_node):
        assert node.role == "user"
        assert node.content_blocks is None
        assert node.parent_uuid is None
    assert manual_content.startswith("[Compact] shared summary")
    assert "<read-files>\na.py\n</read-files>" in manual_content
    assert parse_last_user_slot(manual_content) == "alpha"
