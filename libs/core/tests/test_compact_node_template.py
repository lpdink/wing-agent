"""压缩节点模板：槽位渲染 / 解析 / 文件清单 / 标签剥离。

契约见 ``docs/dev/compaction.md`` §2：节点正文是一条 user 消息，正文按模板承载四个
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
from wing.context import Compactor, ContextManager, PendingCompact
from wing.context.compaction import (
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
    Message,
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
    )
    node.uuid = "compact-node"
    return node


def _user(text: str) -> Message:
    return Message(role="user", content=text)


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
    def test_chain_root_user_with_prefix(self):
        node = Message(role="user", content="[Compact] x", parent_uuid=None)
        assert is_compact_node(node)

    def test_legacy_assistant_node_is_not(self):
        """旧记录（assistant + 块数组）不是压缩节点：自然退化，不特判。"""
        node = Message(
            role="assistant",
            content_blocks=[TextBlock(text="[Compact] x")],
            parent_uuid=None,
        )
        assert not is_compact_node(node)

    def test_user_with_parent_is_not(self):
        """正文以 [Compact] 开头的普通 user 消息（用户自己打的字）不是节点。"""
        node = Message(role="user", content="[Compact] x", parent_uuid="parent")
        assert not is_compact_node(node)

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

    def test_system_reminder_is_not_a_user_words_slot(self):
        """工具热切换注入的 System Reminder 是机器文本，不进 last-user 槽。"""
        interval = [
            _user("please fix the parser"),
            _reply("ok"),
            _user("[System Reminder] Your available tools have changed.\n\n<tools>…"),
        ]
        assert parse_last_user_slot(build_compact_node(interval, "s")) == (
            "please fix the parser"
        )

    def test_system_reminder_alone_leaves_no_slot(self):
        interval = [_user("[System Reminder] Your available tools have changed.")]
        assert build_compact_node(interval, "s") == "[Compact] s"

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

    def test_compact_looking_user_text_at_head_is_not_quoted(self):
        """正文以 [Compact] 开头的**用户**消息不进槽位（前缀是保留字）。"""
        interval = [_user("[Compact] not really a node")]
        assert build_compact_node(interval, "s") == "[Compact] s"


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
        """压缩请求 = ``[system] + 区间`` 逐字节原样 + 末尾一条 prompt（缓存红线）。"""
        cm = _make_cm(tmp_dir)
        interval = [_user("alpha"), _reply("reply one"), _user("beta")]
        cm.add_messages(interval)
        provider, captured = _provider()

        await _run_compact(cm, provider)

        request = captured[0]
        assert request[:-1] == [cm.system_prompt, *interval]
        assert request[-1].role == "user"
        assert "Write a continuation summary" in (request[-1].content or "")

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
