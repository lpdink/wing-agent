"""Bounded session event recovery state for the gateway transport."""

from __future__ import annotations

from collections import deque
from dataclasses import dataclass, field
import heapq
import json
import uuid

from wing.event import SessionHistoryRefreshedEvent, StreamCursor, WingEvent, wire_dump
from wing.telemetry.registry import registry

SESSION_STREAM_REPLAYABLE_TYPES = frozenset(
    {
        "error",
        "notice",
        "delivered",
        "text",
        "reasoning",
        "tool_call",
        "tool_call_stream",
        "tool_execution_timing",
        "tool_call_result",
        "llm_call_metrics",
        "ask",
        "ask_settled",
        "done",
        "turn_started",
        "user_message_accepted",
        "user_message_queued",
        "user_message_committed",
        "user_messages_dropped",
        "diff_content",
        "session_state_changed",
        "interrupted",
        "compact_done",
        "context_stats",
        "assistant_turn",
        "tool_result_turn",
        "turn_result",
        "aside_started",
        "aside_delta",
        "aside_done",
        "aside_failed",
    }
)

DEFAULT_SESSION_EVENT_LIMIT = 4096
DEFAULT_SESSION_BYTE_LIMIT = 1024 * 1024
DEFAULT_TOTAL_BYTE_LIMIT = 32 * 1024 * 1024

_replay_events = registry.counter(
    "wing_event_stream_replay_events_total",
    "Session events delivered by recovery outcome",
    ("outcome",),
)
_replay_bytes = registry.counter(
    "wing_event_stream_replay_bytes_total",
    "Bytes delivered by session recovery outcome",
    ("kind",),
)
_replay_gaps = registry.counter(
    "wing_event_stream_replay_gap_total",
    "Session recovery fallbacks by reason",
    ("reason",),
)


@dataclass(slots=True)
class ReplayEntry:
    cursor: StreamCursor
    payload: str
    of_type: str
    size: int
    order: int


@dataclass(slots=True)
class SessionStream:
    generation: int = 0
    next_seq: int = 1
    entries: deque[ReplayEntry] = field(default_factory=deque)
    bytes: int = 0


@dataclass(frozen=True, slots=True)
class Recovery:
    events: tuple[ReplayEntry, ...] = ()
    fallback_reason: str | None = None
    completion_cursor: StreamCursor | None = None


class EventStreamRegistry:
    """Assign cursors and retain a bounded, pre-encoded session replay window."""

    def __init__(
        self,
        *,
        session_event_limit: int = DEFAULT_SESSION_EVENT_LIMIT,
        session_byte_limit: int = DEFAULT_SESSION_BYTE_LIMIT,
        total_byte_limit: int = DEFAULT_TOTAL_BYTE_LIMIT,
    ) -> None:
        self.epoch = uuid.uuid4().hex
        self.session_event_limit = session_event_limit
        self.session_byte_limit = session_byte_limit
        self.total_byte_limit = total_byte_limit
        self._streams: dict[str, SessionStream] = {}
        self._global: list[tuple[int, str, int, int]] = []
        self._live_entries: set[tuple[str, int]] = set()
        self._total_bytes = 0
        self._order = 0

    def _stream(self, session_id: str) -> SessionStream:
        return self._streams.setdefault(session_id, SessionStream())

    def reset_generation(self, session_id: str) -> None:
        stream = self._stream(session_id)
        stream.generation += 1
        stream.next_seq = 1
        self._clear_stream(session_id, stream)

    def current_cursor(self, session_id: str) -> StreamCursor:
        stream = self._stream(session_id)
        return StreamCursor(
            epoch=self.epoch,
            session_id=session_id,
            generation=stream.generation,
            seq=stream.next_seq - 1,
        )

    def observe(self, event: WingEvent) -> None:
        """Assign metadata before EventBus changes a session target to clients."""
        if event.target is None or event.target.scope != "session":
            return
        session_id = event.session_id
        if session_id is None:
            return
        stream = self._stream(session_id)
        if isinstance(event, SessionHistoryRefreshedEvent):
            self.reset_generation(session_id)
            event.baseline_cursor = self.current_cursor(session_id)
            event.bootstrap_id = uuid.uuid4().hex
            return
        if event.type not in SESSION_STREAM_REPLAYABLE_TYPES:
            return
        cursor = StreamCursor(
            epoch=self.epoch,
            session_id=session_id,
            generation=stream.generation,
            seq=stream.next_seq,
        )
        stream.next_seq += 1
        event.cursor = cursor
        payload = json.dumps(wire_dump(event))
        event._wire_payload = payload
        entry = ReplayEntry(
            cursor, payload, event.type, len(payload.encode()), self._order
        )
        self._order += 1
        stream.entries.append(entry)
        stream.bytes += entry.size
        heapq.heappush(
            self._global, (entry.order, session_id, entry.size, entry.cursor.seq)
        )
        self._live_entries.add((session_id, entry.order))
        self._total_bytes += entry.size
        self._trim(session_id, stream)

    def recovery(self, session_id: str, after: StreamCursor | None) -> Recovery:
        if after is None:
            return Recovery(fallback_reason=None)
        if after.epoch != self.epoch:
            return self._fallback("epoch")
        if after.session_id != session_id:
            return self._fallback("invalid")
        stream = self._stream(session_id)
        if after.generation != stream.generation:
            return self._fallback("generation")
        high_water = stream.next_seq - 1
        if after.seq > high_water:
            return self._fallback("invalid")
        if after.seq == high_water:
            _replay_events.inc(outcome="replayed")
            return Recovery(completion_cursor=self.current_cursor(session_id))
        expected = after.seq + 1
        entries = tuple(stream.entries)
        if not entries or entries[0].cursor.seq > expected:
            return self._fallback("evicted")
        selected = tuple(entry for entry in entries if entry.cursor.seq >= expected)
        if not selected or selected[0].cursor.seq != expected:
            return self._fallback("evicted")
        if any(
            left.cursor.seq + 1 != right.cursor.seq
            for left, right in zip(selected, selected[1:])
        ):
            return self._fallback("evicted")
        _replay_events.inc(outcome="replayed")
        _replay_bytes.inc(sum(entry.size for entry in selected), kind="events")
        return Recovery(selected, completion_cursor=self.current_cursor(session_id))

    def _fallback(self, reason: str) -> Recovery:
        _replay_gaps.inc(reason=reason)
        return Recovery(fallback_reason=reason)

    def _clear_stream(self, session_id: str, stream: SessionStream) -> None:
        self._total_bytes -= stream.bytes
        for entry in stream.entries:
            self._live_entries.discard((session_id, entry.order))
        stream.entries.clear()
        stream.bytes = 0
        self._discard_stale_global()

    def _discard_stale_global(self) -> None:
        while (
            self._global
            and (self._global[0][1], self._global[0][0]) not in self._live_entries
        ):
            heapq.heappop(self._global)

    def _trim(self, session_id: str, stream: SessionStream) -> None:
        while (
            len(stream.entries) > self.session_event_limit
            or stream.bytes > self.session_byte_limit
        ):
            entry = stream.entries.popleft()
            stream.bytes -= entry.size
            self._total_bytes -= entry.size
            self._live_entries.discard((session_id, entry.order))
        self._discard_stale_global()
        while self._total_bytes > self.total_byte_limit and self._global:
            order, old_session, old_size, _ = heapq.heappop(self._global)
            if (old_session, order) not in self._live_entries:
                continue
            old_stream = self._streams[old_session]
            if not old_stream.entries or old_stream.entries[0].order != order:
                self._live_entries.discard((old_session, order))
                continue
            old_stream.entries.popleft()
            old_stream.bytes -= old_size
            self._total_bytes -= old_size
            self._live_entries.discard((old_session, order))
        self._discard_stale_global()


__all__ = [
    "EventStreamRegistry",
    "Recovery",
    "ReplayEntry",
    "SESSION_STREAM_REPLAYABLE_TYPES",
]
