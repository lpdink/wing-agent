"""Validation, attribution and visibility shared by all memory consumers."""

from __future__ import annotations

import asyncio
import secrets
from datetime import datetime

from wing.common.utils import is_utf8_encodable, is_valid_session_id
from wing.memory.types import (
    CONTENT_LIMIT,
    SUMMARY_LIMIT,
    Detail,
    Document,
    InvalidMemory,
    Lookup,
    MemoryKernel,
    MemoryNotFound,
    MemoryUnavailable,
    Origin,
    QueryResult,
    Receipt,
    Search,
    Source,
)


def _validate(field: str, value: str, limit: int | None = None) -> None:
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
        _validate("id", document.id, 128)
        if document.source not in self._sources:
            raise InvalidMemory("Memory source disabled.")
        if document.source == "trace":
            _validate("content", document.content, CONTENT_LIMIT)
        else:
            validate_note(document.summary or "", document.content)
            if document.source == "dream" or document.session_id is not None:
                if (
                    not is_valid_session_id(document.session_id)
                    or not (document.session_id or "").strip()
                ):
                    raise InvalidMemory("Invalid origin session_id.")
                _validate("model_name", document.model_name or "")
                if document.workspace is not None:
                    _validate("workspace", document.workspace)
        async with asyncio.timeout(30):
            await self._kernel.save(document)
        return document.receipt()

    async def query(
        self, *, text: str | None = None, id: str | None = None, limit: int = 5
    ) -> QueryResult:
        if (text is None) == (id is None):
            raise InvalidMemory(
                'Supply either text or id. To open a hit, use MemoryQuery(id="m_…").'
            )
        if type(limit) is not int or not 1 <= limit <= 10:
            raise InvalidMemory("limit must be an integer from 1 to 10.")
        async with asyncio.timeout(10):
            if id is not None:
                _validate("id", id, 128)
                document = await self._kernel.query(Lookup(id, self._sources))
                if (
                    document is None
                    or document.source not in self._sources
                    or document.id != id
                ):
                    raise MemoryNotFound("Memory not found.")
                detail = Detail(
                    **document.receipt().model_dump(),
                    summary=document.summary,
                    content=document.content,
                )
                return QueryResult(items=[detail], warnings=self.trace_warnings or None)
            assert text is not None
            _validate("text", text, 512)
            hits = await self._kernel.query(Search(text, limit, self._sources))
            if any(hit.source not in self._sources for hit in hits):
                raise MemoryUnavailable("Unexpected memory source.")
            return QueryResult(items=[*hits], warnings=self.trace_warnings or None)
