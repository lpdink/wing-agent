"""Durable tool lifecycle facts and their internal recovery projection."""

from __future__ import annotations

import asyncio
import json
import os
from pathlib import Path
from unittest.mock import patch

import pytest

from _support import default_compactor, make_cm, make_tool
from wing.agent.event_sink import AgentEventSink, ToolExecutionCompletion
from wing.agent.tool_executor import InterruptedToolResults, ToolExecutor
from wing.chain import TrackedList
from wing.context import ContextManager
from wing.context.tool_execution import (
    ToolExecutionHistoryError,
    classify_tool_execution,
)
from wing.event import (
    FACT_EVENTS,
    ToolExecutionFinishedEvent,
    ToolExecutionStartedEvent,
)
from wing.schema import Message, ToolCall, ToolUseBlock
from wing.store.file import FileMessageLog
from wing.store.memory import MemoryMessageLog


def _started(call_id: str = "call-1", name: str = "Read") -> ToolExecutionStartedEvent:
    return ToolExecutionStartedEvent(
        session_id="session-1", tool_call_id=call_id, tool_name=name
    )


def _finished(call_id: str = "call-1") -> ToolExecutionFinishedEvent:
    return ToolExecutionFinishedEvent(
        session_id="session-1",
        tool_call_id=call_id,
        outcome="success",
        duration_ms=7,
    )


def _tool_message(call_id: str = "call-1") -> Message:
    return Message(role="tool", tool_call_id=call_id, content="ok", tool_success=True)


def test_schema_is_fixed_and_lifecycle_is_not_public_replay() -> None:
    started = _started()
    finished = _finished()

    assert set(started.model_dump()) >= {
        "role",
        "type",
        "session_id",
        "tool_call_id",
        "tool_name",
    }
    assert set(finished.model_dump()) >= {
        "role",
        "type",
        "session_id",
        "tool_call_id",
        "outcome",
        "duration_ms",
    }
    assert "tool_execution_started" not in FACT_EVENTS
    assert "tool_execution_finished" not in FACT_EVENTS


def test_recovery_classifier_has_four_states_and_preserves_old_history() -> None:
    expected = [ToolCall(id="call-1", name="Read", arguments={})]

    assert classify_tool_execution([], expected)[0].state == "not_started"
    assert classify_tool_execution([_started()])[0].state == "started_unknown"
    assert classify_tool_execution([_started(), _tool_message()])[0].state == (
        "returned_uncommitted"
    )
    assert classify_tool_execution([_started(), _tool_message(), _finished()])[
        0
    ].state == ("committed")
    assert classify_tool_execution([]) == []


def test_recovery_classifier_fails_closed_for_invalid_history() -> None:
    with pytest.raises(ToolExecutionHistoryError, match="no started"):
        classify_tool_execution([_finished()])
    with pytest.raises(ToolExecutionHistoryError, match="duplicate started"):
        classify_tool_execution([_started(), _started()])
    with pytest.raises(ToolExecutionHistoryError, match="no tool message"):
        classify_tool_execution([_started(), _finished()])


def test_context_filters_lifecycle_facts_from_model_context() -> None:
    chain: TrackedList = TrackedList(MemoryMessageLog())
    chain.extend([_started(), Message(role="user", content="hi"), _tool_message()])

    context_messages = [node for node in chain if isinstance(node, Message)]
    assert context_messages == chain.active_chain[1:]


def test_lifecycle_writer_checks_inactive_branches_and_batch_duplicates() -> None:
    chain: TrackedList = TrackedList(MemoryMessageLog())
    root = Message(role="user", content="root")
    chain.append(root)
    chain.append(_started(name="Read"))
    chain.append(Message(role="user", content="old branch"))
    chain.set_tip(root.uuid or "")
    chain.append(Message(role="user", content="active branch"))
    context = ContextManager(
        session_id="session-1",
        messages=chain,
        system_prompt="",
        compactor=default_compactor(),
    )

    with pytest.raises(ToolExecutionHistoryError, match="conflicting"):
        context.append_events([_started(name="Write")])
    with pytest.raises(ToolExecutionHistoryError, match="duplicate"):
        context.append_events([_started("new"), _started("new")])


@pytest.mark.asyncio
async def test_executor_records_non_success_outcomes() -> None:
    sink = AgentEventSink(session_id="session-1")
    executor = ToolExecutor(sink)

    async def broken() -> str:
        raise RuntimeError("broken")

    executor.set_tools({"Broken": make_tool("Broken", broken)})
    results = await executor.execute(
        [
            ToolCall(id="unknown", name="Missing", arguments={}),
            ToolCall(id="broken", name="Broken", arguments={}),
        ],
        "model",
        durable_lifecycle=True,
    )
    facts = {fact.tool_call_id: fact.outcome for fact in executor.take_finished_facts()}
    assert [result.tool_success for result in results] == [False, False]
    assert facts == {"unknown": "not_executed", "broken": "error"}

    entered = asyncio.Event()

    async def hanging() -> str:
        entered.set()
        await asyncio.sleep(30)
        return "never"

    executor.set_tools({"Slow": make_tool("Slow", hanging)})
    task = asyncio.create_task(
        executor.execute(
            [ToolCall(id="interrupted", name="Slow", arguments={})],
            "model",
            durable_lifecycle=True,
        )
    )
    await entered.wait()
    task.cancel()
    with pytest.raises(InterruptedToolResults):
        await task
    assert [fact.outcome for fact in executor.take_finished_facts()] == ["interrupted"]


def test_lifecycle_writes_are_three_fsync_batches(tmp_path: Path) -> None:
    context = make_cm(tmp_path, compactor=None)
    sink = AgentEventSink(
        session_id="test-session",
        append_event=context.append_event,
        append_events=context.append_events,
    )
    assistant = Message(
        role="assistant",
        content_blocks=[ToolUseBlock(id="call-1", name="Read", input={})],
    )

    with patch("wing.store.file.os.fsync", wraps=os.fsync) as fsync:
        sink.tool_execution_started([ToolCall(id="call-1", name="Read", arguments={})])
        context.add_messages([assistant, _tool_message()])
        sink.tool_execution_finished([ToolExecutionCompletion("call-1", "success", 7)])

    assert fsync.call_count == 3
    assert context.get_active_events() == []
    records = [
        json.loads(line)
        for line in (tmp_path / "test-session" / "history.jsonl")
        .read_text(encoding="utf-8")
        .splitlines()
    ]
    assert [record.get("type", record.get("role")) for record in records] == [
        "tool_execution_started",
        "assistant",
        "tool",
        "tool_execution_finished",
    ]


@pytest.mark.parametrize("tool_count", [1, 10, 100])
def test_lifecycle_batches_keep_three_fsyncs_for_concurrency_shapes(
    tmp_path: Path, tool_count: int
) -> None:
    context = make_cm(tmp_path, session_id=f"batch-{tool_count}", compactor=None)
    sink = AgentEventSink(
        session_id=f"batch-{tool_count}",
        append_event=context.append_event,
        append_events=context.append_events,
    )
    calls = [
        ToolCall(id=f"call-{index}", name="Read", arguments={})
        for index in range(tool_count)
    ]
    messages: list[Message] = []
    for call in calls:
        messages.extend(
            [
                Message(
                    role="assistant",
                    content_blocks=[ToolUseBlock(id=call.id, name=call.name, input={})],
                ),
                Message(
                    role="tool",
                    tool_call_id=call.id,
                    content="ok",
                    tool_success=True,
                ),
            ]
        )

    with patch("wing.store.file.os.fsync", wraps=os.fsync) as fsync:
        sink.tool_execution_started(calls)
        context.add_messages(messages)
        sink.tool_execution_finished(
            [ToolExecutionCompletion(call.id, "success", 1) for call in calls]
        )

    assert fsync.call_count == 3


def test_lifecycle_append_is_idempotent_but_conflicts_fail(tmp_path: Path) -> None:
    context = make_cm(tmp_path, compactor=None)
    context.append_events([_started()])
    sink = AgentEventSink(
        session_id="session-1",
        append_events=context.append_events,
    )
    sink.tool_execution_started([ToolCall(id="call-1", name="Read", arguments={})])
    assert len(list(FileMessageLog(tmp_path / "test-session").iter_all())) == 1

    with pytest.raises(ValueError, match="conflicting"):
        sink.tool_execution_started([ToolCall(id="call-1", name="Write", arguments={})])
