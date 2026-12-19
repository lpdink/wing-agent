"""Storage contract and public projections for cross-session memory."""

from dataclasses import dataclass
from typing import Literal, Protocol, overload

from pydantic import BaseModel, ConfigDict

Source = Literal["explicit", "dream", "trace"]
SUMMARY_LIMIT = 240
CONTENT_LIMIT = 8192


class InvalidMemory(ValueError):
    """The caller can correct the input using a public, content-free hint."""


class MemoryNotFound(LookupError):
    """Missing and invisible IDs are indistinguishable."""


class MemoryUnavailable(RuntimeError):
    """Safe to report to callers without exposing document content."""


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
    async def save(self, document: Document) -> None: ...

    @overload
    async def query(self, request: Search) -> list[Hit]: ...

    @overload
    async def query(self, request: Lookup) -> Document | None: ...
