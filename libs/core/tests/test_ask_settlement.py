"""Ask 事件的权威结算态（pending → settled 成对记录）。

每条 ask 轮次在链上留**两条**记录：``state="pending"``（提问的事实）与一条结算记录
（``answered`` / ``cancelled`` / ``expired`` / ``interrupted``，同 tool_call_id、同
questions，带权威 answer）。结算的唯一发射点是 ``WingAgent.ask_feedback``——所有 ask
的唯一漏斗，所以四条退出路径各恰好一条结算记录。

重放规则：结算态一律下发（它是事实）；``pending`` 仍按 ``pending_ask_ids`` 过滤
（只下发仍挂着的提问，`None` = 一条 pending 都不下发）。
"""

from __future__ import annotations

import asyncio
import json
from typing import Any

import pytest
from _support import sessions_root

from wing.agent import WingAgent
from wing.agent.tool_executor import _current_tool_call_id
from wing.event import (
    ASK_CANCEL_TOKEN,
    AskEvent,
    AskOption,
    AskQuestion,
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


def _chain_asks(agent: WingAgent) -> list[AskEvent]:
    """链上的全部 ask 记录（**重放过滤之前**的事实视图）。"""
    return [e for e in agent.context_manager._messages if isinstance(e, AskEvent)]


def _settled(agent: WingAgent) -> list[AskEvent]:
    """重放视图里的结算记录（``pending_ask_ids=None`` ⇒ 一条 pending 都不下发）。"""
    return [
        e
        for e in agent.context_manager.get_active_events(pending_ask_ids=None)
        if isinstance(e, AskEvent)
    ]


def _pending(agent: WingAgent) -> list[AskEvent]:
    """链上的 pending 记录（append-only 的"当时提问了"事实）。"""
    return [e for e in _chain_asks(agent) if e.state == "pending"]


class TestSettlementPaths:
    """四条退出路径各产出一条结算记录（且 questions 与 pending 记录一致）。"""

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
        # 配对：pending 记录还在（append-only，不被改写成结算记录）。
        assert len(_pending(agent)) == 1
        assert agent.pending_ask_ids() == set()

        await agent.shutdown()
        del session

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
        assert len(_pending(agent)) == 2, "每轮各一条 pending"

        await agent.shutdown()


class TestReplayRule:
    """重放规则：settled 一律下发；pending 按 waiter；None = 不下发 pending。"""

    @pytest.mark.asyncio
    async def test_settled_dispatched_pending_filtered(self, runtime):
        session, agent = _session(runtime)
        cm = agent.context_manager

        agent.emit(AskEvent(tool_call_id="ask-old", questions=_QUESTIONS))
        agent.emit(
            AskEvent(
                tool_call_id="ask-old",
                questions=_QUESTIONS,
                state="answered",
                answer="Proceed: y",
            )
        )
        # 还有一个仍在等的 ask（真的注册 waiter）。
        agent.emit(AskEvent(tool_call_id="ask-live", questions=_QUESTIONS))
        agent._inbox.register_waiter("ask-live")

        ids = [
            e.tool_call_id for e in cm.get_active_events(pending_ask_ids={"ask-live"})
        ]
        assert ids == ["ask-old", "ask-live"]
        assert [
            e.state for e in cm.get_active_events(pending_ask_ids={"ask-live"})
        ] == ["answered", "pending"], (
            "已结算 ask 的 pending 记录仍被 waiter 过滤掉（只留结算记录），"
            "仍在挂的 ask 下发 pending"
        )

        # None（调用方没给待答集合）：settled 仍下发，pending 一条都不发。
        only_settled = cm.get_active_events(pending_ask_ids=None)
        assert [e.state for e in only_settled if isinstance(e, AskEvent)] == [
            "answered"
        ]

        # 空集合 = 没有在挂的 ask：同样只剩结算记录。
        assert [e.state for e in cm.get_active_events(pending_ask_ids=set())] == [
            "answered"
        ]

        await agent.shutdown()
        del session

    @pytest.mark.asyncio
    async def test_reask_only_the_latest_pending_record_is_dispatched(self, runtime):
        """Bash 重问复用同一个 tool_call_id：只有最后一笔 pending 下发。

        waiter 集合只有键（不看轮次），链上却是 `pending → answered → pending`。不
        做这一层归并，前端会把上一轮那条**已被结算取代**的 pending 当成还在挂的
        提问，注册出一个答完的幽灵面板（键盘归旧轮，答复发给下一轮）。
        """
        _, agent = _session(runtime)
        cm = agent.context_manager

        agent.emit(AskEvent(tool_call_id="ask-reask", questions=_QUESTIONS))
        agent.emit(
            AskEvent(
                tool_call_id="ask-reask",
                questions=_QUESTIONS,
                state="answered",
                answer="Proceed: ?",
            )
        )
        agent.emit(AskEvent(tool_call_id="ask-reask", questions=_QUESTIONS))
        agent._inbox.register_waiter("ask-reask")

        dispatched = cm.get_active_events(pending_ask_ids={"ask-reask"})
        assert [(e.tool_call_id, e.state) for e in dispatched] == [
            ("ask-reask", "answered"),
            ("ask-reask", "pending"),
        ], "上一轮的 pending 已被同 id 的后续记录取代"

        # 最后一轮的 pending 结算之后，一条 pending 都不剩。
        agent._inbox.unregister_waiter("ask-reask")
        agent.emit(
            AskEvent(
                tool_call_id="ask-reask",
                questions=_QUESTIONS,
                state="answered",
                answer="Proceed: y",
            )
        )
        assert [e.state for e in cm.get_active_events(pending_ask_ids=set())] == [
            "answered",
            "answered",
        ]

        await agent.shutdown()

    @pytest.mark.asyncio
    async def test_crash_residue_pending_is_invisible(self, runtime):
        """只有 pending 记录、没有结算（进程被杀）：不下发（已知边界）。"""
        _, agent = _session(runtime)

        agent.emit(AskEvent(tool_call_id="ask-crashed", questions=_QUESTIONS))

        assert agent.context_manager.get_active_events(pending_ask_ids=set()) == []
        assert agent.context_manager.get_active_events(pending_ask_ids=None) == []

        await agent.shutdown()


class TestRecordsWrittenBeforeStateExisted:
    """改动前写下的 ask 记录（没有 ``state`` 键）必须仍然读得回来。

    ``state`` 在**落盘模型**上带缺省值 ``"pending"``，这不是给线上帧留的兼容口
    （线上帧由 Rust 侧严格执行「必填」）。原因在加载路径：链载入逐条容错，校验失败
    的记录被**跳过**，而它后面的记录 ``parent_uuid`` 仍指向它 —— ``trace_chain``
    在那里断掉，整段前缀（含更早的用户 / assistant 消息）从活跃链上消失，后续的
    工具消息则成了没有调用的孤儿。所以「让 state 必填」不是"拒绝不支持的版本"，
    而是静默毁掉旧会话。
    """

    @pytest.mark.asyncio
    async def test_a_record_without_state_loads_and_keeps_the_chain_intact(
        self, tmp_path
    ):
        runtime = WingRuntime()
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
        agent.emit(AskEvent(tool_call_id="call_ask", questions=_QUESTIONS))
        agent.emit(
            AskEvent(
                tool_call_id="call_ask",
                questions=_QUESTIONS,
                state="answered",
                answer="Proceed: y",
            )
        )
        cm.add_message(Message(role="tool", tool_call_id="call_ask", content="y"))
        cm.add_message(
            Message(role="assistant", content_blocks=[TextBlock(text="done")])
        )
        await agent.shutdown()

        # 改写成"改动前"的形态：ask 记录没有 state / answer 键。
        history = sessions_root() / sid / "history.jsonl"
        records = [
            json.loads(line)
            for line in history.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        asks = 0
        for record in records:
            if record.get("type") == "ask":
                asks += 1
                record.pop("state", None)
                record.pop("answer", None)
        assert asks == 2, records
        history.write_text(
            "\n".join(json.dumps(r, ensure_ascii=False) for r in records) + "\n",
            encoding="utf-8",
        )

        # 重新加载：链必须连通，前缀一条都不许丢。
        reloaded = WingRuntime()
        loaded = reloaded.resume_session(sid)
        loaded_cm = loaded.agent.context_manager
        assert [m.role for m in loaded_cm.get_context_window()] == [
            "user",
            "assistant",
            "tool",
            "assistant",
        ], [(m.role, m.content) for m in loaded_cm.get_context_window()]
        assert [m.content for m in loaded_cm.get_context_window()][0] == "hi"
        # 那条 ask 记录读回来仍是 pending（缺键 = 缺省），且因为按 waiter 过滤、
        # 现在没有 waiter，它不进重放视图。
        loaded_asks = [e for e in loaded_cm._messages if isinstance(e, AskEvent)]
        assert [e.state for e in loaded_asks] == ["pending", "pending"]
        assert loaded_cm.get_active_events(pending_ask_ids=set()) == []
        await loaded.agent.shutdown()


class TestEventShape:
    """新字段的缺省值与 wire 形态。"""

    def test_defaults_are_pending_without_an_answer(self):
        event = AskEvent(questions=_QUESTIONS)
        assert event.state == "pending"
        assert event.answer is None

    @pytest.mark.parametrize(
        "state", ["pending", "answered", "cancelled", "expired", "interrupted"]
    )
    def test_state_roundtrips_through_the_wire(self, state):
        event = AskEvent(
            tool_call_id="tc-1",
            questions=_QUESTIONS,
            state=state,  # type: ignore[arg-type]
            answer="Proceed: y" if state == "answered" else None,
        )
        dumped = wire_dump(event)
        assert dumped["state"] == state, "state 永不被 null 剥离"
        if state == "answered":
            assert dumped["answer"] == "Proceed: y"
        else:
            assert "answer" not in dumped, "answer=None 与其它 null 字段同样被剥掉"
        back = AskEvent.model_validate(dumped)
        assert back.state == state
        assert back.answer == event.answer

    @pytest.mark.asyncio
    async def test_settlement_is_a_new_record_with_the_pending_payload(self, runtime):
        """结算记录自带 questions，且是**新记录**（自己的 uuid / 时刻）。

        「两条记录除 state/answer 外一模一样」是这份设计的中枢：前端只凭结算那条
        就能渲染。用逐字段构造而不是 `model_copy`，正是为了让链拓扑与 `created_at`
        属于新记录——同一 uuid 进链两次会把拓扑弄坏。
        """
        _, agent = _session(runtime)
        task = asyncio.create_task(_ask(agent, "tc-pair"))
        await asyncio.sleep(0.01)
        await agent.post("Proceed: y", tool_call_id="tc-pair")
        await asyncio.wait_for(task, timeout=2.0)

        pending, settled = _chain_asks(agent)
        assert (pending.state, settled.state) == ("pending", "answered")
        # 载荷一致（自包含的素材）。
        assert settled.questions == pending.questions
        assert settled.tool_call_id == pending.tool_call_id == "tc-pair"
        # 身份与时刻是各自的（不是同一条记录被改写）。
        assert settled.uuid and pending.uuid and settled.uuid != pending.uuid
        assert settled.created_at >= pending.created_at
        assert settled.answer == "Proceed: y"

        await agent.shutdown()
