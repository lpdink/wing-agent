"""Ask 的结算记录（``ask`` → ``ask_settled`` 成对）。

每条 ask 轮次在链上留**两条不同类型的记录**：``ask``（提问的事实，waiter 挂着）与
``ask_settled``（``answered`` / ``cancelled`` / ``expired`` / ``interrupted``，同
tool_call_id、同 questions，带权威 answer）。结算的唯一发射点是
``WingAgent.ask_feedback``——所有 ask 的唯一漏斗，所以四条退出路径各恰好一条结算。

重放规则：``ask_settled`` 一律下发（它是事实）；``ask`` 仍按 ``pending_ask_ids``
过滤（只下发仍挂着的提问，`None` = 一条都不下发）。
"""

from __future__ import annotations

import asyncio
import json
from typing import Any

import pytest
from _support import sessions_root

from wing.agent import WingAgent
from wing.agent.tool_executor import _current_tool_call_id
from wing.db import get_database
from wing.event import (
    ASK_CANCEL_TOKEN,
    AskEvent,
    AskOption,
    AskQuestion,
    AskSettledEvent,
    wire_dump,
)
from wing.runtime import WingRuntime
from wing.schema import Message, TextBlock, ToolUseBlock

pytestmark = pytest.mark.usefixtures("cleanup_event_bus")

#: 提问载荷（线上形状的唯一声明在 ``event.react.AskQuestion``）。
_QUESTION = AskQuestion(
    id="q1",
    header="Proceed",
    question="proceed?",
    options=[AskOption(label="y"), AskOption(label="n")],
).model_dump(by_alias=True, exclude_none=True)
_QUESTIONS = [_QUESTION]


@pytest.fixture
def runtime() -> WingRuntime:
    return WingRuntime()


def _session(runtime: WingRuntime) -> tuple[Any, WingAgent]:
    session = runtime.create_session()
    # 停掉 worker：本文件只验证 ask 的结算路径，不让 worker 消费 inbox 里的输入
    # （那会触发一次真的 LLM 调用）。
    session.agent._worker.cancel()
    return session, session.agent


async def _ask(agent: WingAgent, tc_id: str, timeout: float = 5.0) -> str:
    """模拟工具等待反馈：设置工具调用 context（如同 exec_tool_calls）。"""
    token = _current_tool_call_id.set(tc_id)
    try:
        return await agent.ask_feedback(AskEvent(questions=_QUESTIONS), timeout=timeout)
    finally:
        _current_tool_call_id.reset(token)


def _chain_records(agent: WingAgent) -> tuple[list[AskEvent], list[AskSettledEvent]]:
    """链上的两类记录（**重放过滤之前**的事实视图），各按链序。"""
    asks: list[AskEvent] = []
    settled: list[AskSettledEvent] = []
    for node in agent.context_manager._messages:
        if isinstance(node, AskEvent):
            asks.append(node)
        elif isinstance(node, AskSettledEvent):
            settled.append(node)
    return asks, settled


def _settled(agent: WingAgent) -> list[AskSettledEvent]:
    """重放视图里的结算记录（``pending_ask_ids=None`` ⇒ 一条 ask 都不下发）。"""
    return [
        e
        for e in agent.context_manager.get_active_events(pending_ask_ids=None)
        if isinstance(e, AskSettledEvent)
    ]


def _pending(agent: WingAgent) -> list[AskEvent]:
    """链上的 ``ask`` 记录（append-only 的"当时提问了"事实）。"""
    return _chain_records(agent)[0]


class TestSettlementPaths:
    """四条退出路径各产出一条结算记录（且 questions 与 ask 记录一致）。"""

    @pytest.mark.asyncio
    async def test_answered_settles_with_the_verbatim_answer(self, runtime):
        session, agent = _session(runtime)

        task = asyncio.create_task(_ask(agent, "tc-1"))
        await asyncio.sleep(0.01)
        assert agent.pending_ask_ids() == {"tc-1"}
        await agent.post("Proceed: y", tool_call_id="tc-1")
        assert await asyncio.wait_for(task, timeout=2.0) == "Proceed: y"

        (settled,) = _settled(agent)
        assert settled.state == "answered"
        assert settled.answer == "Proceed: y"
        assert settled.tool_call_id == "tc-1"
        assert settled.questions == _QUESTIONS
        # 配对：ask 记录还在（append-only，不被改写成结算记录）。
        assert len(_pending(agent)) == 1
        assert agent.pending_ask_ids() == set()

        await agent.shutdown()
        del session

    @pytest.mark.asyncio
    @pytest.mark.parametrize("origin", [None, "answering-agent"])
    async def test_runtime_audits_a_directed_reply_once(self, runtime, origin):
        session, agent = _session(runtime)
        task = asyncio.create_task(_ask(agent, "tc-audit"))
        try:
            await asyncio.sleep(0)
            assert agent.pending_ask_ids() == {"tc-audit"}
            await runtime.post(
                "Proceed: y",
                session_id=session.session_id,
                tool_call_id="tc-audit",
                origin_session_id=origin,
            )
            with pytest.raises(ValueError, match="no active feedback waiter"):
                await runtime.post(
                    "duplicate", session_id=session.session_id, tool_call_id="tc-audit"
                )
            assert await asyncio.wait_for(task, timeout=2.0) == "Proceed: y"

            rows = get_database().query(
                "SELECT session_id, origin_session_id, sender_kind, tool_call_id "
                "FROM audit_user_message WHERE session_id = ?",
                (session.session_id,),
            )
            expected_sender = "agent" if origin else "user"
            assert [tuple(row) for row in rows] == [
                (session.session_id, origin, expected_sender, "tc-audit")
            ]
            assert session.usage.user_messages == session.usage.human_messages == 0
        finally:
            await agent.shutdown()

    @pytest.mark.asyncio
    async def test_cancelled_settles_without_the_sentinel(self, runtime):
        _, agent = _session(runtime)

        task = asyncio.create_task(_ask(agent, "tc-cancel"))
        await asyncio.sleep(0.01)
        await agent.post(ASK_CANCEL_TOKEN, tool_call_id="tc-cancel")
        assert await asyncio.wait_for(task, timeout=2.0) == ASK_CANCEL_TOKEN

        (settled,) = _settled(agent)
        assert settled.state == "cancelled"
        assert settled.answer is None, "取消哨兵不外泄进链"
        assert settled.questions == _QUESTIONS

        await agent.shutdown()

    @pytest.mark.asyncio
    async def test_expired_settles_then_reraises_the_timeout(self, runtime):
        _, agent = _session(runtime)

        with pytest.raises(asyncio.TimeoutError):
            await _ask(agent, "tc-expired", timeout=0.01)

        (settled,) = _settled(agent)
        assert settled.state == "expired"
        assert settled.answer is None
        assert settled.tool_call_id == "tc-expired"
        assert len(_pending(agent)) == 1

        await agent.shutdown()

    @pytest.mark.asyncio
    async def test_cancelled_waiter_settles_as_interrupted(self, runtime):
        """`cancel_all_waiters`（interrupt 的入口动作）→ 结算为 interrupted。"""
        _, agent = _session(runtime)

        task = asyncio.create_task(_ask(agent, "tc-int"))
        await asyncio.sleep(0.01)
        agent._inbox.cancel_all_waiters()
        with pytest.raises(asyncio.CancelledError):
            await asyncio.wait_for(task, timeout=2.0)

        (settled,) = _settled(agent)
        assert settled.state == "interrupted"
        assert settled.answer is None
        assert settled.tool_call_id == "tc-int"

        await agent.shutdown()

    @pytest.mark.asyncio
    async def test_task_cancel_settles_as_interrupted(self, runtime):
        """整条 ask 任务被取消（worker 收口）同样是 interrupted。"""
        _, agent = _session(runtime)

        task = asyncio.create_task(_ask(agent, "tc-task-cancel"))
        await asyncio.sleep(0.01)
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await asyncio.wait_for(task, timeout=2.0)

        (settled,) = _settled(agent)
        assert settled.state == "interrupted"

        await agent.shutdown()

    @pytest.mark.asyncio
    async def test_unexpected_exception_settles_as_interrupted_and_is_logged(
        self, runtime, wing_warnings: list[str]
    ):
        """非取消、非超时的异常：结算按 interrupted 记账，但原始异常必须留痕。

        ask 这一层是四条退出路径的唯一收口——一个内部 bug 若在这里静默变成
        "interrupted"，就彻底隐身了（栈在这里还完整）。
        """
        _, agent = _session(runtime)

        task = asyncio.create_task(_ask(agent, "tc-boom"))
        await asyncio.sleep(0.01)
        agent._inbox.require_feedback_waiter("tc-boom").set_exception(
            RuntimeError("tool blew up")
        )
        with pytest.raises(RuntimeError):
            await asyncio.wait_for(task, timeout=2.0)

        (settled,) = _settled(agent)
        assert settled.state == "interrupted"
        assert settled.answer is None
        assert any(
            "unexpected RuntimeError" in message and "tc-boom" in message
            for message in wing_warnings
        ), wing_warnings

        await agent.shutdown()

    @pytest.mark.asyncio
    async def test_interrupt_is_not_logged_as_an_error(
        self, runtime, wing_warnings: list[str]
    ):
        """取消是正常收场：只留一条 INFO，不往 WARNING/ERROR 上报警。"""
        _, agent = _session(runtime)

        task = asyncio.create_task(_ask(agent, "tc-quiet"))
        await asyncio.sleep(0.01)
        agent._inbox.cancel_all_waiters()
        with pytest.raises(asyncio.CancelledError):
            await asyncio.wait_for(task, timeout=2.0)

        assert [_settled(agent)[0].state] == ["interrupted"]
        assert not [m for m in wing_warnings if "ask_feedback" in m], wing_warnings

        await agent.shutdown()

    @pytest.mark.asyncio
    async def test_reask_pairs_one_settlement_per_round(self, runtime):
        """Bash 确认的重问复用同一个 tool_call_id：两轮 = 两条结算记录。"""
        _, agent = _session(runtime)

        for answer in ("Proceed: ?", "Proceed: y"):
            task = asyncio.create_task(_ask(agent, "tc-reask"))
            await asyncio.sleep(0.01)
            await agent.post(answer, tool_call_id="tc-reask")
            assert await asyncio.wait_for(task, timeout=2.0) == answer

        settled = _settled(agent)
        assert [e.state for e in settled] == ["answered", "answered"]
        assert [e.answer for e in settled] == ["Proceed: ?", "Proceed: y"]
        asks, _ = _chain_records(agent)
        assert len(asks) == 2, "每轮各一条 ask 记录"
        # 链序：ask → ask_settled → ask → ask_settled
        assert [
            type(node).__name__
            for node in agent.context_manager._messages
            if isinstance(node, (AskEvent, AskSettledEvent))
        ] == ["AskEvent", "AskSettledEvent", "AskEvent", "AskSettledEvent"]

        await agent.shutdown()


class TestReplayRule:
    """重放规则：结算一律下发；``ask`` 按 waiter 且只认该 id 的最后一笔。"""

    @pytest.mark.asyncio
    async def test_settled_dispatched_pending_filtered(self, runtime):
        session, agent = _session(runtime)
        cm = agent.context_manager

        agent.emit(AskEvent(tool_call_id="ask-old", questions=_QUESTIONS))
        agent.emit(
            AskSettledEvent(
                tool_call_id="ask-old",
                questions=_QUESTIONS,
                state="answered",
                answer="Proceed: y",
            )
        )
        # 还有一个仍在等的 ask（真的注册 waiter）。
        agent.emit(AskEvent(tool_call_id="ask-live", questions=_QUESTIONS))
        agent._inbox.register_waiter("ask-live")

        dispatched = cm.get_active_events(pending_ask_ids={"ask-live"})
        assert [(type(e).__name__, e.tool_call_id) for e in dispatched] == [
            ("AskSettledEvent", "ask-old"),
            ("AskEvent", "ask-live"),
        ], "已结算那轮的 ask 记录仍被 waiter 过滤掉，只留结算记录"

        # None（调用方没给待答集合）：结算仍下发，ask 一条都不发。
        only_settled = cm.get_active_events(pending_ask_ids=None)
        assert [(type(e).__name__, e.tool_call_id) for e in only_settled] == [
            ("AskSettledEvent", "ask-old")
        ]

        # 空集合 = 没有在挂的 ask：同样只剩结算记录。
        assert [
            type(e).__name__ for e in cm.get_active_events(pending_ask_ids=set())
        ] == ["AskSettledEvent"]

        await agent.shutdown()
        del session

    @pytest.mark.asyncio
    async def test_reask_only_the_latest_ask_record_is_dispatched(self, runtime):
        """Bash 重问复用同一个 tool_call_id：只有最后一笔 ``ask`` 下发。

        waiter 集合只有键（不看轮次），链上却是 `ask → ask_settled → ask`。不做这一
        层归并，前端会把上一轮那条**已被结算取代**的提问当成还在挂的，注册出一个答完
        的幽灵面板（键盘归旧轮，答复发给下一轮）。
        """
        _, agent = _session(runtime)
        cm = agent.context_manager

        agent.emit(AskEvent(tool_call_id="ask-reask", questions=_QUESTIONS))
        agent.emit(
            AskSettledEvent(
                tool_call_id="ask-reask",
                questions=_QUESTIONS,
                state="answered",
                answer="Proceed: ?",
            )
        )
        agent.emit(AskEvent(tool_call_id="ask-reask", questions=_QUESTIONS))
        agent._inbox.register_waiter("ask-reask")

        assert [
            type(e).__name__
            for e in cm.get_active_events(pending_ask_ids={"ask-reask"})
        ] == ["AskSettledEvent", "AskEvent"], "上一轮的 ask 已被同 id 的后续记录取代"

        # 最后一轮也结算之后，一条 ask 都不剩。
        agent._inbox.unregister_waiter("ask-reask")
        agent.emit(
            AskSettledEvent(
                tool_call_id="ask-reask",
                questions=_QUESTIONS,
                state="answered",
                answer="Proceed: y",
            )
        )
        assert [
            type(e).__name__ for e in cm.get_active_events(pending_ask_ids=set())
        ] == ["AskSettledEvent", "AskSettledEvent"]

        await agent.shutdown()

    @pytest.mark.asyncio
    async def test_crash_residue_pending_is_invisible(self, runtime):
        """只有 ``ask``、没有结算（进程被杀）：不下发（已知边界）。"""
        _, agent = _session(runtime)

        agent.emit(AskEvent(tool_call_id="ask-crashed", questions=_QUESTIONS))

        assert agent.context_manager.get_active_events(pending_ask_ids=set()) == []
        assert agent.context_manager.get_active_events(pending_ask_ids=None) == []

        await agent.shutdown()


class TestHistoryWrittenBeforeThisFeature:
    """改动前写下的历史（只有 ``ask``、没有 ``ask_settled``）照常加载。

    这是本次"结算用独立类型"的直接理由：``ask`` 的形状一个字节都没变，所以旧
    ``history.jsonl`` 不需要任何读侧分支——链完整、消息一条不少。
    """

    @pytest.mark.asyncio
    async def test_an_old_history_file_loads_with_the_chain_intact(
        self, isolated_runtime: WingRuntime
    ):
        # 独立 sessions 根（每测试一枚）：这里要直接改写 history.jsonl。
        runtime = isolated_runtime
        session = runtime.create_session()
        sid = session.session_id
        agent = session.agent
        agent._worker.cancel()
        cm = agent.context_manager
        cm.add_message(Message(role="user", content="hi"))
        cm.add_message(
            Message(
                role="assistant",
                content_blocks=[
                    ToolUseBlock(id="call_ask", name="AskUserQuestion", input={})
                ],
            )
        )
        # 只落 ask、不落结算：这就是改动前的历史形状（那时还没有第二条记录）。
        agent.emit(AskEvent(tool_call_id="call_ask", questions=_QUESTIONS))
        cm.add_message(Message(role="tool", tool_call_id="call_ask", content="y"))
        cm.add_message(
            Message(role="assistant", content_blocks=[TextBlock(text="done")])
        )
        await agent.shutdown()

        history = sessions_root() / sid / "history.jsonl"
        records = [
            json.loads(line)
            for line in history.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        assert not [r for r in records if r.get("type") == "ask_settled"], records
        assert [record for record in records if record.get("type") == "ask"], records

        # 重新加载：链连通，前缀一条都不丢。
        reloaded = WingRuntime()
        loaded = reloaded.resume_session(sid)
        loaded_cm = loaded.agent.context_manager
        window = loaded_cm.get_context_window()
        assert [m.role for m in window] == ["user", "assistant", "tool", "assistant"]
        assert window[0].content == "hi"
        asks, settled = _chain_records(loaded.agent)
        assert len(asks) == 1 and settled == []
        await loaded.agent.shutdown()


class TestEventShape:
    """两个类型的形状与 wire 形态。"""

    def test_ask_event_has_no_settlement_fields(self):
        """提问记录只有地址 + 问题：结算字段长在另一个类型上。"""
        event = AskEvent(tool_call_id="tc-1", questions=_QUESTIONS)
        dumped = wire_dump(event)
        assert set(dumped) == {
            "type",
            "tool_call_id",
            "questions",
            "created_at",
            "request_id",
        }
        assert dumped["type"] == "ask"
        # 类型上根本不存在这两个字段（不是"值为 None"）。
        assert "state" not in AskEvent.model_fields
        assert "answer" not in AskEvent.model_fields

    @pytest.mark.parametrize(
        "state", ["answered", "cancelled", "expired", "interrupted"]
    )
    def test_settlement_roundtrips_through_the_wire(self, state):
        event = AskSettledEvent(
            tool_call_id="tc-1",
            questions=_QUESTIONS,
            state=state,  # type: ignore[arg-type]
            answer="Proceed: y" if state == "answered" else None,
        )
        dumped = wire_dump(event)
        assert dumped["type"] == "ask_settled"
        assert dumped["state"] == state, "state 永不被 null 剥离"
        if state == "answered":
            assert dumped["answer"] == "Proceed: y"
        else:
            assert "answer" not in dumped, "answer=None 与其它 null 字段同样被剥掉"
        back = AskSettledEvent.model_validate(dumped)
        assert back.state == state
        assert back.answer == event.answer

    def test_state_is_required_and_pending_is_not_a_settlement(self):
        """`state` 必填，且 `pending` 不在词表里（没收场就是 AskEvent 本身）。"""
        with pytest.raises(ValueError):
            AskSettledEvent.model_validate(
                {"type": "ask_settled", "tool_call_id": "tc", "questions": _QUESTIONS}
            )
        with pytest.raises(ValueError):
            AskSettledEvent.model_validate(
                {
                    "type": "ask_settled",
                    "tool_call_id": "tc",
                    "questions": _QUESTIONS,
                    "state": "pending",
                }
            )

    @pytest.mark.asyncio
    async def test_settlement_carries_the_payload_of_its_ask_record(self, runtime):
        """结算记录自带 questions，且是**新记录**（自己的 uuid / 时刻）。

        「结算自包含」是这份设计的中枢：前端只凭它就能渲染问题与答案。
        """
        _, agent = _session(runtime)
        task = asyncio.create_task(_ask(agent, "tc-pair"))
        await asyncio.sleep(0.01)
        await agent.post("Proceed: y", tool_call_id="tc-pair")
        await asyncio.wait_for(task, timeout=2.0)

        asks, settled = _chain_records(agent)
        ask, pair = asks[0], settled[0]
        # 载荷一致（自包含的素材）。
        assert pair.questions == ask.questions
        assert pair.tool_call_id == ask.tool_call_id == "tc-pair"
        # 身份与时刻是各自的（不是同一条记录被改写）。
        assert pair.uuid and ask.uuid and pair.uuid != ask.uuid
        assert pair.created_at >= ask.created_at
        assert pair.answer == "Proceed: y"

        await agent.shutdown()
