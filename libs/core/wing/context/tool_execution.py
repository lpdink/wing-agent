"""Recovery facts for durable tool execution lifecycle records."""

from __future__ import annotations

from dataclasses import dataclass
from typing import Iterable, Literal, Sequence

from wing.event import ToolExecutionFinishedEvent, ToolExecutionStartedEvent
from wing.schema import ChainNode, Message, ToolCall

LifecycleEvent = ToolExecutionStartedEvent | ToolExecutionFinishedEvent


def lifecycle_key(event: LifecycleEvent) -> tuple[str, str]:
    phase = "started" if isinstance(event, ToolExecutionStartedEvent) else "finished"
    return event.tool_call_id, phase


def lifecycle_payload(event: LifecycleEvent) -> tuple[object, ...]:
    if isinstance(event, ToolExecutionStartedEvent):
        return event.tool_call_id, event.tool_name
    return event.tool_call_id, event.outcome, event.duration_ms


RecoveryState = Literal[
    "not_started", "started_unknown", "returned_uncommitted", "committed"
]


class ToolExecutionHistoryError(ValueError):
    """Lifecycle history cannot be paired without guessing."""


@dataclass(frozen=True)
class ToolExecutionRecovery:
    tool_call_id: str
    state: RecoveryState
    tool_name: str | None = None


def classify_tool_execution(
    nodes: Iterable[ChainNode],
    expected_tool_calls: Sequence[ToolCall] = (),
    *,
    tool_message_nodes: Iterable[ChainNode] | None = None,
) -> list[ToolExecutionRecovery]:
    """Classify lifecycle facts without treating them as model messages.

    Duplicate durable keys are an error when read from history. The writer handles
    an identical in-process retry before it reaches the append-only log.
    """
    started: dict[str, ToolExecutionStartedEvent] = {}
    finished: dict[str, ToolExecutionFinishedEvent] = {}
    tool_messages: dict[str, Message] = {}
    tool_message_counts: dict[str, int] = {}
    all_nodes = list(nodes)
    message_nodes = (
        all_nodes if tool_message_nodes is None else list(tool_message_nodes)
    )

    for node in all_nodes:
        if isinstance(node, ToolExecutionStartedEvent):
            if node.tool_call_id in started:
                raise ToolExecutionHistoryError(
                    f"duplicate started fact for {node.tool_call_id!r}"
                )
            if not node.tool_call_id or not node.tool_name:
                raise ToolExecutionHistoryError("started fact has an empty identifier")
            started[node.tool_call_id] = node
        elif isinstance(node, ToolExecutionFinishedEvent):
            if node.tool_call_id in finished:
                raise ToolExecutionHistoryError(
                    f"duplicate finished fact for {node.tool_call_id!r}"
                )
            if not node.tool_call_id:
                raise ToolExecutionHistoryError("finished fact has an empty identifier")
            finished[node.tool_call_id] = node
    for node in message_nodes:
        if isinstance(node, Message) and node.role == "tool" and node.tool_call_id:
            tool_message_counts[node.tool_call_id] = (
                tool_message_counts.get(node.tool_call_id, 0) + 1
            )
            tool_messages[node.tool_call_id] = node

    if set(finished) - set(started):
        missing = sorted(set(finished) - set(started))
        raise ToolExecutionHistoryError(
            f"finished fact has no started fact: {', '.join(missing)}"
        )

    expected = {call.id: call.name for call in expected_tool_calls}
    if not started and not finished and not expected:
        return []
    duplicates = sorted(
        call_id for call_id, count in tool_message_counts.items() if count > 1
    )
    if duplicates:
        raise ToolExecutionHistoryError(
            f"duplicate tool message for {', '.join(duplicates)}"
        )

    call_ids = list(dict.fromkeys([*expected, *started, *finished]))
    results: list[ToolExecutionRecovery] = []
    for call_id in call_ids:
        start = started.get(call_id)
        has_message = call_id in tool_messages
        finish = finished.get(call_id)
        if start is None:
            if has_message or finish is not None:
                raise ToolExecutionHistoryError(
                    f"lifecycle evidence is missing started fact for {call_id!r}"
                )
            results.append(
                ToolExecutionRecovery(
                    tool_call_id=call_id,
                    state="not_started",
                    tool_name=expected.get(call_id),
                )
            )
            continue
        if finish is not None and not has_message:
            raise ToolExecutionHistoryError(
                f"finished fact has no tool message for {call_id!r}"
            )
        state: RecoveryState
        if not has_message:
            state = "started_unknown"
        elif finish is None:
            state = "returned_uncommitted"
        else:
            state = "committed"
        results.append(
            ToolExecutionRecovery(
                tool_call_id=call_id,
                state=state,
                tool_name=start.tool_name,
            )
        )
    return results
