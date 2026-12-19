"""Project complete history messages and tool groups into trace segments."""

from __future__ import annotations

from collections import Counter
from collections.abc import Iterator
from dataclasses import dataclass, field
from typing import Any

from pydantic import ValidationError

from wing.common.utils import is_utf8_encodable
from wing.memory.trace_cursor import TraceCounts
from wing.memory.types import CONTENT_LIMIT, TraceSegment
from wing.schema import Message, ToolCall
from wing.store.history import HistoryLine, HistoryTooLarge

# Old names are still present in archived history.
_MEMORY_TOOLS = frozenset({"MemoryQuery", "MemorySave", "MemoryWrite"})
_FILE_TOOLS = frozenset({"Read", "ReadImage", "Write", "Edit"})
_MAX_TOOL_ROWS = 4096
_MAX_TOOL_CHARS = 32 * 1024 * 1024


def _text(value: Any) -> str | None:
    if (
        isinstance(value, str)
        and value.strip()
        and "\x00" not in value
        and is_utf8_encodable(value)
    ):
        return value
    return None


def _timestamp(record: dict[str, Any]) -> str | None:
    value = record.get("ts")
    return value if isinstance(value, str) and is_utf8_encodable(value) else None


@dataclass(frozen=True)
class _Evidence:
    uuid: str
    title: str
    body: str
    ts: str | None
    model: str | None
    workspace: str | None

    def segments(self, root: str, session_id: str) -> Iterator[TraceSegment]:
        start, segment = 0, 1
        heading = self.title + "\n"
        split = len(heading) + len(self.body) > CONTENT_LIMIT
        while start < len(self.body) or segment == 1:
            if split:
                heading = f"{self.title} · 第 {segment} 段\n"
            end = min(len(self.body), start + CONTENT_LIMIT - len(heading))
            if end < len(self.body):
                newline = self.body.rfind("\n", start, end)
                if newline >= start:
                    end = newline + 1
            yield TraceSegment(
                history_root=root,
                segment=segment,
                session_id=session_id,
                message_uuid=self.uuid,
                ts=self.ts,
                model_name=self.model,
                workspace=self.workspace,
                content=heading + self.body[start:end],
            )
            start, segment = end, segment + 1


def _argument(call: ToolCall) -> str:
    args = call.arguments
    if call.name == "Bash":
        command = _text(args.get("command"))
        return f"$ {command}" if command is not None else ""
    if call.name in _FILE_TOOLS:
        path = _text(args.get("path"))
        return f"path: {path}" if path is not None else ""
    if call.name in {"Grep", "Glob"}:
        return "\n".join(
            f"{key}: {value}"
            for key in ("pattern", "path")
            if (value := _text(args.get(key)))
        )
    return ""


def _tool_title(name: str, success: Any) -> str:
    name = " ".join(name.split())[:120]
    status = "成功" if success is True else "失败" if success is False else "未知"
    return f"{name} · {status}"


def _is_rewind(record: dict[str, Any]) -> bool:
    # A standalone rewind row carries a self-referencing usage boundary.
    uuid = record.get("uuid")
    return uuid is not None and record.get("usage_boundary_uuid") == uuid


@dataclass
class _Turn:
    model: str | None
    workspace: str | None
    calls: dict[str, ToolCall]
    ambiguous: int
    plain: _Evidence | None
    results: dict[str, _Evidence | None] = field(default_factory=dict)
    rows: int = 0
    chars: int = 0
    unpaired: int = 0

    @classmethod
    def from_record(cls, record: dict[str, Any], counts: TraceCounts) -> _Turn | None:
        try:
            message = Message.model_validate(
                {"role": "assistant", "content_blocks": record.get("content_blocks")}
            )
        except ValidationError:
            counts.bad += 1
            return None
        usage = record.get("usage")
        model = (
            _text(usage.get("model")) if isinstance(usage, dict) else None
        ) or _text(record.get("model_name"))
        workspace = _text(record.get("workspace"))
        body = _text(message.content)
        uuid = _text(record.get("uuid"))
        if message.content and (
            uuid is None or (body is None and message.content.strip())
        ):
            counts.bad += 1
        plain = (
            _Evidence(uuid, "Assistant", body, _timestamp(record), model, workspace)
            if uuid and body
            else None
        )
        calls = message.tool_calls or []
        frequencies = Counter(call.id for call in calls)
        unique = {
            call.id: call
            for call in calls
            if _text(call.id) and _text(call.name) and frequencies[call.id] == 1
        }
        return cls(model, workspace, unique, len(calls) - len(unique), plain)

    def add_result(self, record: dict[str, Any], counts: TraceCounts) -> None:
        self.rows += 1
        if self.rows > _MAX_TOOL_ROWS:
            raise HistoryTooLarge("tool group exceeds trace row limit")
        call_id = _text(record.get("tool_call_id"))
        call = self.calls.get(call_id) if call_id is not None else None
        if call is None:
            self.unpaired += 1
            return
        if call.name in _MEMORY_TOOLS:
            self.results[call.id] = None
            return
        if call.id in self.results:
            self.results[call.id] = None
            self.unpaired += 1
            return
        uuid = _text(record.get("uuid"))
        raw_body = record.get("content")
        result = _text(raw_body)
        if uuid is None or (
            raw_body is not None
            and (not isinstance(raw_body, str) or (raw_body.strip() and result is None))
        ):
            counts.bad += 1
            self.results[call.id] = None
            return
        body = "\n".join(part for part in (_argument(call), result) if part)
        self.chars += len(body)
        if self.chars > _MAX_TOOL_CHARS:
            raise HistoryTooLarge("tool group exceeds trace text limit")
        title = _tool_title(call.name, record.get("tool_success"))
        self.results[call.id] = _Evidence(
            uuid, title, body, _timestamp(record), self.model, self.workspace
        )

    def finish(self, counts: TraceCounts, *, broken: bool) -> Iterator[_Evidence]:
        if self.plain is not None:
            yield self.plain
        counts.unmatched += self.unpaired + self.ambiguous
        for call_id, call in self.calls.items():
            if call.name in _MEMORY_TOOLS:
                continue
            result = None if broken else self.results.get(call_id)
            if result is None:
                counts.unmatched += 1
            else:
                yield result


class TraceProjection:
    """Accumulate a tool group across read budgets, releasing only whole groups."""

    def __init__(self, offset: int, prefix: bytes | None) -> None:
        self.offset = offset
        self.prefix = prefix
        self._last = offset, prefix
        self._turn: _Turn | None = None
        self._turn_counts = TraceCounts()

    @property
    def pending_tools(self) -> bool:
        turn = self._turn
        return turn is not None and (
            turn.unpaired < turn.ambiguous
            or not turn.calls.keys() <= turn.results.keys()
        )

    def consume(self, line: HistoryLine, counts: TraceCounts) -> Iterator[_Evidence]:
        if line.blank:
            self._last = line.end, line.prefix
            if self._turn is None:
                self.offset, self.prefix = self._last
            return
        record = line.record
        # Rewind copies close any preceding tool group without contributing evidence.
        role = (
            record.get("role")
            if record is not None and not _is_rewind(record)
            else None
        )
        if role != "tool":
            yield from self.finish(counts, broken=record is None)
        self._last = line.end, line.prefix
        if record is None:
            counts.bad += 1
        elif role == "assistant":
            self._turn = _Turn.from_record(record, self._turn_counts)
            if self._turn is None:
                counts.bad += self._turn_counts.bad
                self._turn_counts = TraceCounts()
            elif not self._turn.calls and not self._turn.ambiguous:
                yield from self.finish(counts)
        elif role == "tool":
            if self._turn is None:
                counts.unmatched += 1
            else:
                self._turn.add_result(record, self._turn_counts)
        elif role == "user":
            yield from self._user(record, counts)
        if self._turn is None:
            self.offset, self.prefix = self._last

    def finish(
        self, counts: TraceCounts, *, broken: bool = False, damaged_tail: bool = False
    ) -> Iterator[_Evidence]:
        if self._turn is not None:
            turn = self._turn
            if damaged_tail and (
                self.pending_tools
                or any(
                    call.name not in _MEMORY_TOOLS and turn.results[call_id] is None
                    for call_id, call in turn.calls.items()
                )
            ):
                return
            counts.bad += self._turn_counts.bad
            yield from turn.finish(counts, broken=broken)
            self._turn = None
            self._turn_counts = TraceCounts()
        self.offset, self.prefix = self._last

    @staticmethod
    def _user(record: dict[str, Any], counts: TraceCounts) -> Iterator[_Evidence]:
        if (
            record.get("sender") not in (None, "user")
            or record.get("origin_session_id")
            or record.get("unzip_last_uuid")
        ):
            return
        value = record.get("content")
        body = _text(value)
        uuid = _text(record.get("uuid"))
        if body and uuid:
            yield _Evidence(
                uuid,
                "User",
                body,
                _timestamp(record),
                None,
                _text(record.get("workspace")),
            )
        elif value is not None and (not isinstance(value, str) or value.strip()):
            counts.bad += 1
