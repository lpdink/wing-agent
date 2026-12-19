"""Validation, attribution and visibility shared by all memory consumers."""

from __future__ import annotations

import asyncio
import logging
import secrets
from collections.abc import Coroutine
from datetime import datetime
from typing import Any, Literal

from wing.common.utils import is_utf8_encodable, is_valid_session_id
from wing.memory.types import (
    CONTENT_LIMIT,
    SUMMARY_LIMIT,
    Detail,
    Document,
    Hit,
    InvalidMemory,
    Lookup,
    MemoryBusy,
    MemoryConflict,
    MemoryKernel,
    MemoryNotFound,
    MemoryUnavailable,
    Origin,
    QueryResult,
    Receipt,
    Search,
    Source,
    is_memory_timestamp,
)

logger = logging.getLogger(__name__)

_SAVE_TIMEOUT = 30
_QUERY_TIMEOUT = 10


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


def validate_note(summary: str, content: str) -> None:
    _validate("summary", summary, SUMMARY_LIMIT)
    _validate("content", content, CONTENT_LIMIT)


def _validate_metadata(value: Document | Receipt) -> None:
    _validate("id", value.id, 128)
    if (
        value.session_id is not None
        or value.source != "explicit"
        or value.message_uuid is not None
    ):
        if not is_valid_session_id(value.session_id):
            raise InvalidMemory("Invalid origin session_id.")
    if value.ts is None:
        if value.source != "trace":
            raise InvalidMemory("ts is required for explicit and dream records.")
    elif not is_memory_timestamp(value.ts):
        raise InvalidMemory("ts must be an ISO timestamp.")
    if value.message_uuid is not None or value.source == "dream":
        _validate("message_uuid", value.message_uuid)


def _validate_document(document: Document) -> None:
    _validate_metadata(document)
    if document.source == "trace":
        if document.summary is not None:
            raise InvalidMemory("Trace documents do not store a summary.")
        _validate("content", document.content, CONTENT_LIMIT)
    else:
        validate_note(document.summary or "", document.content)
    if document.session_id is None and (
        document.model_name is not None or document.workspace is not None
    ):
        raise InvalidMemory("Invalid origin session_id.")
    if document.model_name is not None or (
        document.source != "trace" and document.session_id is not None
    ):
        _validate("model_name", document.model_name)
    if document.workspace is not None:
        _validate("workspace", document.workspace)


class MemoryService:
    def __init__(self, kernel: MemoryKernel, *, index_history: bool = False) -> None:
        self._kernel = kernel
        self._kernel_tasks: set[asyncio.Task[object]] = set()
        self._sources: frozenset[Source] = frozenset({"explicit", "dream"})
        self._trace_warnings: tuple[str, ...] = ()
        if index_history:
            self._sources = frozenset({"explicit", "dream", "trace"})
            self._trace_warnings = ("轨迹索引尚未追平",)

    @property
    def trace_warnings(self) -> list[str]:
        """Snapshot of the warnings published by the history indexer."""
        return list(self._trace_warnings)

    @trace_warnings.setter
    def trace_warnings(self, warnings: list[str]) -> None:
        self._trace_warnings = tuple(warnings)

    async def _call_kernel[T](
        self,
        operation: Literal["save", "search", "lookup"],
        call: Coroutine[Any, Any, T],
        timeout: float,
    ) -> T:
        task = asyncio.create_task(call)
        self._kernel_tasks.add(task)
        task.add_done_callback(self._finish_kernel_call)
        try:
            # The caller's deadline also applies while an adapter handles cancellation.
            done, _ = await asyncio.wait({task}, timeout=timeout)
            if not done:
                raise TimeoutError
            return task.result()
        except MemoryBusy:
            detail = "Memory storage is busy."
            if operation == "save":
                detail += " This save did not commit."
            raise MemoryBusy(f"{detail} Retry shortly.") from None
        except TimeoutError:
            detail = "Memory operation timed out."
            if operation == "save":
                detail += " Check by searching before saving again."
            raise TimeoutError(detail) from None
        except Exception as exc:
            if operation == "search" and isinstance(exc, InvalidMemory):
                raise InvalidMemory(
                    "Use a more specific search term or shorten the memory query."
                ) from None
            if operation == "save" and isinstance(exc, MemoryConflict):
                logger.warning("Memory save encountered an ID conflict")
                raise MemoryConflict(
                    "Memory ID conflicts with an existing record."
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

    async def save_explicit(
        self, *, summary: str, content: str, origin: Origin | None = None
    ) -> Receipt:
        document = Document(
            id="m_" + secrets.token_urlsafe(16),
            source="explicit",
            ts=datetime.now().isoformat(),
            summary=summary,
            content=content,
            session_id=origin.session_id if origin else None,
            model_name=origin.model_name if origin else None,
            workspace=origin.workspace if origin else None,
        )
        return await self.save(document)

    async def save(self, document: Document) -> Receipt:
        if not isinstance(document.source, str) or document.source not in self._sources:
            raise InvalidMemory("Memory source disabled.")
        _validate_document(document)
        receipt = document.receipt()
        result = await self._call_kernel(
            "save", self._kernel.save(document), _SAVE_TIMEOUT
        )
        if result is not None:
            raise MemoryUnavailable("Invalid memory save result.")
        return receipt

    async def query(
        self, *, text: str | None = None, id: str | None = None, limit: int = 5
    ) -> QueryResult:
        if (text is None) == (id is None):
            raise InvalidMemory(
                'Supply either text or id. To open a hit, use MemoryQuery(id="m_…").'
            )
        if type(limit) is not int or not 1 <= limit <= 10:
            raise InvalidMemory("limit must be an integer from 1 to 10.")
        if id is not None:
            _validate("id", id, 128)
            detail = await self._lookup(id)
            warnings = self.trace_warnings if detail.source == "trace" else None
            return QueryResult(items=[detail], warnings=warnings or None)
        assert text is not None
        _validate("text", text, 512)
        hits = await self._search(text, limit)
        warnings = self.trace_warnings if "trace" in self._sources else None
        return QueryResult(items=[*hits], warnings=warnings or None)

    async def _lookup(self, id: str) -> Detail:
        document = await self._call_kernel(
            "lookup", self._kernel.query(Lookup(id, self._sources)), _QUERY_TIMEOUT
        )
        if document is None:
            raise MemoryNotFound("Memory not found.")
        if not isinstance(document, Document) or document.id != id:
            raise MemoryUnavailable("Invalid memory lookup result.")
        if document.source == "trace" and "trace" not in self._sources:
            raise MemoryNotFound("Memory not found.")
        try:
            if document.source not in self._sources:
                raise InvalidMemory("Unexpected memory source.")
            _validate_document(document)
            return Detail(
                id=document.id,
                source=document.source,
                ts=document.ts,
                session_id=document.session_id,
                message_uuid=document.message_uuid,
                summary=document.summary,
                content=document.content,
            )
        except (AttributeError, TypeError, ValueError):
            raise MemoryUnavailable("Invalid memory lookup result.") from None

    async def _search(self, text: str, limit: int) -> list[Hit]:
        hits = await self._call_kernel(
            "search",
            self._kernel.query(Search(text, limit, self._sources)),
            _QUERY_TIMEOUT,
        )
        if not isinstance(hits, list) or len(hits) > limit:
            raise MemoryUnavailable("Invalid memory search result.")
        seen: set[str] = set()
        for hit in hits:
            if type(hit) is not Hit:
                raise MemoryUnavailable("Invalid memory search result.")
            try:
                _validate_metadata(hit)
                _validate("summary", hit.summary, SUMMARY_LIMIT)
                if hit.source not in self._sources or hit.id in seen:
                    raise InvalidMemory("Unexpected memory source or ID.")
            except (AttributeError, TypeError, InvalidMemory):
                raise MemoryUnavailable("Invalid memory search result.") from None
            seen.add(hit.id)
        return hits
