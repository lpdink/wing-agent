"""Validation, attribution and visibility shared by all memory consumers."""

from __future__ import annotations

import asyncio
import logging
import secrets
from collections.abc import AsyncGenerator
from contextlib import asynccontextmanager
from datetime import datetime

from wing.common.utils import is_utf8_encodable, is_valid_session_id
from wing.memory.types import (
    CONTENT_LIMIT,
    SUMMARY_LIMIT,
    Detail,
    Document,
    Hit,
    InvalidMemory,
    Lookup,
    MemoryConflict,
    MemoryKernel,
    MemoryNotFound,
    MemoryUnavailable,
    Origin,
    QueryResult,
    Receipt,
    Search,
    Source,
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
    if value.session_id is not None:
        if not is_valid_session_id(value.session_id) or not value.session_id.strip():
            raise InvalidMemory("Invalid origin session_id.")
    if value.ts is not None:
        _validate("ts", value.ts)
    if value.message_uuid is not None:
        _validate("message_uuid", value.message_uuid)


def _validate_document_text(document: Document) -> None:
    if document.source == "trace":
        if document.summary is not None:
            raise InvalidMemory("Trace documents do not store a summary.")
        _validate("content", document.content, CONTENT_LIMIT)
    else:
        validate_note(document.summary or "", document.content)


@asynccontextmanager
async def _kernel_operation(operation: str, timeout: float) -> AsyncGenerator[None]:
    try:
        async with asyncio.timeout(timeout):
            yield
    except TimeoutError:
        detail = "Memory operation timed out."
        if operation == "save":
            detail += " Check by searching before saving again."
        raise TimeoutError(detail) from None
    except MemoryConflict:
        logger.warning("Memory %s encountered an ID conflict", operation)
        raise MemoryConflict("Memory ID conflicts with an existing record.") from None
    except Exception as exc:
        if operation == "search" and isinstance(exc, InvalidMemory):
            raise
        logger.warning("Memory %s failed (%s)", operation, type(exc).__name__)
        raise MemoryUnavailable("Memory storage is unavailable.") from None


class MemoryService:
    def __init__(self, kernel: MemoryKernel, *, index_history: bool = False) -> None:
        self._kernel = kernel
        self._sources: frozenset[Source] = frozenset({"explicit", "dream"})
        self.trace_warnings: list[str] = []
        if index_history:
            self._sources = frozenset({"explicit", "dream", "trace"})
            self.trace_warnings = ["轨迹索引尚未追平"]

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
        _validate_metadata(document)
        if document.source not in self._sources:
            raise InvalidMemory("Memory source disabled.")
        _validate_document_text(document)
        if document.session_id is None and (
            document.source == "dream"
            or document.model_name is not None
            or document.workspace is not None
        ):
            raise InvalidMemory("Invalid origin session_id.")
        if document.model_name is not None or (
            document.source != "trace" and document.session_id is not None
        ):
            _validate("model_name", document.model_name)
        if document.workspace is not None:
            _validate("workspace", document.workspace)
        receipt = document.receipt()
        async with _kernel_operation("save", _SAVE_TIMEOUT):
            if await self._kernel.save(document) is not None:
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
            items = [await self._lookup(id)]
        else:
            assert text is not None
            _validate("text", text, 512)
            items = await self._search(text, limit)
        warnings = self.trace_warnings if "trace" in self._sources else []
        return QueryResult(items=[*items], warnings=warnings or None)

    async def _lookup(self, id: str) -> Detail:
        async with _kernel_operation("lookup", _QUERY_TIMEOUT):
            document = await self._kernel.query(Lookup(id, self._sources))
        if document is None:
            raise MemoryNotFound("Memory not found.")
        if not isinstance(document, Document):
            raise MemoryUnavailable("Invalid memory lookup result.")
        if document.source == "trace" and "trace" not in self._sources:
            raise MemoryNotFound("Memory not found.")
        try:
            if document.source not in self._sources or document.id != id:
                raise InvalidMemory("Unexpected memory source or ID.")
            _validate_metadata(document)
            _validate_document_text(document)
            return Detail(
                **document.receipt().model_dump(),
                summary=document.summary,
                content=document.content,
            )
        except (AttributeError, TypeError, ValueError):
            raise MemoryUnavailable("Invalid memory lookup result.") from None

    async def _search(self, text: str, limit: int) -> list[Hit]:
        async with _kernel_operation("search", _QUERY_TIMEOUT):
            hits = await self._kernel.query(Search(text, limit, self._sources))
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
