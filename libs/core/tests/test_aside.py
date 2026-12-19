"""Aside 机制单测：runner 口径 / 事件面 / 账本 head 语义 / 并发与取消。

红线（设计与任务书）：

- **I2 零副作用**：`AsideRunner` 的依赖集里没有写口（结构断言），事件全部
  `persist=False`（只广播、不进链、不进 resume 重放）。
- **失败可见**：空响应 / 只有工具调用 / 流未闭合各有明确错误类型与文案。
- **账本语义**：旁路调用记账（`purpose=aside:btw`）但**不推进 head**；会话第一笔就是
  旁路时不记账；分叉对照认 head 而不是 `calls[0]`。

前缀的唯一构造点（I1 的代码结构面）在 ``test_context_snapshot.py``：那里逐项对账主调用
与 `snapshot()` 的 messages / tools / 分段，本文件只消费那个快照。
"""

from __future__ import annotations

import asyncio
from collections.abc import AsyncIterator
from typing import get_args
from pathlib import Path
from typing import Any

import pytest
from _support import reset_event_bus

from wing.agent.aside import AsideChannel
from wing.agent.event_sink import AgentEventSink
from wing.aside import (
    DELTA_KINDS,
    DELTA_REASONING,
    DELTA_TEXT,
    AsideEmpty,
    AsideInterrupted,
    AsideProtocolError,
    AsideResult,
    AsideRunner,
    AsideSpec,
    btw_spec,
    ledger_purpose,
)
from wing.aside.spec import PURPOSE_BTW
from wing.chain import TrackedList
from wing.context import CacheLedger, ContextManager
from wing.context.cache_store import CacheStore
from wing.context.snapshot import RequestSnapshot
from wing.event import (
    ASIDE_DELTA_KINDS,
    ASIDE_DELTA_REASONING,
    ASIDE_DELTA_TEXT,
    EVENT_TYPES,
    FACT_EVENTS,
    AsideDeltaEvent,
    AsideDoneEvent,
    AsideFailedEvent,
    AsideStartedEvent,
    LLMCallMetricsEvent,
    WingEvent,
)
from wing.event.aside import AsideDeltaKind as ASIDE_DELTA_KIND_LITERAL
from wing.event_bus import event_bus
from wing.provider.base import ModelProvider, RequestOptions
from wing.schema import (
    CachePart,
    CacheProbe,
    MediaRef,
    ChainNode,
    LLMResponse,
    LLMUsage,
    Message,
    TextBlock,
    ThinkingBlock,
    Tool,
    ToolParam,
    ToolUseBlock,
)
from wing.store.file import FileMessageLog
from wing.telemetry import registry

# ─────────────────────────────────────────────────────────────────────────────
# 构造工具
# ─────────────────────────────────────────────────────────────────────────────


def make_tool(name: str) -> Tool:
    return Tool(
        name=name,
        description=f"{name} tool",
        params=[ToolParam(name="q", type="string")],
        function=lambda: None,
    )


USER = Message(role="user", content="first ask", uuid="u1")
ASSISTANT = Message(
    role="assistant", content_blocks=[TextBlock(text="first answer")], uuid="a1"
)


def make_cm(
    tmp_path: Path,
    *,
    session_id: str = "aside-cm",
    system_prompt: str = "SYS-PROMPT",
    compactor: Any = None,
) -> ContextManager:
    messages: TrackedList[ChainNode] = TrackedList(
        FileMessageLog(tmp_path / session_id)
    )
    return ContextManager(
        session_id=session_id,
        messages=messages,
        system_prompt=system_prompt,
        compactor=compactor,
        workspace=str(tmp_path),
    )


def snapshot(question: str = "why is the build red?") -> RequestSnapshot:
    """一个最小快照（runner / spec 测试用，与 ContextManager 无关）。"""
    return RequestSnapshot(
        messages=(
            Message(role="system", content="SYS"),
            Message(role="user", content="help me", uuid="u1"),
        ),
        tools=(
            make_tool("Bash"),
            make_tool("Read"),
        ),
        cache_parts=(CachePart.text("system:base", "SYS"),),
    )


class _StubProvider(ModelProvider):
    """按给定的**每次调用**的 chunk 序列产出（记录最近一次收到的请求参数）。

    ``_StubProvider(call_a, call_b, ...)``：一次调用消费一组；最后一组会被重放
    （单调用的用例只给一组）。
    """

    name = "stub"

    def __init__(self, *calls: list[LLMResponse]) -> None:
        super().__init__()
        self._calls = [list(chunks) for chunks in calls] or [[]]
        self.seen: dict[str, Any] = {}

    async def _generate(
        self,
        messages: list[Message],
        model: str,
        tools: list[Tool] | None = None,
        stream: bool = False,
        accumulator: Any = None,
        options: RequestOptions | None = None,
    ) -> AsyncIterator[LLMResponse]:
        self.seen = {
            "messages": messages,
            "model": model,
            "tools": tools,
            "stream": stream,
            "options": options,
        }
        # 真实 provider 在构建 body 的同一处写探针（契约）；替身照做，账本接线才可测。
        if options is not None and options.cache_probe is not None:
            options.cache_probe.set_segments(
                [*options.cache_parts, CachePart.text("system:wire", "w")]
            )
        chunks = self._calls.pop(0) if len(self._calls) > 1 else self._calls[0]
        for chunk in chunks:
            yield chunk


def _answer(text: str, usage: LLMUsage | None = None) -> list[LLMResponse]:
    """一次正常回答的两帧（usage 帧 + 权威块数组帧），与真实 provider 同构。"""
    return [
        LLMResponse(content=text, usage=usage or LLMUsage(prompt_tokens=1200)),
        LLMResponse(
            content_blocks=[TextBlock(text=text)],
            usage=LLMUsage(model="m", stop_reason="stop"),
        ),
    ]


# ─────────────────────────────────────────────────────────────────────────────
# 2. spec：尾消息的形态约束
# ─────────────────────────────────────────────────────────────────────────────


class TestSpec:
    def test_tail_must_be_a_user_message(self):
        with pytest.raises(ValueError, match="must be a user message"):
            AsideSpec(purpose=PURPOSE_BTW, tail=Message(role="system", content="no"))

    def test_btw_spec_appends_exactly_one_user_message(self):
        spec = btw_spec("  为什么构建挂了？ ")
        assert spec.purpose == PURPOSE_BTW
        assert spec.tail.role == "user"
        content = spec.tail.content or ""
        # 三句红线（旁路 / 禁工具 / 工具声明仅为缓存可见）+ 原话
        assert "NOT part of the main task" in content
        assert "Do NOT call any tools" in content
        assert "prompt cache" in content
        assert "为什么构建挂了？" in content
        assert content.strip() != "" and not content.endswith(" ")

    @pytest.mark.parametrize("question", ["", "   ", "\n\t "])
    def test_empty_question_is_invalid_input(self, question: str):
        from wing.common.utils import InvalidInputError

        with pytest.raises(InvalidInputError):
            btw_spec(question)

    def test_surrogate_text_is_rejected(self):
        from wing.common.utils import InvalidInputError

        with pytest.raises(InvalidInputError):
            btw_spec("broken \ud800 question")

    def test_ledger_purpose_is_prefixed(self):
        assert ledger_purpose(PURPOSE_BTW) == "aside:btw"


# ─────────────────────────────────────────────────────────────────────────────
# 3. runner：合法 / 空响应 / 只有 tool call / 流未闭合；零写口
# ─────────────────────────────────────────────────────────────────────────────


class TestRunner:
    @pytest.mark.asyncio
    async def test_happy_path_keeps_the_prefix_and_streams_text(self):
        provider = _StubProvider(_answer("because the test failed"))
        deltas: list[tuple[str, str]] = []
        spec = btw_spec("why?")

        result = await AsideRunner().run(
            snapshot(),
            spec,
            model="m",
            provider=provider,
            options=RequestOptions(session_id="s"),
            on_delta=lambda kind, text: deltas.append((kind, text)),
        )

        assert isinstance(result, AsideResult)
        assert result.content == "because the test failed"
        assert result.purpose == PURPOSE_BTW
        assert result.usage.prompt_tokens == 1200
        assert result.stop_reason == "stop"
        assert result.tools_ignored == ()
        assert result.cache is None, "账本归因由 channel 填（runner 不碰账本）"
        assert result.provider == "stub"
        assert deltas == [(DELTA_TEXT, "because the test failed")]

        # I1：请求体 = 快照前缀 + 一条尾消息，工具声明原样保留
        seen = provider.seen
        assert seen["messages"] == snapshot().extend(spec.tail)
        assert [t.effective_llm_name for t in seen["tools"]] == ["Bash", "Read"]
        assert seen["stream"] is True
        assert seen["options"].cache_parts == snapshot().cache_parts

    @pytest.mark.asyncio
    async def test_reasoning_streams_on_its_own_channel(self):
        """thinking 走 `kind=reasoning`，正文走 `kind=text`；两条都不进对方的通道。

        WHY：等待答案的卡片只显示"最近 2 行 thinking"（设计稿 §4.8），它需要
        reasoning 在**答案到达之前**就到；reasoning 混进正文则会污染权威全文。
        """
        provider = _StubProvider(
            [
                LLMResponse(reasoning_content="look at the log", usage=LLMUsage()),
                LLMResponse(reasoning_content=" then the lockfile", usage=LLMUsage()),
                LLMResponse(content="stale cache", usage=LLMUsage()),
                LLMResponse(
                    content_blocks=[
                        ThinkingBlock(thinking="look at the log then the lockfile"),
                        TextBlock(text="stale cache"),
                    ],
                    usage=LLMUsage(model="m", stop_reason="stop"),
                ),
            ]
        )
        deltas: list[tuple[str, str]] = []
        result = await AsideRunner().run(
            snapshot(),
            btw_spec("why?"),
            model="m",
            provider=provider,
            options=RequestOptions(session_id="s"),
            on_delta=lambda kind, text: deltas.append((kind, text)),
        )

        assert deltas == [
            (DELTA_REASONING, "look at the log"),
            (DELTA_REASONING, " then the lockfile"),
            (DELTA_TEXT, "stale cache"),
        ]
        # 权威副本仍在终局：正文只有正文，reasoning 单独一份。
        assert result.content == "stale cache"
        assert result.reasoning_content == "look at the log then the lockfile"

    def test_delta_kinds_match_the_wire_vocabulary(self):
        """三处词表 == 同一组事实：机制的、事件的常量、事件的字面量类型。

        `wing/aside/**` 不能 import 事件层（R7 叶子纯净），所以机制自带两个通道名；
        事件的 `kind` 是必填的封闭词表（`Literal`），构造用的常量是第二处拼写。
        这条把"三份"钉成一份：任何一处改名，这里立刻红。
        """
        assert DELTA_KINDS == ASIDE_DELTA_KINDS
        assert DELTA_TEXT == ASIDE_DELTA_TEXT
        assert DELTA_REASONING == ASIDE_DELTA_REASONING
        assert set(get_args(ASIDE_DELTA_KIND_LITERAL)) == set(ASIDE_DELTA_KINDS)

    @pytest.mark.asyncio
    async def test_text_with_tool_calls_reports_them_as_ignored(self):
        provider = _StubProvider(
            [
                LLMResponse(content="ok", usage=LLMUsage(prompt_tokens=100)),
                LLMResponse(
                    content_blocks=[
                        TextBlock(text="ok"),
                        ToolUseBlock(id="c1", name="Bash", input={"command": "ls"}),
                    ],
                    usage=LLMUsage(model="m"),
                ),
            ]
        )
        result = await AsideRunner().run(
            snapshot(), btw_spec("ls?"), model="m", provider=provider
        )
        assert result.content == "ok"
        assert result.tools_ignored == ("Bash",), "被丢弃的工具调用必须点名"

    @pytest.mark.asyncio
    async def test_tool_calls_without_text_fail_and_name_the_tool(self):
        provider = _StubProvider(
            [
                LLMResponse(
                    content_blocks=[
                        ToolUseBlock(id="c1", name="Bash", input={"command": "ls"}),
                    ]
                )
            ]
        )
        with pytest.raises(AsideEmpty) as excinfo:
            await AsideRunner().run(
                snapshot(), btw_spec("ls?"), model="m", provider=provider
            )
        assert "Bash" in str(excinfo.value)

    @pytest.mark.asyncio
    async def test_empty_answer_fails_visibly(self):
        provider = _StubProvider([LLMResponse(content_blocks=[])])
        with pytest.raises(AsideEmpty, match="no text"):
            await AsideRunner().run(
                snapshot(), btw_spec("why?"), model="m", provider=provider
            )

    @pytest.mark.asyncio
    async def test_unclosed_stream_is_a_protocol_error(self):
        """流在权威块数组之前结束（无 content_blocks）→ 与主 turn 同一判据。"""
        provider = _StubProvider([LLMResponse(content="half an ans")])
        with pytest.raises(AsideProtocolError, match="content_blocks"):
            await AsideRunner().run(
                snapshot(), btw_spec("why?"), model="m", provider=provider
            )

    @pytest.mark.asyncio
    async def test_stream_flag_follows_the_caller(self):
        """I1 把 `stream` 列进"必须与主调用相同"：机制按参数走，不写死。"""
        provider = _StubProvider(_answer("ok"))
        await AsideRunner().run(
            snapshot(), btw_spec("why?"), model="m", provider=provider, stream=False
        )
        assert provider.seen["stream"] is False

    @pytest.mark.asyncio
    async def test_media_is_not_stripped_from_the_prefix(self):
        """旁路不剥离媒体：共享前缀里的图片必须在请求里原样保留。

        压缩请求会剥媒体（它只摘文本），旁路不行——剥离会让前缀与主调用不同。这里钉住
        「机制没有动 media 字段」；序列化形态由 provider 决定（与主调用同一个）。
        """
        media = MediaRef(
            id="a" * 64, mime="image/png", bytes=68, width=1, height=1, name="x.png"
        )
        window = RequestSnapshot(
            messages=(
                Message(role="system", content="SYS"),
                Message(role="user", content="look", media=[media], uuid="u1"),
            ),
            tools=(),
            cache_parts=(),
        )
        provider = _StubProvider(_answer("it is a pixel"))
        await AsideRunner().run(
            window, btw_spec("what is this?"), model="m", provider=provider
        )
        sent = provider.seen["messages"]
        assert [ref.id for ref in (sent[1].media or ())] == [media.id], (
            "共享前缀里的媒体引用必须原样出现在旁路请求里"
        )
        assert sent[1].media[0].mime == "image/png"

    def test_runner_has_no_state(self):
        """I2 的实例面：runner 不持有任何状态对象（只接收参数）。

        依赖面（"runner 拿不到写口"）由 `test_layering.py` 的 R7 守：`wing/aside/**`
        的出边只允许协议类型与前缀快照。这里只钉"没有实例状态"——它保证调用之间没有
        可累积的东西（没有 accumulator、没有历史）。
        """
        assert vars(AsideRunner()) == {}
        assert vars(AsideRunner()).get("context_manager") is None


# ─────────────────────────────────────────────────────────────────────────────
# 4. 事件面：persist=False、不进链、不进 resume 重放
# ─────────────────────────────────────────────────────────────────────────────


class TestEvents:
    @pytest.mark.parametrize(
        "event_cls",
        [AsideStartedEvent, AsideDeltaEvent, AsideDoneEvent, AsideFailedEvent],
    )
    def test_events_are_broadcast_only(self, event_cls: type[WingEvent]) -> None:
        assert event_cls.persist is False
        assert event_cls.model_fields["type"].default not in FACT_EVENTS
        assert event_cls.model_fields["type"].default in EVENT_TYPES, (
            "事件类必须被 wing/event/__init__.py import（注册表从类派生）"
        )

    def test_emitting_them_never_touches_the_chain(self, tmp_path: Path):
        """sink 的严格发射路径对 persist=False 只广播：链零新增记录。"""
        received: list[Any] = []
        event_bus.subscribe(received.append)
        try:
            cm = make_cm(tmp_path, session_id="aside-events")
            sink = AgentEventSink(session_id=cm.id, append_event=cm.append_event)
            before = list(cm.get_context_window())

            sink.emit(AsideStartedEvent(purpose=PURPOSE_BTW))
            sink.emit(
                AsideDeltaEvent(
                    purpose=PURPOSE_BTW, kind=ASIDE_DELTA_TEXT, content="hel"
                )
            )
            sink.emit(
                AsideDoneEvent(
                    purpose=PURPOSE_BTW,
                    content="hello",
                    prompt_tokens=1200,
                    completion_tokens=80,
                    cached_tokens=1000,
                    tools_ignored=["Bash"],
                    cache_expected_tokens=1000,
                    cache_verdict="hit",
                    duration_ms=12,
                    model="qwen4-max",
                )
            )
            sink.emit(AsideFailedEvent(purpose=PURPOSE_BTW, message="boom"))

            assert list(cm.get_context_window()) == before, "旁路事件不得落盘进链"
            assert [type(event).__name__ for event in received] == [
                "AsideStartedEvent",
                "AsideDeltaEvent",
                "AsideDoneEvent",
                "AsideFailedEvent",
            ]
            # 广播帧带 session_id（客户端按 session 认领）
            assert {event.session_id for event in received} == {cm.id}
        finally:
            reset_event_bus()

    def test_live_metrics_are_not_emitted_by_aside(self, tmp_path: Path):
        """旁路不冒用主调用的直播面：`llm_call_metrics` 只属于 turn。"""
        received: list[Any] = []
        event_bus.subscribe(received.append)
        try:
            cm = make_cm(tmp_path, session_id="aside-metrics")
            sink = AgentEventSink(session_id=cm.id, append_event=cm.append_event)
            sink.emit(AsideDoneEvent(purpose=PURPOSE_BTW, content="x"))
            assert not any(isinstance(event, LLMCallMetricsEvent) for event in received)
        finally:
            reset_event_bus()


# ─────────────────────────────────────────────────────────────────────────────
# 5. 账本：advance_head=False（旁路叶子不推进 head）
# ─────────────────────────────────────────────────────────────────────────────


def parts(*labels: str) -> list[CachePart]:
    return [CachePart.text(label, f"content of {label}") for label in labels]


def head_of(session_id: str) -> str | None:
    return CacheStore(session_id).head_fp()


def recorded_purposes(session_id: str) -> list[str]:
    from wing.db import get_database

    rows = get_database().query(
        "SELECT purpose FROM cache_call WHERE session_id = ? ORDER BY id DESC",
        (session_id,),
    )
    return [row["purpose"] for row in rows]


class TestLedgerHeadSemantics:
    def test_aside_does_not_advance_the_head(self):
        ledger = CacheLedger("aside-head")
        main = parts("system:base", "tools:Bash")
        assert (
            ledger.record(
                main, purpose="main", model="m", provider="p", prompt=1000, cached=0
            )
            is not None
        )
        head_before = head_of("aside-head")
        assert head_before is not None

        aside = main + parts("history:u1:user")
        observation = ledger.record(
            aside,
            purpose=ledger_purpose(PURPOSE_BTW),
            model="m",
            provider="p",
            prompt=1200,
            cached=1000,
            advance_head=False,
        )

        assert observation is not None
        assert observation.verdict == "hit"
        assert observation.expected == 1000, "理论水位 = 参照主调用的 prompt（下界）"
        assert head_of("aside-head") == head_before, "旁路是叶子：head 必须不前进"
        assert recorded_purposes("aside-head") == ["aside:btw", "main"]

    def test_main_call_after_asides_is_still_attributed_against_the_head(self):
        """连续两条旁路之后，主调用仍命中的是**主参照**（不被旁路的 head 毒化）。"""
        ledger = CacheLedger("aside-chain")
        main = parts("system:base", "tools:Bash")
        ledger.record(
            main, purpose="main", model="m", provider="p", prompt=1000, cached=0
        )
        for index in range(2):
            ledger.record(
                main + parts(f"history:q{index}:user"),
                purpose=ledger_purpose(PURPOSE_BTW),
                model="m",
                provider="p",
                prompt=1200,
                cached=1000,
                advance_head=False,
            )
        second_main = main + parts("history:u1:user", "history:a1:assistant")
        observation = ledger.record(
            second_main,
            purpose="main",
            model="m",
            provider="p",
            prompt=1400,
            cached=1200,
        )

        assert observation is not None
        assert observation.verdict == "hit"
        assert observation.expected == 1000, (
            f"参照必须是 head（上一次主调用），不是最近一条旁路: {observation}"
        )
        assert ledger.report()["forks"] == []

    def test_first_ever_call_being_an_aside_is_not_recorded(self):
        ledger = CacheLedger("aside-first")
        assert (
            ledger.record(
                parts("system:base") + parts("history:u1:user"),
                purpose=ledger_purpose(PURPOSE_BTW),
                model="m",
                provider="p",
                prompt=900,
                cached=0,
                advance_head=False,
            )
            is None
        )
        assert recorded_purposes("aside-first") == [], (
            "没有可借的前缀就没有可归因的命中：不记账"
        )
        assert head_of("aside-first") is None
        assert ledger.report()["calls"] == []

    def test_fork_compares_against_the_head_not_the_latest_row(self):
        """对照侧 = head 对应的一条（不是 `calls[0]`——那可能是旁路叶子）。"""
        ledger = CacheLedger("aside-fork")
        first = parts("system:base", "tools:Bash")
        ledger.record(
            first, purpose="main", model="m", provider="p", prompt=1000, cached=0
        )
        # 旁路叶子（段列表是 first 的延伸 + 一条尾消息）
        ledger.record(
            first + parts("history:tail:user"),
            purpose=ledger_purpose(PURPOSE_BTW),
            model="m",
            provider="p",
            prompt=1200,
            cached=1000,
            advance_head=False,
        )
        # 主链换了分支：与 head 相比是分叉；与旁路叶子相比则不是（它更长）
        diverged = parts("system:base", "rules:/r.md", "tools:Bash")
        observation = ledger.record(
            diverged, purpose="main", model="m", provider="p", prompt=1300, cached=0
        )

        assert observation is not None
        assert observation.verdict == "prefix_broken", (
            "对照侧若错用旁路叶子，这里会判成 cold（旁路不是本次的前缀）"
        )
        assert observation.diverged == "rules:/r.md"

    def test_absent_head_falls_back_to_the_latest_call(self):
        """head 不存在（被手工清掉 / 从没记过）→ 退回旧口径 `calls[0]` 当对照侧。"""
        from wing.db import get_database

        ledger = CacheLedger("aside-nohead")
        base = parts("system:base")
        ledger.record(
            base, purpose="main", model="m", provider="p", prompt=100, cached=0
        )
        assert get_database().execute(
            "DELETE FROM cache_head WHERE session_id = ?", ("aside-nohead",)
        )
        observation = ledger.record(
            base + parts("history:u1:user"),
            purpose="main",
            model="m",
            provider="p",
            prompt=150,
            cached=100,
        )
        assert observation is not None
        assert observation.verdict == "hit"
        assert observation.expected == 100
        assert observation.diverged == ""

    def test_the_head_survives_an_aside_flood(self):
        """200 条旁路之后，head 对应的主调用仍在账本里、仍被当作对照侧。

        形态：主调用把 head 写到 A；随后一串旁路（每个都是 A + 一条不同尾消息）把窗口
        灌满——旁路不推进 head，所以窗口（`MAX_CALLS`）装不下"200 条旁路 + A"。

        没有保护时：A 被环形裁剪带走 → 下一次主调用拿不到对照侧（判 `cold`），旁路的
        参照也会退回 `_find_ref`（可能选到另一条旁路行）。两处都按新语义钉住：
        `trim` 留住 A、`recent` 按 fp 补读 A。
        """
        from wing.context.cache_ledger import MAX_CALLS
        from wing.context.cache_store import CacheStore
        from wing.db import get_database

        session_id = "aside-head-survives"
        ledger = CacheLedger(session_id)
        base = parts("system:base", "tools:Bash")
        ledger.record(
            base, purpose="main", model="m", provider="p", prompt=1000, cached=0
        )
        last_aside = None
        for index in range(MAX_CALLS):
            last_aside = ledger.record(
                base + parts(f"history:q{index}:user"),
                purpose=ledger_purpose(PURPOSE_BTW),
                model="m",
                provider="p",
                prompt=1200,
                cached=1000,
                advance_head=False,
            )
        assert head_of(session_id) is not None, "旁路不推进 head：它仍指向那次主调用"

        # ① trim 留住 head 行：否则补读也找不到东西。
        head = head_of(session_id)
        rows = get_database().query(
            "SELECT COUNT(*) AS n FROM cache_call WHERE session_id = ? AND fp = ?",
            (session_id, head),
        )
        assert rows[0]["n"] >= 1, "环形裁剪必须留住 head 对应的那一行"

        # ② 窗口（`MAX_CALLS`）容不下 head 行时按 fp 补读，顺序仍新→旧。
        recent = CacheStore(session_id).recent(MAX_CALLS)
        assert len(recent) == MAX_CALLS + 1, "窗口 + 补读的那一行"
        assert recent[-1].fp == head, "补读的行追加在末尾（最旧）"
        assert sum(1 for call in recent if call.fp == head) == 1, "不重复读"

        # ③ 旁路的参照仍是链尖：洪水里最后一条旁路照样按 A 归因。
        assert last_aside is not None
        assert last_aside.verdict == "hit", last_aside
        assert last_aside.expected == 1000, (
            f"参照必须是链尖（prompt 1000），不是另一条旁路行: {last_aside}"
        )
        assert last_aside.diverged == ""

        # ④ 紧接着的主调用仍按 head 归因：命中、无伪分叉、不退化 cold。
        observation = ledger.record(
            base + parts("history:u9:user", "history:a9:assistant"),
            purpose="main",
            model="m",
            provider="p",
            prompt=1400,
            cached=1000,
        )
        assert observation is not None
        assert observation.verdict == "hit", observation
        assert observation.expected == 1000, observation
        assert observation.diverged == "", "没有对照侧缺失，也不该点名分叉"
        assert ledger.report(limit=1)["forks"] == [], "不得伪造分叉行"

    def test_twin_aside_is_a_hit_not_a_fabricated_fork(self):
        """同一句话连问两次：第二次仍判 `hit`（参照 = 链尖，不是上一条旁路）。

        旁路叶子的段列表比链尖长；`_find_ref` 的 twin 回退会把**上一次旁路**选成参照
        （段数更大），于是「链尖是本次前缀」这件事被误读成"参照没延续"——凭空的
        `prefix_broken` 与 `tokens_lost`。参照必须收敛到链尖。
        """
        session_id = "aside-twin"
        ledger = CacheLedger(session_id)
        base = parts("system:base", "tools:Bash")
        ledger.record(
            base, purpose="main", model="m", provider="p", prompt=1000, cached=0
        )
        for attempt in range(2):
            observation = ledger.record(
                base + parts("history:q:user"),
                purpose=ledger_purpose(PURPOSE_BTW),
                model="m",
                provider="p",
                prompt=1200,
                cached=1000,
                advance_head=False,
            )
            assert observation is not None
            assert observation.verdict == "hit", (
                f"第 {attempt + 1} 次同问题旁路必须判 hit（链尖前缀确实延续）:"
                f" {observation}"
            )
            assert observation.expected == 1000, observation
            assert observation.diverged == ""
        assert ledger.report()["forks"] == [], "同问题连问两次不是分叉"


# ─────────────────────────────────────────────────────────────────────────────
# 6. channel：并发登记、取消语义、事件序
# ─────────────────────────────────────────────────────────────────────────────


class _HangingProvider(ModelProvider):
    """发出 started 后挂住（取消测试的素材）。"""

    name = "hang"

    def __init__(self) -> None:
        super().__init__()
        self.entered = asyncio.Event()

    async def _generate(
        self,
        messages: list[Message],
        model: str,
        tools: list[Tool] | None = None,
        stream: bool = False,
        accumulator: Any = None,
        options: RequestOptions | None = None,
    ) -> AsyncIterator[LLMResponse]:
        self.entered.set()
        await asyncio.sleep(60)
        yield LLMResponse(content_blocks=[])


def make_channel(
    tmp_path: Path, provider: ModelProvider, *, session_id: str = "aside-channel"
) -> tuple[AsideChannel, ContextManager]:
    cm = make_cm(tmp_path, session_id=session_id)
    cm.add_messages([USER, ASSISTANT])
    channel = AsideChannel(
        session_id=cm.id,
        context_manager=cm,
        sink=AgentEventSink(session_id=cm.id, append_event=cm.append_event),
        model=lambda: "m",
        provider_name=lambda: provider.name,
        provider=lambda _name: provider,
        options=lambda: RequestOptions(cache_probe=CacheProbe()),
        stream=lambda: True,
        closing=lambda: False,
    )
    return channel, cm


def _metric_sample(series: str) -> float:
    return next(
        float(line.rsplit(" ", 1)[1])
        for line in registry.render().splitlines()
        if line.startswith(f"{series} ")
    )


class TestChannel:
    @pytest.mark.asyncio
    async def test_events_are_scoped_to_the_aside_id(self, tmp_path: Path):
        provider = _StubProvider(_answer("42"))
        channel, cm = make_channel(tmp_path, provider)
        received: list[Any] = []
        event_bus.subscribe(received.append)
        try:
            result = await channel.run(btw_spec("answer?"), "aside-1")
            assert result.content == "42"
            assert [type(e).__name__ for e in received] == [
                "AsideStartedEvent",
                "AsideDeltaEvent",
                "AsideDoneEvent",
            ]
            assert {e.request_id for e in received} == {"aside-1"}
            assert {e.session_id for e in received} == {cm.id}
            # 会话还没有主调用 → 没有可借的前缀 → 不记账（head 语义），归因缺席。
            assert result.cache is None
            assert cm.get_context_window() == [USER, ASSISTANT], "零痕迹"
        finally:
            reset_event_bus()

    @pytest.mark.asyncio
    async def test_other_purpose_uses_bounded_metric_labels(self, tmp_path: Path):
        channel, _ = make_channel(tmp_path, _StubProvider(_answer("42")))
        spec = AsideSpec(
            purpose="prediction", tail=Message(role="user", content="Next?")
        )
        started = 'wing_aside_started_total{purpose="other"}'
        finished = 'wing_aside_finished_total{purpose="other",outcome="success"}'
        before = [_metric_sample(series) for series in (started, finished)]
        result = await channel.run(spec)
        assert result.purpose == "prediction"
        assert [
            _metric_sample(series) - old
            for series, old in zip((started, finished), before, strict=True)
        ] == [1, 1]
        assert 'purpose="prediction"' not in registry.render()

    @pytest.mark.asyncio
    async def test_aside_is_attributed_in_the_ledger_after_a_main_call(
        self, tmp_path: Path
    ):
        """有线可借时，旁路记一行 `aside:btw` 并把归因填回结果（head 不动）。"""
        session_id = "aside-attributed"
        provider = _StubProvider(
            _answer("42", LLMUsage(prompt_tokens=1200, cached_tokens=1000))
        )
        channel, cm = make_channel(tmp_path, provider, session_id=session_id)
        # 先造一次主调用：它的段列表正是旁路请求的前缀（CM 分段 + wire 封口段）。
        main_segments = [
            *cm.snapshot(RequestOptions(cache_probe=CacheProbe())).cache_parts,
            CachePart.text("system:wire", "w"),
        ]
        assert (
            CacheLedger(session_id).record(
                main_segments,
                purpose="main",
                model="m",
                provider="p",
                prompt=1000,
                cached=0,
            )
            is not None
        )
        head_before = head_of(session_id)

        result = await channel.run(btw_spec("answer?"), "aside-1")

        assert result.cache is not None
        assert result.cache.expected == 1000, "理论水位 = 参照主调用的 prompt（下界）"
        assert result.cache.verdict == "hit"
        assert recorded_purposes(session_id) == ["aside:btw", "main"]
        assert head_of(session_id) == head_before, "旁路是叶子：head 必须不前进"

    @pytest.mark.asyncio
    async def test_two_asides_run_concurrently_without_crosstalk(self, tmp_path: Path):
        """机制不设并发上限：两个旁路同时在飞、各自完成，事件按 id 不串台。"""
        provider = _StubProvider(_answer("a"), _answer("b"))
        channel, _ = make_channel(tmp_path, provider)
        received: list[Any] = []
        event_bus.subscribe(received.append)
        try:
            first, second = await asyncio.gather(
                channel.run(btw_spec("q1"), "aside-1"),
                channel.run(btw_spec("q2"), "aside-2"),
            )
            assert {first.content, second.content} == {"a", "b"}
            by_id: dict[str, set[str]] = {}
            for event in received:
                by_id.setdefault(event.request_id, set()).add(type(event).__name__)
            assert by_id == {
                "aside-1": {"AsideStartedEvent", "AsideDeltaEvent", "AsideDoneEvent"},
                "aside-2": {"AsideStartedEvent", "AsideDeltaEvent", "AsideDoneEvent"},
            }
            assert channel.running is False
        finally:
            reset_event_bus()

    @pytest.mark.asyncio
    async def test_cancel_all_turns_the_waiter_into_aside_interrupted(
        self, tmp_path: Path
    ):
        provider = _HangingProvider()
        channel, cm = make_channel(tmp_path, provider, session_id="aside-cancel")
        received: list[Any] = []
        event_bus.subscribe(received.append)
        try:
            waiter = asyncio.create_task(channel.run(btw_spec("slow?"), "aside-9"))
            await provider.entered.wait()
            assert channel.running is True

            await channel.cancel_all()

            with pytest.raises(AsideInterrupted):
                await waiter
            assert channel.running is False
            names = [type(e).__name__ for e in received]
            assert names == ["AsideStartedEvent", "AsideFailedEvent"]
            assert received[-1].message == "interrupted"
            assert cm.get_context_window() == [USER, ASSISTANT], "取消同样零痕迹"
        finally:
            reset_event_bus()

    @pytest.mark.asyncio
    async def test_cancel_all_joins_existing_background_cleanup(
        self, tmp_path, monkeypatch
    ):
        provider = _HangingProvider()
        channel, _ = make_channel(tmp_path, provider)
        finish = asyncio.Event()
        original = channel._cancel_with_retries

        async def cancel_with_retries(candidates, *, skip_background=False):
            await original(candidates, skip_background=skip_background)
            if not skip_background:
                await finish.wait()

        monkeypatch.setattr(channel, "_cancel_with_retries", cancel_with_retries)
        generation = channel.start(btw_spec("slow?"), "slow")
        await provider.entered.wait()
        cleanup = channel.cancel_in_background(generation)
        stop = asyncio.create_task(channel.cancel_all())
        try:
            await asyncio.wait((generation,))
            assert generation.cancelled()
            assert not cleanup.done()
            assert not stop.done()
        finally:
            finish.set()
            await asyncio.wait_for(stop, timeout=1)
        assert cleanup.done()
        assert not channel.running
        assert not channel._cancellations

    @pytest.mark.asyncio
    async def test_background_cleanup_failure_is_logged_and_released(
        self, tmp_path, monkeypatch, wing_records
    ):
        provider = _HangingProvider()
        channel, _ = make_channel(tmp_path, provider)
        error = RuntimeError("synthetic cleanup failure")

        async def fail(_candidates):
            raise error

        generation = channel.start(btw_spec("slow?"), "slow")
        try:
            await provider.entered.wait()
            monkeypatch.setattr(channel, "_cancel_with_retries", fail)
            cleanup = channel.cancel_in_background(generation)
            await asyncio.wait((cleanup,), timeout=1)
            assert not channel._cancellations
            (record,) = [
                record
                for record in wing_records
                if "cancellation cleanup failed" in record.getMessage()
            ]
            assert record.exc_info is not None and record.exc_info[1] is error
        finally:
            generation.cancel()
            await asyncio.gather(generation, return_exceptions=True)

    @pytest.mark.asyncio
    async def test_failure_emits_aside_failed_and_reraises(self, tmp_path: Path):
        provider = _StubProvider([LLMResponse(content_blocks=[])])
        channel, _ = make_channel(tmp_path, provider, session_id="aside-fail")
        received: list[Any] = []
        event_bus.subscribe(received.append)
        try:
            with pytest.raises(AsideEmpty):
                await channel.run(btw_spec("why?"), "aside-x")
            assert [type(e).__name__ for e in received] == [
                "AsideStartedEvent",
                "AsideFailedEvent",
            ]
            assert received[-1].purpose == PURPOSE_BTW
            assert "no text" in received[-1].message
        finally:
            reset_event_bus()

    @pytest.mark.asyncio
    async def test_cancel_during_the_ledger_write_keeps_the_answer(
        self, tmp_path: Path
    ):
        """取消落在「模型调用完成 → 账本写完」之间：仍恰好一条终局事件（aside_done）。

        答案已经在手里，账本写不完只该少一行诊断账——若让取消穿出去，事件面会停在
        `aside_started` + 若干 `aside_delta`（一条永不终结的侧问卡片）。
        """
        provider = _StubProvider(_answer("42"))
        channel, _ = make_channel(tmp_path, provider, session_id="aside-ledger-cancel")
        entered = asyncio.Event()
        success = 'wing_aside_finished_total{purpose="btw",outcome="success"}'
        cancelled = 'wing_aside_finished_total{purpose="btw",outcome="cancelled"}'
        success_before = _metric_sample(success)
        cancelled_before = _metric_sample(cancelled)

        async def _stuck(result: AsideResult, purpose: str, probe: Any):
            entered.set()
            await asyncio.sleep(60)
            return None

        # 卡在账本写入（线程池等待的位置）：取消落在这里。
        channel._record_cache_call = _stuck
        received: list[Any] = []
        event_bus.subscribe(received.append)
        try:
            waiter = asyncio.create_task(channel.run(btw_spec("q"), "aside-lc"))
            await asyncio.wait_for(entered.wait(), timeout=5)
            await channel.cancel_all()

            result = await waiter
            assert result.content == "42", "答案不该因为账本写入被取消而消失"
            assert result.cache is None
            assert [type(e).__name__ for e in received] == [
                "AsideStartedEvent",
                "AsideDeltaEvent",
                "AsideDoneEvent",
            ], "恰好一条终局事件（且是 done，不是 failed）"
            assert channel.running is False
            assert _metric_sample(success) == success_before + 1
            assert _metric_sample(cancelled) == cancelled_before
        finally:
            reset_event_bus()

    @pytest.mark.asyncio
    async def test_duplicate_request_id_in_flight_is_rejected(self, tmp_path: Path):
        """同一个 aside id 不能代表两条在飞请求（覆盖登记会让前一条脱离取消面）。"""
        from wing.common.utils import InvalidInputError

        provider = _HangingProvider()
        channel, _ = make_channel(tmp_path, provider, session_id="aside-dup")
        first = asyncio.create_task(channel.run(btw_spec("q1"), "aside-same"))
        await provider.entered.wait()
        with pytest.raises(InvalidInputError, match="already in flight"):
            await channel.run(btw_spec("q2"), "aside-same")
        await channel.cancel_all()
        with pytest.raises(AsideInterrupted):
            await first

    @pytest.mark.asyncio
    async def test_closing_session_refuses_new_asides(self, tmp_path: Path):
        from wing.agent import SessionBusyError

        channel, _ = make_channel(tmp_path, _StubProvider(_answer("x")))
        channel._closing = lambda: True  # noqa: SLF001
        with pytest.raises(SessionBusyError):
            await channel.run(btw_spec("q"), "aside-z")


# ─────────────────────────────────────────────────────────────────────────────
# 7. agent 接线：aside_running 钉住逐出
# ─────────────────────────────────────────────────────────────────────────────


class TestAgentWiring:
    @pytest.mark.asyncio
    async def test_agent_exposes_aside_surface(self, tmp_path: Path, install_provider):
        """agent 的公共面：`aside()` + `aside_running`（逐出钉住条件读它）。"""
        from wing.agent import WingAgent

        install_provider(_StubProvider(_answer("42")))
        cm = make_cm(tmp_path, session_id="aside-agent")
        cm.add_messages([USER, ASSISTANT])
        agent = WingAgent(
            model="m",
            provider_name="stub",
            context_manager=cm,
            stream=True,
        )
        try:
            assert agent.aside_running is False
            result = await agent.aside(btw_spec("answer?"), "aside-a")
            assert result.content == "42"
            assert agent.aside_running is False
            assert cm.get_context_window() == [USER, ASSISTANT], "零痕迹"
        finally:
            agent._worker.cancel()  # noqa: SLF001
