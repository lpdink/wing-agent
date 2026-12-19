"""Storage contract and public projections for cross-session memory."""

from dataclasses import dataclass
from datetime import datetime
from typing import Literal, Protocol, overload

from pydantic import BaseModel, ConfigDict

Source = Literal["explicit", "dream", "trace"]
SUMMARY_LIMIT = 240
CONTENT_LIMIT = 8192


def is_memory_timestamp(value: object) -> bool:
    if not isinstance(value, str) or len(value) < 19 or value[10] != "T":
        return False
    try:
        datetime.fromisoformat(value)
    except ValueError:
        return False
    return True


class InvalidMemory(ValueError):
    """The operation rejected input that the caller can correct."""


class MemoryNotFound(LookupError):
    """Missing and invisible IDs are indistinguishable."""


class MemoryUnavailable(RuntimeError):
    """Safe to report to callers without exposing document content."""


class MemoryBusy(MemoryUnavailable):
    """Storage contention blocked the operation before its document write began."""


class MemoryConflict(MemoryUnavailable):
    """An immutable document ID was reused with different data."""


class Origin(BaseModel):
    model_config = ConfigDict(frozen=True, extra="forbid", strict=True)
    session_id: str
    model_name: str
    workspace: str | None = None


class Receipt(BaseModel):
    model_config = ConfigDict(frozen=True, extra="forbid", strict=True)
    id: str
    source: Source
    ts: str | None = None
    session_id: str | None = None
    message_uuid: str | None = None


class Hit(Receipt):
    summary: str


class Detail(Receipt):
    summary: str | None = None
    content: str


class QueryResult(BaseModel):
    items: list[Hit | Detail]
    warnings: list[str] | None = None


@dataclass(frozen=True, kw_only=True)
class Document:
    id: str
    source: Source
    content: str
    summary: str | None = None
    ts: str | None = None
    session_id: str | None = None
    message_uuid: str | None = None
    model_name: str | None = None
    workspace: str | None = None

    def receipt(self) -> Receipt:
        return Receipt(
            id=self.id,
            source=self.source,
            ts=self.ts,
            session_id=self.session_id,
            message_uuid=self.message_uuid,
        )


@dataclass(frozen=True)
class Search:
    text: str
    limit: int
    sources: frozenset[Source]


@dataclass(frozen=True)
class Lookup:
    id: str
    sources: frozenset[Source]


class MemoryKernel(Protocol):
    async def save(self, document: Document) -> None:
        """Return after durable, queryable commit. Identical replays succeed; other reuse raises MemoryConflict."""
        ...

    @overload
    async def query(self, request: Search) -> list[Hit]:
        """Return ordered hits within the requested limit and sources, or raise InvalidMemory for unusable terms."""
        ...

    @overload
    async def query(self, request: Lookup) -> Document | None:
        """Return the matching visible document, or None when missing or hidden."""
        ...
