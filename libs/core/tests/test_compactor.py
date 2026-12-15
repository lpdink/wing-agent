"""Compactor 单测：字段与阈值、切割点计算、do_compact、以及 ContextManager 的接线。"""

from __future__ import annotations

from hashlib import sha256
from sys import getsizeof
from typing import AsyncIterator

import pytest
from pydantic import TypeAdapter

from _support import default_compactor, make_cm
from wing.context import Compactor, pick_cut, resolve_context_tokens
from wing.context.compaction import (
    _TEXT_ESTIMATE_MAX_BYTES,
    _TEXT_ESTIMATE_MAX_ENTRIES,
    _TEXT_ESTIMATE_MIN_CHARS,
)
from wing.schema import (
    ContentBlock,
    LLMResponse,
    LLMUsage,
    MediaRef,
    Message,
    TextBlock,
    ThinkingBlock,
    ToolCall,
    ToolUseBlock,
)


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------

DEFAULT_MODEL = "test-model"


def _capturing_provider():
    """Return (provider, state_dict) -- state_dict is populated on call."""
    state: dict = {}

    async def _gen(
        self,
        messages: list[Message],
        model: str,
        tools: list | None = None,
        stream: bool = False,
        options: object = None,
    ) -> AsyncIterator[LLMResponse]:
        state["messages"] = messages
        state["model"] = model
        state["tools"] = tools
        yield LLMResponse(content="<summary>ok</summary>")

    return type("MockProvider", (), {"generate": _gen})(), state


def _mock_provider(response: LLMResponse):
    async def _gen(
        self,
        messages: list[Message],
        model: str,
        tools: list | None = None,
        stream: bool = False,
        options: object = None,
    ) -> AsyncIterator[LLMResponse]:
        yield response

    return type("MockProvider", (), {"generate": _gen})()


# ===================================================================
# 1. Init & Renamed Fields
# ===================================================================


class TestCompactorInit:
    def test_init_with_values(self):
        c = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        assert c.context_window_tokens == 100_000
        assert c.keep_recent_tokens == 20_000
        assert c.compact_window_tokens == 80_000

    def test_requires_both_params(self):
        with pytest.raises(TypeError):
            Compactor()  # ty: ignore[missing-argument]

    def test_custom_values(self):
        c = Compactor(context_window_tokens=256_000, keep_recent_tokens=50_000)
        assert c.context_window_tokens == 256_000
        assert c.keep_recent_tokens == 50_000
        assert c.compact_window_tokens == 206_000

    def test_constraint_violation(self):
        with pytest.raises(
            ValueError, match="context_window_tokens must > keep_recent_tokens"
        ):
            Compactor(context_window_tokens=100, keep_recent_tokens=200)

    def test_no_old_attrs(self):
        c = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        assert not hasattr(c, "trigger_compact_tokens")
        assert not hasattr(c, "compact_target_tokens")

    def test_set_window_rebinds_both_thresholds(self):
        c = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        c.set_window(context_window_tokens=1_000, keep_recent_tokens=400)
        assert c.context_window_tokens == 1_000
        assert c.keep_recent_tokens == 400
        assert c.compact_window_tokens == 600

    def test_set_window_rejects_invalid_pair_without_mutation(self):
        c = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        with pytest.raises(
            ValueError, match="context_window_tokens must > keep_recent_tokens"
        ):
            c.set_window(context_window_tokens=100, keep_recent_tokens=200)
        # 先校验后赋值：失败路径状态零变化。
        assert c.context_window_tokens == 100_000
        assert c.keep_recent_tokens == 20_000
        assert c.compact_window_tokens == 80_000

    def test_copy_is_independent(self):
        """副本各自持有阈值：改写副本不影响原件（每会话一份的隔离语义）。"""
        original = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        clone = original.copy()
        assert clone is not original
        assert (clone.context_window_tokens, clone.keep_recent_tokens) == (
            100_000,
            20_000,
        )
        clone.set_window(context_window_tokens=1_000, keep_recent_tokens=400)
        assert original.context_window_tokens == 100_000
        assert original.keep_recent_tokens == 20_000
        assert clone.compact_window_tokens == 600

    def test_no_model_attr(self):
        assert not hasattr(
            Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000), "model"
        )
        assert not hasattr(
            Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000),
            "model_provider",
        )


# ===================================================================
# 2. Threshold Methods
# ===================================================================


class TestThresholdMethods:
    def test_need_early_trigger_below(self):
        c = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        # compact_window_tokens = 80_000
        msgs = [Message(role="user", content="x" * 100)]  # ~25 tokens
        assert c.need_early_trigger(msgs) is False

    def test_need_early_trigger_above(self):
        c = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        msgs = [Message(role="user", content="x" * 400_000)]  # ~100K tokens
        assert c.need_early_trigger(msgs) is True

    def test_need_early_trigger_server_tokens(self):
        c = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        msgs = [Message(role="user", content="short")]
        # server_tokens overrides local estimation
        assert c.need_early_trigger(msgs, server_tokens=80_000) is True
        assert c.need_early_trigger(msgs, server_tokens=79_999) is False

    def test_need_apply_compact_below(self):
        c = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        msgs = [Message(role="user", content="x" * 100)]
        assert c.need_apply_compact(msgs) is False

    def test_need_apply_compact_above(self):
        c = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        msgs = [Message(role="user", content="x" * 500_000)]  # ~125K tokens
        assert c.need_apply_compact(msgs) is True

    def test_need_apply_compact_server_tokens(self):
        c = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        msgs = [Message(role="user", content="short")]
        assert c.need_apply_compact(msgs, server_tokens=100_000) is True
        assert c.need_apply_compact(msgs, server_tokens=99_999) is False

    def test_resolve_context_tokens_stays_server_wins(self):
        """口径本身不动：服务端数字（非零）在场就返回它，本地估算不参与。

        `resolve_context_tokens` 是压缩阈值与 `context_stats` 显示数字的唯一口径；
        换入判定在 `ContextManager` 里另取 `max(服务端口径, 估算)`，不在这里。
        """
        msgs = [Message(role="user", content="x" * 400_000)]  # 估算 ~120K
        assert resolve_context_tokens(msgs, server_tokens=1) == 1
        assert resolve_context_tokens(msgs, server_tokens=99_999) == 99_999
        # 0 / None 视同缺失：退回本地估算（口径的既有分支）。
        assert resolve_context_tokens(msgs, server_tokens=0) > 100_000
        assert resolve_context_tokens(msgs, server_tokens=None) > 100_000


def test_context_estimates_follow_mutable_message_inputs():
    compactor = Compactor(context_window_tokens=800, keep_recent_tokens=200)
    user = Message(role="user", content="a" * 300)
    block = TextBlock(text="b" * 300)
    assistant = Message(role="assistant", content_blocks=[block])
    messages = [user, assistant]

    def check_estimate() -> int:
        expected = sum(message.estimate_tokens() for message in messages)
        assert resolve_context_tokens(messages) == expected
        assert compactor.context_tokens(messages) == expected
        assert compactor.need_early_trigger(messages) is (expected >= 600)
        assert compactor.need_apply_compact(messages) is (expected >= 800)
        return expected

    initial = check_estimate()
    user.content = "a\n'\t\\🙂" * 120
    block.text = "中" * 700
    assert check_estimate() > 800 > initial

    thinking = ThinkingBlock(thinking="思考" * 30)
    tool = ToolUseBlock(id="call", name="Read", input={"nested": ["file"]})
    assistant.content_blocks = [block, thinking, tool, TextBlock(text="tail")]
    before_edit = check_estimate()
    tool.input["nested"].append("文件" * 20)
    assert check_estimate() > before_edit
    thinking.redacted = True
    assert check_estimate() < before_edit

    ref = MediaRef(id="image", mime="image/png", bytes=200, width=30, height=30)
    without_media = check_estimate()
    user.media = [ref, ref]
    assert check_estimate() == without_media + 4
    ref.width = 50
    assert check_estimate() == without_media + 4
    ref.width = 51
    assert check_estimate() == without_media + 6

    user.media = None
    user.tool_call_id = "tool-result"
    assert check_estimate() > without_media
    user.tool_call_id = None
    user.role = "system"
    check_estimate()
    assert compactor.context_tokens(messages, server_tokens=23) == 23


@pytest.mark.parametrize("role", ["system", "user", "assistant", "tool"])
def test_equal_plain_text_cache_keys_have_equal_estimates(role):
    text = "Mixed 中文\n'\t🙂 " * 40
    content = None if role == "assistant" else text
    blocks: list[ContentBlock] | None = (
        [TextBlock(text=text)] if role == "assistant" else None
    )
    first = Message(role=role, content=content, content_blocks=blocks)
    second = Message(
        role=role,
        content=content,
        content_blocks=blocks,
        uuid="another-message",
        parent_uuid="a-previous-message",
        unzip_last_uuid="a-different-chain-tail",
        usage_boundary_uuid="another-boundary",
        ts="2026-01-01T00:00:00",
        stop_reason="length",
        usage=LLMUsage(prompt_tokens=192),
        origin_session_id="another-session",
        tool_success=True,
    )
    first_key = first.text_estimate_key(_TEXT_ESTIMATE_MIN_CHARS)
    second_key = second.text_estimate_key(_TEXT_ESTIMATE_MIN_CHARS)
    assert first_key == second_key == (role, text)
    assert repr(first) == repr(second)

    compactor = default_compactor()
    assert compactor.context_tokens([first]) == first.estimate_tokens()
    assert compactor.context_tokens([first, second]) == sum(
        message.estimate_tokens() for message in (first, second)
    )


@pytest.mark.parametrize(
    "count", [_TEXT_ESTIMATE_MAX_ENTRIES, _TEXT_ESTIMATE_MAX_ENTRIES + 1]
)
def test_repeated_window_reuses_bounded_prefix(monkeypatch, count):
    compactor = default_compactor()
    messages = [
        Message(role="user", content=f"{i:03d}" + "x" * 300) for i in range(count)
    ]
    estimate_tokens = Message.estimate_tokens
    scored = []

    def track(message: Message) -> int:
        scored.append(message)
        return estimate_tokens(message)

    monkeypatch.setattr(Message, "estimate_tokens", track)
    expected = compactor.context_tokens(messages)
    assert scored == messages
    scored.clear()
    assert compactor.context_tokens(messages) == expected
    assert scored == messages[_TEXT_ESTIMATE_MAX_ENTRIES:]


def test_window_estimates_bound_retained_text_and_drop_old_inputs():
    compactor = default_compactor()
    messages = [Message(role="user", content=f"{i}" + "x" * 100_000) for i in range(6)]
    combined = Message(
        role="assistant",
        content_blocks=[TextBlock(text="a" * 300_000), TextBlock(text="b" * 300_000)],
    )
    oversized = Message(role="user", content="c" * 600_000)
    window = [*messages, combined, oversized]
    assert compactor.context_tokens(window) == resolve_context_tokens(window)
    retained = {text for _, text in compactor._text_estimates}
    assert retained == {message.content for message in messages[:5]}
    assert sum(getsizeof(text) for text in retained) <= _TEXT_ESTIMATE_MAX_BYTES

    messages[0].content = "revised " * 300
    window = messages[:1]
    assert compactor.context_tokens(window) == resolve_context_tokens(window)
    assert set(compactor._text_estimates) == {("user", messages[0].content)}


def test_window_estimates_reserve_space_for_unicode_serialization():
    compactor = default_compactor()
    texts = ("中" * 40_000, "界" * 40_000, "字" * 120_000)
    messages = [Message(role="user", content=text) for text in texts]
    expected = compactor.context_tokens(messages)
    assert set(compactor._text_estimates) == {("user", text) for text in texts[:2]}

    serializer = TypeAdapter(str)
    for text in texts:
        serializer.dump_json(text)

    assert (
        sum(getsizeof(text) for _, text in compactor._text_estimates)
        <= _TEXT_ESTIMATE_MAX_BYTES
    )
    assert (
        compactor.context_tokens(messages)
        == resolve_context_tokens(messages)
        == expected
    )


# ===================================================================
# 3. pick_cut —— 触发那次测量覆盖的前缀
# ===================================================================


def _reply(text: str) -> Message:
    return Message(role="assistant", content_blocks=[TextBlock(text=text)])


def _user(text: str) -> Message:
    return Message(role="user", content=text)


class TestPickCut:
    def test_cut_is_where_the_measurement_stops(self):
        """有服务端口径：切点 = 携带那条 usage 的 assistant 的下标（区间严格取它之前）。"""
        messages = [_user("u1"), _reply("a1"), _user("u2"), _reply("a2"), _user("u3")]
        assert pick_cut(messages, measured_end=3) == 3

    def test_no_measurement_falls_back_to_the_whole_window(self):
        """没有可信 usage（阈值按本地估算）：估算覆盖整窗，切点取整窗末端。"""
        messages = [_user("u1"), _reply("a1"), _user("u2"), _reply("a2")]
        assert pick_cut(messages, measured_end=None) == 4

    def test_trailing_user_stays_out_of_the_estimate_path(self):
        """估算路径上末尾那条 user 消息是本轮输入：原话留在链上，不进摘要。"""
        assert pick_cut([_user("u1"), _reply("a1")], measured_end=None) == 2
        assert pick_cut([_user("u1"), _user("current ask")], measured_end=None) == 1

    def test_nothing_to_compress(self):
        """切点 0（窗口头就是测量末端 / 只有一条 user 消息）：本轮零进展。"""
        assert pick_cut([_user("u1"), _reply("a1")], measured_end=0) == 0
        assert pick_cut([], measured_end=None) == 0
        assert pick_cut([_user("u1")], measured_end=None) == 0


# ===================================================================
# 4. do_compact
# ===================================================================


class TestDoCompact:
    @pytest.mark.asyncio
    async def test_appends_compact_prompt(self):
        c = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        full = [
            Message(role="system", content="You are helpful."),
            Message(role="user", content="hello"),
        ]
        prov, state = _capturing_provider()
        resp = await c.do_compact(full, DEFAULT_MODEL, prov)
        msgs = state["messages"]
        assert len(msgs) == len(full) + 1
        assert msgs[-1].role == "user"
        assert "Write a continuation summary" in (msgs[-1].content or "")
        assert resp.content == (
            "[Compact] ok\n\n<last-user-message>\nhello\n</last-user-message>"
        )

    @pytest.mark.asyncio
    async def test_instruction_inserted_between_body_and_format(self):
        """用户指令条件插入 BODY 与 FORMAT 之间；工具禁令在前、格式约束末位。"""
        c = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        full = [Message(role="system", content="sys")]
        prov, state = _capturing_provider()

        await c.do_compact(
            full, DEFAULT_MODEL, prov, instruction="保留架构决策与未完成的 TODO"
        )
        content = state["messages"][-1].content or ""
        assert "Additional instruction from the user" in content
        assert "保留架构决策与未完成的 TODO" in content
        # 顺序：CRITICAL 禁令 → 主体末段 → 用户指令 → <summary> 标签约束
        body_end = content.index("immediate resumption of the task.")
        ins = content.index("保留架构决策与未完成的 TODO")
        wrap = content.index("Wrap your summary in <summary></summary> tags.")
        critical = content.index("## CRITICAL")
        assert critical < body_end < ins < wrap

    @pytest.mark.asyncio
    @pytest.mark.parametrize(
        "kwargs", [{}, {"instruction": "   "}], ids=["omitted", "blank"]
    )
    async def test_default_prompt_bytes(self, kwargs):
        c = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        full = [Message(role="system", content="sys")]
        prov, state = _capturing_provider()

        await c.do_compact(full, DEFAULT_MODEL, prov, **kwargs)

        content = state["messages"][-1].content
        assert content is not None
        # 原始压缩提示词 UTF-8 字节的摘要，独立于实现中的三个片段。
        assert sha256(content.encode("utf-8")).hexdigest() == (
            "719fb59644f0874ca9ffead21af3ac3467debc3e188738a71add346f914cc24c"
        )

    @pytest.mark.asyncio
    async def test_tool_calls_silently_ignored(self):
        c = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        full = [Message(role="system", content="sys")]
        prov = _mock_provider(
            LLMResponse(
                content="<summary>real</summary>",
                tool_calls=[ToolCall(id="x", name="Bash", arguments={"x": "y"})],
            )
        )
        resp = await c.do_compact(full, DEFAULT_MODEL, prov)
        assert resp.content == "[Compact] real"

    @pytest.mark.asyncio
    async def test_missing_summary_raises(self):
        c = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        full = [Message(role="system", content="sys")]
        prov = _mock_provider(LLMResponse(content="no tags"))
        with pytest.raises(RuntimeError, match="extract summary"):
            await c.do_compact(full, DEFAULT_MODEL, prov)

    @pytest.mark.asyncio
    async def test_empty_messages(self):
        c = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        prov, state = _capturing_provider()
        await c.do_compact([], DEFAULT_MODEL, prov)
        assert len(state["messages"]) == 1  # only the compact prompt

    @pytest.mark.asyncio
    async def test_appends_compact_prompt_after_full_history(self):
        h = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        full = [
            Message(role="system", content="You are helpful."),
            Message(role="user", content="hello"),
            Message(role="assistant", content_blocks=[TextBlock(text="hi")]),
        ]
        prov, state = _capturing_provider()
        resp = await h.do_compact(full, DEFAULT_MODEL, prov)
        msgs = state["messages"]
        assert len(msgs) == len(full) + 1
        assert msgs[-1].role == "user"
        assert "Write a continuation summary" in (msgs[-1].content or "")
        assert "DO NOT call any tools" in (msgs[-1].content or "")
        assert resp.content == (
            "[Compact] ok\n\n<last-user-message>\nhello\n</last-user-message>"
        )
        assert msgs[0].content == "You are helpful."
        assert msgs[1].content == "hello"
        assert msgs[2].content == "hi"

    @pytest.mark.asyncio
    async def test_tool_calls_ignored_and_summary_extracted_from_surrounding_text(self):
        h = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        full = [Message(role="system", content="You are helpful.")]
        prov = _mock_provider(
            LLMResponse(
                content="prefix<summary>real summary</summary>suffix",
                tool_calls=[ToolCall(id="x", name="Bash", arguments={"x": "y"})],
            )
        )
        resp = await h.do_compact(full, DEFAULT_MODEL, prov)
        assert resp.content == "[Compact] real summary"

    @pytest.mark.asyncio
    async def test_reasoning_content_preserved(self):
        h = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        full = [Message(role="system", content="You are helpful.")]
        prov = _mock_provider(
            LLMResponse(content="<summary>x</summary>", reasoning_content="think...")
        )
        resp = await h.do_compact(full, DEFAULT_MODEL, prov)
        assert resp.reasoning_content == "think..."

    @pytest.mark.asyncio
    async def test_model_passed_through(self):
        h = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        full = [Message(role="system", content="You are helpful.")]
        prov, state = _capturing_provider()
        await h.do_compact(full, "my-main-model", prov)
        assert state["model"] == "my-main-model"

    @pytest.mark.asyncio
    async def test_tools_passed_through(self):
        """tools 参数被透传给 provider.generate。"""
        h = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        full = [Message(role="system", content="You are helpful.")]
        prov, state = _capturing_provider()
        my_tools = ["Bash", "Read"]
        await h.do_compact(full, "m", prov, tools=my_tools)
        assert state["tools"] == my_tools

    @pytest.mark.asyncio
    async def test_tools_defaults_to_none(self):
        """不传 tools 时透传 None（与主 agent 调用不一致时不命中缓存，但兼容）。"""
        h = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        full = [Message(role="system", content="You are helpful.")]
        prov, state = _capturing_provider()
        await h.do_compact(full, "m", prov)
        assert state["tools"] is None

    @pytest.mark.asyncio
    async def test_empty_full_messages(self):
        h = Compactor(context_window_tokens=100_000, keep_recent_tokens=20_000)
        prov, state = _capturing_provider()
        await h.do_compact([], DEFAULT_MODEL, prov)
        assert len(state["messages"]) == 1
        assert state["messages"][0].role == "user"


# ===================================================================
# 5. ContextManager 接线（get_messages_for_llm 的压缩触发 / 应用路径）
# ===================================================================


class TestGetMessagesForLlm:
    @pytest.mark.asyncio
    async def test_accepts_model_and_provider(self, tmp_dir):
        cm = make_cm(tmp_dir, compactor=default_compactor())
        cm.add_message(Message(role="user", content="hello"))
        llm_msgs = (
            await cm.get_messages_for_llm(
                model=DEFAULT_MODEL,
                model_provider=_mock_provider(
                    LLMResponse(content="<summary>t</summary>")
                ),
                current_tools=lambda: [],
            )
        ).messages
        assert len(llm_msgs) == 2
        assert llm_msgs[1].content == "hello"

    @pytest.mark.asyncio
    async def test_no_compact_path(self, tmp_dir):
        cm = make_cm(tmp_dir, compactor=default_compactor())
        cm.add_message(Message(role="user", content="hello"))
        cm.add_message(Message(role="assistant", content_blocks=[TextBlock(text="hi")]))
        llm_msgs = (
            await cm.get_messages_for_llm(
                model=DEFAULT_MODEL,
                model_provider=_mock_provider(
                    LLMResponse(content="<summary>t</summary>")
                ),
                current_tools=lambda: [],
            )
        ).messages
        assert len(llm_msgs) == 3

    @pytest.mark.asyncio
    async def test_compact_uses_main_model(self, tmp_dir):
        """Background compact passes the main model to the provider."""
        low_threshold = Compactor(context_window_tokens=50, keep_recent_tokens=10)
        cm = make_cm(tmp_dir, compactor=low_threshold)
        cm.add_message(Message(role="user", content="x" * 200))
        cm.add_message(
            Message(role="assistant", content_blocks=[TextBlock(text="y" * 200)])
        )
        cm.add_message(Message(role="user", content="z" * 50))
        prov, state = _capturing_provider()
        await cm.get_messages_for_llm(
            model="main-model", model_provider=prov, current_tools=lambda: []
        )
        if cm._pending_compact_task:
            await cm._pending_compact_task
        assert state.get("model") == "main-model"

    @pytest.mark.asyncio
    async def test_compact_failure_no_result(self, tmp_dir):
        """Background compact failure → result stays None, original messages returned."""
        low_threshold = Compactor(context_window_tokens=50, keep_recent_tokens=10)
        cm = make_cm(tmp_dir, compactor=low_threshold)
        cm.add_messages(
            [
                Message(role="user", content="x" * 500),
                Message(role="assistant", content_blocks=[TextBlock(text="y" * 500)]),
                Message(role="user", content="z" * 500),
            ]
        )
        prov = _mock_provider(LLMResponse(content="no summary tags"))
        llm_msgs = (
            await cm.get_messages_for_llm(
                model="m", model_provider=prov, current_tools=lambda: []
            )
        ).messages
        if cm._pending_compact_task:
            await cm._pending_compact_task
        assert cm._pending_compact_result is None
        assert len(llm_msgs) == 4  # system + 3 original messages


class TestCompactIntegration:
    @pytest.mark.asyncio
    async def test_compact_then_continue(self, tmp_dir):
        """Full async compact flow: early trigger → background → apply → continue."""
        low_threshold = Compactor(context_window_tokens=50, keep_recent_tokens=10)
        cm = make_cm(tmp_dir, compactor=low_threshold)
        cm.add_messages(
            [
                Message(role="user", content="old1"),
                Message(
                    role="assistant",
                    content_blocks=[TextBlock(text="old2 is a long message " * 8)],
                ),
                Message(role="user", content="old3"),
            ]
        )

        async def _gen(
            self,
            messages: list[Message],
            model: str,
            tools: list | None = None,
            stream: bool = False,
            options: object = None,
        ) -> AsyncIterator[LLMResponse]:
            yield LLMResponse(content="<summary>compressed old1 and old2</summary>")

        prov = type("MockProvider", (), {"generate": _gen})()

        await cm.get_messages_for_llm(
            model="main-model",
            model_provider=prov,  # ty: ignore[invalid-argument-type]
            current_tools=lambda: [],
        )

        # Wait for background task
        if cm._pending_compact_task:
            await cm._pending_compact_task

        cm.add_message(
            Message(role="assistant", content_blocks=[TextBlock(text="resp " * 20)])
        )
        cm.add_message(Message(role="user", content="more " * 20))

        llm_msgs = (
            await cm.get_messages_for_llm(
                model="main-model",
                model_provider=prov,  # ty: ignore[invalid-argument-type]
                current_tools=lambda: [],
            )
        ).messages

        assert len(llm_msgs) >= 2
        compact_found = any("[Compact]" in (m.content or "") for m in llm_msgs)
        if not compact_found:
            assert cm._pending_compact_result is not None  # still pending

        cm.add_message(Message(role="user", content="new question"))
        window = cm.get_context_window()
        assert len(window) >= 2
        assert "new question" in (window[-1].content or "")
