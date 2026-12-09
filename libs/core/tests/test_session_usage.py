"""会话用量账本（SessionUsage / UsageTracker）——累计、落盘与跨会话延续。

锚点：
- 账本口径：事件驱动增量（与直播同源），回合收尾落盘，释放前 / 进程退出前
  的显式落盘点兜底；
- 续存：resume（同一 session id 重新水合）后基线来自盘上记录，继续累计；
- API：``/api/session/info`` 的投影携带全量账本。
"""

from __future__ import annotations

import pytest

from wing.event import (
    LLMCallMetricsEvent,
    ToolCallResultEvent,
    UserMessageAcceptedEvent,
)
from wing.event_bus import event_bus
from wing.gateway.projection import build_session_info
from wing.schema import LLMUsage, ToolCall
from wing.session.manager import SessionManager
from wing.session.usage import UsageTracker
from wing.store import FileSessionStore, SessionStore, SessionUsage
from _support import materialize

pytestmark = pytest.mark.usefixtures("cleanup_event_bus")


def _usage_of(store: SessionStore, session_id: str) -> SessionUsage | None:
    metadata = store.load_metadata(session_id)
    return metadata.usage if metadata is not None else None


def _override(**kwargs):
    from wing.session import AgentOverride

    return AgentOverride(**kwargs)


# ============================================================
# UsageTracker — 纯累计 / 节流 / 落盘
# ============================================================


class _Clock:
    def __init__(self) -> None:
        self.now = 0.0

    def __call__(self) -> float:
        return self.now


def test_tracker_accumulates_every_dimension():
    persisted: list[SessionUsage] = []
    tracker = UsageTracker(persist=persisted.append)

    tracker.record_user_message("user")
    tracker.record_llm_call(
        prompt_tokens=100, completion_tokens=20, cached_tokens=40, duration_ms=1200
    )
    tracker.record_tool_call(duration_ms=30)
    tracker.record_turn()

    usage = tracker.snapshot()
    assert usage.user_messages == 1
    assert usage.human_messages == 1
    assert usage.llm_calls == 1
    assert usage.prompt_tokens == 100
    assert usage.completion_tokens == 20
    assert usage.cached_tokens == 40
    assert usage.llm_time_ms == 1200
    assert usage.tool_calls == 1
    assert usage.tool_time_ms == 30
    assert usage.turns == 1
    assert persisted == []


def test_tracker_counts_only_explicit_user_inputs_as_human():
    tracker = UsageTracker(SessionUsage(user_messages=5), persist=lambda usage: None)

    for sender in ("user", "agent", "wake", "system", "compaction", "mixed", None):
        tracker.record_user_message(sender)

    usage = tracker.snapshot()
    assert (usage.user_messages, usage.human_messages) == (12, 1)


def test_tracker_seeds_from_the_recorded_baseline():
    tracker = UsageTracker(
        SessionUsage(prompt_tokens=7, llm_calls=1),
        persist=lambda usage: None,
    )
    tracker.record_llm_call(
        prompt_tokens=3, completion_tokens=1, cached_tokens=0, duration_ms=5
    )
    usage = tracker.snapshot()
    assert usage.prompt_tokens == 10
    assert usage.llm_calls == 2
    assert usage.completion_tokens == 1


def test_tracker_skips_synthesized_tool_results():
    """中断合成的结果（duration None）不是一次执行：不计数、不计时。"""
    tracker = UsageTracker(persist=lambda usage: None)
    tracker.record_tool_call(duration_ms=None)
    assert tracker.snapshot().tool_calls == 0
    assert tracker.snapshot().tool_time_ms == 0


def test_tracker_throttles_flushes_and_flush_is_idempotent():
    clock = _Clock()
    persisted: list[SessionUsage] = []
    tracker = UsageTracker(persist=persisted.append, flush_interval_s=10.0, clock=clock)

    tracker.record_user_message("user")  # 距上次落盘 0s：只标脏
    assert persisted == []
    tracker.flush()
    assert len(persisted) == 1

    tracker.record_user_message("user")
    tracker.flush()  # 显式落盘点：有脏就写，不等节流
    assert len(persisted) == 2
    assert persisted[-1].user_messages == 2

    tracker.flush()  # 无未落盘增量：no-op
    assert len(persisted) == 2

    clock.now = 10.0
    tracker.record_user_message("user")  # 节流到期：记完即落
    assert len(persisted) == 3
    assert persisted[-1].user_messages == 3


def test_tracker_keeps_dirty_on_persist_failure():
    clock = _Clock()
    calls: list[SessionUsage] = []

    def persist(usage: SessionUsage) -> None:
        calls.append(usage)
        if len(calls) == 1:
            raise OSError("disk full")

    tracker = UsageTracker(persist=persist, flush_interval_s=10.0, clock=clock)
    tracker.record_user_message("user")
    tracker.flush()  # 第一次失败：脏标记保留
    tracker.flush()  # 显式落盘点重试
    assert len(calls) == 2
    assert calls[-1].user_messages == 1


# ============================================================
# Session 接线 — 事件驱动记账 + 落盘 + 续存
# ============================================================


@pytest.fixture
def runtime():
    from wing.runtime import WingRuntime

    return WingRuntime()


@pytest.mark.asyncio
async def test_session_records_usage_from_live_events(runtime):
    session = materialize(runtime.create_session())
    sink = session.agent.sink
    tc = ToolCall(id="c1", name="Bash", arguments={})

    assert session.usage == SessionUsage()
    # 未产生任何用量前不落记录（无写噪声）。
    assert _usage_of(session.store, session.session_id) is None

    sink.user_message_accepted("hello", "r1", sender="user")
    sink.llm_metrics(
        LLMUsage(prompt_tokens=100, completion_tokens=20, cached_tokens=40),
        duration_ms=1200,
    )
    sink.tool_finished(tc, "ok", success=True, model="m", duration_ms=30)
    sink.tool_finished(tc, "interrupted", success=False, model="m")  # 合成结果

    usage = session.usage
    assert usage.user_messages == 1
    assert usage.human_messages == 1
    assert usage.llm_calls == 1
    assert usage.prompt_tokens == 100
    assert usage.completion_tokens == 20
    assert usage.cached_tokens == 40
    assert usage.llm_time_ms == 1200
    assert usage.tool_calls == 1
    assert usage.tool_time_ms == 30
    assert usage.turns == 0
    # 回合未收尾：不落盘（节流窗口内），盘上仍是旧值。
    assert _usage_of(session.store, session.session_id) is None

    sink.turn_result(subtype="success", num_turns=1, duration_ms=1500)

    assert session.usage.turns == 1
    # 回合收尾 = 落盘点：读数与盘上一致（API 与 metadata 同源）。
    recorded = _usage_of(session.store, session.session_id)
    assert recorded is not None
    assert recorded == session.usage


@pytest.mark.asyncio
async def test_usage_survives_resume_and_keeps_counting(runtime):
    session = materialize(runtime.create_session())
    sid = session.session_id
    session.agent.sink.llm_metrics(
        LLMUsage(prompt_tokens=10, completion_tokens=4, cached_tokens=2),
        duration_ms=50,
    )
    session.agent.sink.turn_result(subtype="success", num_turns=1, duration_ms=60)

    assert runtime.sm.evict(sid, reason="test")
    await runtime.sm.wait_teardowns()

    resumed = runtime.sm.resume_session(sid)
    assert resumed.usage.prompt_tokens == 10
    assert resumed.usage.llm_calls == 1

    resumed.agent.sink.llm_metrics(
        LLMUsage(prompt_tokens=5, completion_tokens=3, cached_tokens=1),
        duration_ms=25,
    )
    resumed.agent.sink.turn_result(subtype="success", num_turns=1, duration_ms=30)

    assert resumed.usage.prompt_tokens == 15
    assert resumed.usage.completion_tokens == 7
    assert resumed.usage.cached_tokens == 3
    assert resumed.usage.llm_time_ms == 75
    assert resumed.usage.llm_calls == 2
    assert resumed.usage.turns == 2


@pytest.mark.asyncio
async def test_aclose_flushes_mid_turn_accumulation(runtime):
    session = materialize(runtime.create_session())
    session.agent.sink.llm_metrics(
        LLMUsage(prompt_tokens=8, completion_tokens=2, cached_tokens=0),
        duration_ms=11,
    )
    assert _usage_of(session.store, session.session_id) is None

    await session.aclose()  # 释放前落盘

    recorded = _usage_of(session.store, session.session_id)
    assert recorded is not None and recorded.prompt_tokens == 8


@pytest.mark.asyncio
async def test_manager_flush_usage_covers_a_running_turn(runtime):
    """进程退出前的落盘点：回合未收尾的累计也不丢。"""
    session = materialize(runtime.create_session())
    session.agent.sink.user_message_accepted("hi", "r1")

    runtime.sm.flush_usage()

    recorded = _usage_of(session.store, session.session_id)
    assert recorded is not None and recorded.user_messages == 1


@pytest.mark.asyncio
async def test_events_of_other_sessions_are_ignored(runtime):
    first = materialize(runtime.create_session())
    second = materialize(runtime.create_session())

    event = LLMCallMetricsEvent(
        session_id=first.session_id,
        prompt_tokens=9,
        completion_tokens=1,
        cached_tokens=0,
        first_chunk_rt_ms=1.0,
        tokens_per_sec=1.0,
        duration_ms=10,
    )
    second.on_live_event(event)
    event_bus.emit(event)
    assert first.usage.prompt_tokens == 9
    assert second.usage == SessionUsage()


@pytest.mark.asyncio
async def test_session_info_projection_carries_usage(runtime):
    session = materialize(runtime.create_session())
    session.agent.sink.llm_metrics(
        LLMUsage(prompt_tokens=20, completion_tokens=5, cached_tokens=10),
        duration_ms=100,
    )
    session.agent.sink.tool_finished(
        ToolCall(id="c1", name="Bash", arguments={}),
        "ok",
        success=True,
        model="m",
        duration_ms=7,
    )

    usage = build_session_info(session).usage
    assert usage.prompt_tokens == 20
    assert usage.completion_tokens == 5
    assert usage.cached_tokens == 10
    assert usage.llm_time_ms == 100
    assert usage.tool_calls == 1
    assert usage.tool_time_ms == 7


@pytest.mark.asyncio
async def test_persist_failure_keeps_the_live_ledger(
    runtime, monkeypatch, wing_warnings
):
    """盘写失败只降级：live 账本照常读数，warning 留痕，turn 不被打断。"""
    session = materialize(runtime.create_session())

    def _boom(*args, **kwargs):
        raise OSError("disk full")

    monkeypatch.setattr(session.store, "save_metadata", _boom)

    session.agent.sink.user_message_accepted("hi", "r1")
    session.agent.sink.turn_result(subtype="success", num_turns=1, duration_ms=1)

    assert session.usage.user_messages == 1
    assert session.usage.turns == 1
    assert any("usage not persisted" in message for message in wing_warnings), (
        wing_warnings
    )


@pytest.mark.asyncio
async def test_failed_resume_stays_out_of_the_working_set(runtime):
    session = materialize(runtime.create_session())
    sid = session.session_id
    session.set_title("usage-test")
    assert runtime.sm.evict(sid, reason="test")
    await runtime.sm.wait_teardowns()

    with pytest.raises(ValueError):
        runtime.sm.resume_session(sid, agent_override=_override(model_id="typo-model"))

    assert runtime.sm.get_session(sid) is None
    event_bus.emit(UserMessageAcceptedEvent(session_id=sid, content="late"))
    runtime.sm.flush_usage()
    assert _usage_of(session.store, sid) is None


@pytest.mark.asyncio
async def test_evicted_session_ignores_events_during_teardown(runtime):
    session = materialize(runtime.create_session())
    sid = session.session_id
    assert runtime.sm.evict(sid, reason="test")
    try:
        event_bus.emit(UserMessageAcceptedEvent(session_id=sid, content="late"))
        assert session.usage == SessionUsage()
    finally:
        await runtime.sm.wait_teardowns()


@pytest.mark.asyncio
async def test_retained_resumed_session_keeps_accounting(runtime, tmp_path):
    original = materialize(runtime.create_session())
    original.set_title("standalone resume")
    sid = original.session_id
    assert runtime.sm.evict(sid, reason="test")
    await runtime.sm.wait_teardowns()
    other_manager = SessionManager({"file": FileSessionStore(tmp_path / "other")})
    other = other_manager.create_session()
    resumed = SessionManager({"file": original.store}).resume_session(sid)
    try:
        event_bus.emit(UserMessageAcceptedEvent(session_id=sid, content="after resume"))
        assert resumed.usage.user_messages == 1
        assert other.usage == SessionUsage()
    finally:
        await resumed.aclose()
        await other.aclose()


@pytest.mark.asyncio
async def test_unexecuted_tool_calls_are_not_counted(runtime):
    """参数非法 / 未知工具的短路没有真正执行：不计 tool_calls、不计时长。"""
    from wing.agent.tool_executor import ToolExecutor

    session = materialize(runtime.create_session())
    executor = ToolExecutor(session.agent.sink)
    executor.set_tools({})

    malformed = ToolCall(
        id="c1", name="Bash", arguments={}, arguments_error="Expecting value"
    )
    unknown = ToolCall(id="c2", name="Nope", arguments={})
    results = await executor.execute([malformed, unknown], "m")

    assert [r.content for r in results] != []
    usage = session.usage
    assert usage.tool_calls == 0
    assert usage.tool_time_ms == 0


@pytest.mark.asyncio
async def test_closed_session_ignores_late_events(runtime):
    """直接关闭的会话即使还在工作集里，也忽略迟到的记账事件。"""
    session = materialize(runtime.create_session())
    await session.aclose()

    event_bus.emit(
        ToolCallResultEvent(
            session_id=session.session_id,
            tool_name="Bash",
            tool_args={},
            tool_call_id="c1",
            tool_result="late",
            tool_success=True,
            tool_media=[],
            duration_ms=5,
        )
    )
    assert session.usage.tool_calls == 0
