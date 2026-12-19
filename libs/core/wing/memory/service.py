"""Validation, attribution and visibility shared by all memory consumers."""

from __future__ import annotations

import asyncio
import logging
from collections.abc import Coroutine
from datetime import UTC, datetime
from enum import Enum, auto
from typing import Any, Final, Literal, Unpack

from wing.common.utils import is_utf8_encodable, is_valid_session_id
from wing.memory.types import (
    CONTENT_LIMIT,
    DEFAULT_LIMIT,
    DEFAULT_OFFSET,
    SOURCES,
    SQLITE_MAX_INTEGER,
    SUMMARY_LIMIT,
    Browse,
    BrowseOptions,
    Detail,
    Document,
    DreamNote,
    ExplicitNote,
    Filters,
    Hit,
    InvalidMemory,
    MemoryBusy,
    MemoryConflict,
    MemoryKernel,
    MemoryNotFound,
    MemorySchemaError,
    MemoryTraceReadOnly,
    MemoryUnavailable,
    Origin,
    Page,
    PageWindow,
    Patch,
    PatchOptions,
    Receipt,
    TraceIndexResult,
    TraceSegment,
    TraceState,
    WriteOptions,
    timestamp_us,
)
from wing.telemetry import registry

logger = logging.getLogger(__name__)

_WRITE_TIMEOUT = 30
_READ_TIMEOUT = 10
_WRITE_OPERATIONS = frozenset({"create", "update", "delete", "index_trace"})
_TRACE_LAGGING = "轨迹索引尚未追平"
_TRACE_DISABLED = "轨迹采集已关闭，查询使用上次索引快照。"
_TRACE_PAUSED = "部分轨迹来源已失效并暂停，恢复历史来源或重建轨迹索引后可重新查询。"
_NOT_FOUND = "Memory not found."

_HITS = registry.counter(
    "wing_memory_hits_total",
    "Memory summaries returned by lists and searches",
    ("source",),
)
_READS = registry.counter(
    "wing_memory_reads_total", "Memory details returned by ID", ("source",)
)
for _source in SOURCES:
    _HITS.inc(0, source=_source)
    _READS.inc(0, source=_source)


class Missing(Enum):
    VALUE = auto()


MISSING: Final = Missing.VALUE


def _validate(field: str, value: object, limit: int | None = None) -> None:
    if (
        not isinstance(value, str)
        or not value.strip()
        or "\x00" in value
        or not is_utf8_encodable(value)
    ):
        raise InvalidMemory(f"{field} must be nonblank UTF-8 text without NUL.")
    if limit is not None and len(value) > limit:
        raise InvalidMemory(
            f"{field} exceeds {limit} characters. Shorten or split the input."
        )


def _validate_id(id: object) -> None:
    if type(id) is not int or not 1 <= id <= SQLITE_MAX_INTEGER:
        raise InvalidMemory(
            f"id must be a positive integer up to {SQLITE_MAX_INTEGER}."
        )


def _validate_origin(
    value: Origin | ExplicitNote | DreamNote | TraceSegment | Receipt,
) -> None:
    if value.session_id is not None or isinstance(
        value, (Origin, DreamNote, TraceSegment)
    ):
        if not is_valid_session_id(value.session_id):
            raise InvalidMemory("Invalid origin session_id.")
    if value.model_name is not None or isinstance(value, (Origin, DreamNote)):
        _validate("model_name", value.model_name)
    if value.workspace is not None:
        _validate("workspace", value.workspace)


def validate_note(summary: str, content: str) -> None:
    _validate("summary", summary, SUMMARY_LIMIT)
    _validate("content", content, CONTENT_LIMIT)


def _validate_receipt(receipt: Receipt) -> None:
    _validate_id(receipt.id)
    if receipt.source not in SOURCES:
        raise InvalidMemory("Unexpected memory source.")
    _validate_origin(receipt)
    if receipt.source != "explicit" or receipt.message_uuid is not None:
        if not is_valid_session_id(receipt.session_id):
            raise InvalidMemory("Invalid origin session_id.")
        _validate("message_uuid", receipt.message_uuid)
    if receipt.source == "dream" or (
        receipt.source == "explicit" and receipt.session_id is not None
    ):
        _validate("model_name", receipt.model_name)
    if (
        receipt.source == "explicit"
        and receipt.session_id is None
        and (receipt.model_name is not None or receipt.workspace is not None)
    ):
        raise InvalidMemory("Invalid origin session_id.")
    if receipt.source == "trace":
        if receipt.updated_at is not None:
            raise InvalidMemory("Unexpected trace edit time.")
        _validate_trace_time(receipt.ts)
    else:
        timestamp_us(receipt.ts)
        if receipt.updated_at is not None:
            timestamp_us(receipt.updated_at)


def _validate_trace_time(ts: str | None) -> None:
    if ts is not None and (not isinstance(ts, str) or not is_utf8_encodable(ts)):
        raise InvalidMemory("ts must be UTF-8 text.")


def _receipt(document: Document, operation: str, *, id: int | None = None) -> Receipt:
    if not isinstance(document, Document) or (id is not None and document.id != id):
        raise MemoryUnavailable(f"Invalid memory {operation} result.")
    try:
        receipt = document.receipt()
        _validate_receipt(receipt)
        if document.source == "trace":
            if document.summary is not None:
                raise InvalidMemory("Trace documents do not store a summary.")
            _validate("history_root", document.history_root)
            if (
                type(document.segment) is not int
                or not 1 <= document.segment <= SQLITE_MAX_INTEGER
            ):
                raise InvalidMemory("Invalid trace segment.")
            _validate("content", document.content, CONTENT_LIMIT)
        else:
            if document.history_root is not None or document.segment is not None:
                raise InvalidMemory("Unexpected trace coordinates.")
            _validate("summary", document.summary, SUMMARY_LIMIT)
            _validate("content", document.content, CONTENT_LIMIT)
    except (AttributeError, TypeError, ValueError):
        raise MemoryUnavailable(f"Invalid memory {operation} result.") from None
    return receipt


def _time_filter(field: str, value: str) -> int:
    try:
        micros = timestamp_us(value)
    except InvalidMemory as exc:
        raise InvalidMemory(f"{field} is invalid. {exc}") from None
    assert micros is not None
    return micros


def _browse_request(options: BrowseOptions) -> Browse:
    for key, value in options.items():
        if value is None:
            raise InvalidMemory(f"Omit {key} when unused.")
    if "text" in options:
        _validate("text", options["text"], 512)
    sources = options.get("sources", SOURCES)
    if (
        not isinstance(sources, (list, tuple, set, frozenset))
        or not sources
        or any(source not in SOURCES for source in sources)
    ):
        raise InvalidMemory("sources must contain explicit, dream or trace.")
    session_id = options.get("session_id")
    if session_id is not None and not is_valid_session_id(session_id):
        raise InvalidMemory("Invalid session_id filter.")
    for field in ("workspace", "model_name", "message_uuid"):
        if field in options:
            _validate(field, options[field])
    since = _time_filter("since", options["since"]) if "since" in options else None
    until = _time_filter("until", options["until"]) if "until" in options else None
    if since is not None and until is not None and since >= until:
        raise InvalidMemory("since must be earlier than until.")
    return Browse(
        text=options.get("text"),
        filters=Filters(
            sources=frozenset(sources),
            session_id=session_id,
            workspace=options.get("workspace"),
            model_name=options.get("model_name"),
            message_uuid=options.get("message_uuid"),
            since_us=since,
            until_us=until,
        ),
        page=PageWindow(
            limit=options.get("limit", DEFAULT_LIMIT),
            offset=options.get("offset", DEFAULT_OFFSET),
        ),
    )


class MemoryService:
    def __init__(self, kernel: MemoryKernel, *, index_history: bool = False) -> None:
        self._kernel = kernel
        self._kernel_tasks: set[asyncio.Task[object]] = set()
        self._index_history = index_history
        self._trace_warnings = (_TRACE_LAGGING,) if index_history else ()

    @property
    def trace_warnings(self) -> list[str]:
        """Snapshot of the warnings published by the history indexer."""
        return list(self._trace_warnings)

    @trace_warnings.setter
    def trace_warnings(self, warnings: list[str]) -> None:
        self._trace_warnings = tuple(warnings)

    async def _call_kernel[T](
        self,
        operation: Literal[
            "create", "browse", "get", "update", "delete", "index_trace", "trace_state"
        ],
        call: Coroutine[Any, Any, T],
    ) -> T:
        writing = operation in _WRITE_OPERATIONS
        timeout = _WRITE_TIMEOUT if writing else _READ_TIMEOUT
        task = asyncio.create_task(call)
        self._kernel_tasks.add(task)
        task.add_done_callback(self._finish_kernel_call)
        try:
            # The caller's deadline also applies while an adapter handles cancellation.
            done, _ = await asyncio.wait({task}, timeout=timeout)
            if not done:
                raise TimeoutError
            return task.result()
        except MemorySchemaError:
            raise MemorySchemaError(
                "Incompatible memory database schema. Stop the gateway, back up the entire "
                "memory database directory, then move the old database and its sidecars "
                "out of that directory before starting the gateway again."
            ) from None
        except MemoryBusy:
            detail = "Memory storage is busy."
            if writing:
                detail += " This write did not commit."
            raise MemoryBusy(f"{detail} Retry shortly.") from None
        except TimeoutError:
            detail = "Memory operation timed out."
            if writing:
                detail += " The write may have committed. Check by ID or search before retrying."
            raise TimeoutError(detail) from None
        except Exception as exc:
            if operation == "browse" and isinstance(exc, InvalidMemory):
                raise InvalidMemory(
                    "Use a more specific search term or shorten the memory query."
                ) from None
            if operation in ("update", "delete") and isinstance(
                exc, MemoryTraceReadOnly
            ):
                raise MemoryTraceReadOnly(
                    "This trace comes from session history and is read-only. "
                    "Create a note to add or correct a conclusion."
                ) from None
            if operation == "index_trace" and isinstance(exc, MemoryConflict):
                raise MemoryConflict(
                    "Trace coordinates conflict with an existing segment."
                ) from None
            logger.warning("Memory %s failed (%s)", operation, type(exc).__name__)
            raise MemoryUnavailable("Memory storage is unavailable.") from None
        finally:
            if not task.done():
                task.cancel()

    def _finish_kernel_call(self, task: asyncio.Task[object]) -> None:
        self._kernel_tasks.discard(task)
        if not task.cancelled():
            task.exception()

    async def create(
        self, *, summary: str, content: str, origin: Origin | None = None
    ) -> Receipt:
        if origin is not None:
            if not isinstance(origin, Origin):
                raise InvalidMemory("Use an origin with session_id and model_name.")
            _validate_origin(origin)
        return await self._create(
            ExplicitNote(
                summary=summary,
                content=content,
                ts=datetime.now(UTC).isoformat(),
                session_id=origin.session_id if origin is not None else None,
                model_name=origin.model_name if origin is not None else None,
                workspace=origin.workspace if origin is not None else None,
            )
        )

    async def create_dream(self, note: DreamNote) -> Receipt:
        _validate_origin(note)
        _validate("message_uuid", note.message_uuid)
        timestamp_us(note.ts)
        return await self._create(note)

    async def _create(self, note: ExplicitNote | DreamNote) -> Receipt:
        validate_note(note.summary, note.content)
        document = await self._call_kernel("create", self._kernel.create(note))
        receipt = _receipt(document, "create")
        if receipt.source != note.source:
            raise MemoryUnavailable("Invalid memory create result.")
        return receipt

    async def index_trace(self, segment: TraceSegment) -> TraceIndexResult:
        if not self._index_history:
            raise InvalidMemory("Trace collection is disabled.")
        _validate_origin(segment)
        _validate("history_root", segment.history_root)
        _validate("message_uuid", segment.message_uuid)
        _validate("content", segment.content, CONTENT_LIMIT)
        _validate_trace_time(segment.ts)
        if (
            type(segment.segment) is not int
            or not 1 <= segment.segment <= SQLITE_MAX_INTEGER
        ):
            raise InvalidMemory("segment must be a positive integer.")
        result = await self._call_kernel(
            "index_trace", self._kernel.index_trace(segment)
        )
        try:
            _validate_id(result.id)
            if (
                not isinstance(result, TraceIndexResult)
                or type(result.inserted) is not bool
            ):
                raise InvalidMemory("Unexpected trace index result.")
        except (AttributeError, InvalidMemory):
            raise MemoryUnavailable("Invalid trace index result.") from None
        return result

    async def query(
        self, *, id: int | Missing = MISSING, **options: Unpack[BrowseOptions]
    ) -> Page | Detail:
        if id is MISSING:
            return await self.browse(**options)
        if options:
            raise InvalidMemory("Use MemoryQuery(id=123) without any other arguments.")
        return await self.get(id)

    async def browse(self, **options: Unpack[BrowseOptions]) -> Page:
        request = _browse_request(options)
        result = await self._call_kernel("browse", self._kernel.browse(request))
        if not isinstance(result, tuple) or len(result) != 2:
            raise MemoryUnavailable("Invalid memory browse result.")
        hits, has_more = result
        if (
            not isinstance(hits, list)
            or len(hits) > request.page.limit
            or type(has_more) is not bool
            or has_more
            and (
                len(hits) != request.page.limit
                or request.page.offset + request.page.limit > SQLITE_MAX_INTEGER
            )
        ):
            raise MemoryUnavailable("Invalid memory browse result.")
        seen: set[int] = set()
        for hit in hits:
            try:
                if type(hit) is not Hit:
                    raise InvalidMemory("Expected a memory summary.")
                _validate_receipt(hit)
                _validate("summary", hit.summary, SUMMARY_LIMIT)
                if hit.id in seen or hit.source not in request.filters.sources:
                    raise InvalidMemory("Unexpected memory ID or source.")
            except (AttributeError, TypeError, InvalidMemory):
                raise MemoryUnavailable("Invalid memory browse result.") from None
            seen.add(hit.id)
        warnings = (
            await self._warnings() if "trace" in request.filters.sources else None
        )
        page = Page(
            items=hits,
            next_offset=request.page.offset + request.page.limit if has_more else None,
            warnings=warnings,
        )
        for hit in page.items:
            _HITS.inc(source=hit.source)
        return page

    async def get(self, id: int) -> Detail:
        _validate_id(id)
        document = await self._call_kernel("get", self._kernel.get(id))
        if document is None:
            raise MemoryNotFound(_NOT_FOUND)
        receipt = _receipt(document, "get", id=id)
        warnings = await self._warnings() if receipt.source == "trace" else None
        detail = Detail(
            **receipt.model_dump(),
            summary=document.summary,
            content=document.content,
            segment=document.segment,
            warnings=warnings,
        )
        _READS.inc(source=detail.source)
        return detail

    async def _warnings(self) -> list[str] | None:
        if self._index_history:
            return self.trace_warnings or None
        state = await self._call_kernel("trace_state", self._kernel.trace_state())
        if not isinstance(state, TraceState):
            raise MemoryUnavailable("Invalid memory trace state.")
        warnings = []
        if state.has_trace or state.has_paused_sources:
            warnings.append(_TRACE_DISABLED)
        if state.has_paused_sources:
            warnings.append(_TRACE_PAUSED)
        return warnings or None

    async def write(
        self, *, action: str, **options: Unpack[WriteOptions]
    ) -> Receipt | int:
        if action == "create":
            if "id" in options or "summary" not in options or "content" not in options:
                raise InvalidMemory(
                    'Use MemoryWrite(action="create", summary="…", content="…").'
                )
            if "origin" in options and options["origin"] is None:
                raise InvalidMemory("Omit origin when unused.")
            return await self.create(
                summary=options["summary"],
                content=options["content"],
                origin=options.get("origin"),
            )
        if action == "update":
            if "id" not in options or "origin" in options:
                raise InvalidMemory(
                    'Use MemoryWrite(action="update", id=123, content="…").'
                )
            patch: PatchOptions = {}
            if "summary" in options:
                patch["summary"] = options["summary"]
            if "content" in options:
                patch["content"] = options["content"]
            return await self.update(options["id"], **patch)
        if action == "delete":
            if "id" not in options or len(options) != 1:
                raise InvalidMemory('Use MemoryWrite(action="delete", id=123).')
            return await self.delete(options["id"])
        raise InvalidMemory('Use action="create", "update" or "delete".')

    async def update(self, id: int, **changes: Unpack[PatchOptions]) -> Receipt:
        _validate_id(id)
        if not changes:
            raise InvalidMemory(
                'Supply summary or content, for example MemoryWrite(action="update", id=123, content="…").'
            )
        if "summary" in changes:
            _validate("summary", changes["summary"], SUMMARY_LIMIT)
        if "content" in changes:
            _validate("content", changes["content"], CONTENT_LIMIT)
        patch = Patch(summary=changes.get("summary"), content=changes.get("content"))
        document = await self._call_kernel("update", self._kernel.update(id, patch))
        if document is None:
            raise MemoryNotFound(_NOT_FOUND)
        receipt = _receipt(document, "update", id=id)
        if receipt.source == "trace":
            raise MemoryUnavailable("Invalid memory update result.")
        return receipt

    async def delete(self, id: int) -> int:
        _validate_id(id)
        deleted = await self._call_kernel("delete", self._kernel.delete(id))
        if deleted is False:
            raise MemoryNotFound(_NOT_FOUND)
        if deleted is not True:
            raise MemoryUnavailable("Invalid memory delete result.")
        return id
