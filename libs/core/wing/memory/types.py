"""Storage contract and public projections for cross-session memory."""

import re
from dataclasses import dataclass, field
from datetime import UTC, datetime, timedelta
from enum import Enum, auto
from typing import Annotated, ClassVar, Final, Literal, Protocol, TypedDict, get_args

from pydantic import BaseModel, ConfigDict, Field

Source = Literal["explicit", "dream", "trace"]
SOURCES: tuple[Source, ...] = get_args(Source)
SUMMARY_LIMIT = 240
CONTENT_LIMIT = 8192
SQLITE_MAX_INTEGER = (1 << 63) - 1
DEFAULT_LIMIT = 5
DEFAULT_OFFSET = 0
MIN_LIMIT = 1
MAX_LIMIT = 100
LIMIT_DESCRIPTION = (
    f"Number of summaries ({MIN_LIMIT}–{MAX_LIMIT}, default {DEFAULT_LIMIT})."
)
OFFSET_DESCRIPTION = (
    f"Nonnegative number of results to skip (default {DEFAULT_OFFSET})."
)

_EPOCH = datetime(1970, 1, 1, tzinfo=UTC)
_MICROSECOND = timedelta(microseconds=1)
_ZONED_TIME = re.compile(
    r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}"
    r"(?::[0-9]{2}(?:[.,][0-9]{1,6})?)?(?:Z|[+-](?:[01][0-9]|2[0-3])(?::?[0-5][0-9])?)"
)


def _parse_timestamp(value: str) -> datetime:
    if len(value) < 16 or value[10] != "T":
        raise ValueError("Expected an ISO date and time")
    return datetime.fromisoformat(value)


def timestamp_us(value: str | None, *, historical: bool = False) -> int | None:
    """Convert ISO time to epoch microseconds, allowing unknown or local history times."""
    if isinstance(value, str) and (historical or _ZONED_TIME.fullmatch(value)):
        try:
            instant = _parse_timestamp(value)
            if instant.tzinfo is not None:
                return (instant - _EPOCH) // _MICROSECOND
            if historical:
                return (instant.astimezone(UTC) - _EPOCH) // _MICROSECOND
        except (ValueError, OverflowError, OSError):
            pass
    if historical:
        return None
    raise InvalidMemory("Use an ISO timestamp with Z or a UTC offset.")


class InvalidMemory(ValueError):
    """The operation rejected input that the caller can correct."""


class MemoryNotFound(LookupError):
    """Missing and invisible IDs are indistinguishable."""


class MemoryTraceReadOnly(RuntimeError):
    """A mutation targeted a trace document."""


class MemoryUnavailable(RuntimeError):
    """Safe to report to callers without exposing document content."""


class MemoryBusy(MemoryUnavailable):
    """Storage contention blocked the operation before its document write began."""


class MemoryConflict(MemoryUnavailable):
    """An immutable trace coordinate was replayed with different data."""


class MemoryWriteUnconfirmed(MemoryUnavailable):
    """A write may have committed without a valid confirmation."""


class MemorySchemaError(MemoryUnavailable):
    """The on-disk schema is incompatible with the memory store."""


class MemoryTraceDisabled(MemoryUnavailable):
    """Trace maintenance is unavailable because history indexing is disabled."""


class MemoryTraceStateUnavailable(MemoryUnavailable):
    """Trace maintenance cannot read the source state safely."""


class MemoryTraceRootMismatch(MemoryUnavailable):
    """A repair named a history root other than the configured source root."""


class MemoryTraceSourceNotFound(MemoryUnavailable):
    """The requested history source is not known to the configured store."""


class MemoryTraceRepairInProgress(MemoryUnavailable):
    """A second repair cannot overlap the first repair or its reindex queue."""


class Origin(BaseModel):
    model_config = ConfigDict(frozen=True, extra="forbid", strict=True)
    session_id: str
    model_name: str
    workspace: str | None = None


class Receipt(BaseModel):
    model_config = ConfigDict(frozen=True, extra="forbid", strict=True)
    id: Annotated[int, Field(gt=0, le=SQLITE_MAX_INTEGER)]
    source: Source
    ts: str | None = None
    updated_at: str | None = None
    session_id: str | None = None
    workspace: str | None = None
    model_name: str | None = None
    message_uuid: str | None = None


class Hit(Receipt):
    summary: str


class Detail(Receipt):
    content: str
    summary: str | None = None
    segment: Annotated[int, Field(gt=0, le=SQLITE_MAX_INTEGER)] | None = None
    warnings: list[str] | None = None


class Page(BaseModel):
    model_config = ConfigDict(frozen=True, extra="forbid", strict=True)
    items: list[Hit]
    next_offset: int | None = None
    warnings: list[str] | None = None


@dataclass(frozen=True, kw_only=True)
class ExplicitNote:
    source: ClassVar[Literal["explicit"]] = "explicit"
    message_uuid: ClassVar[None] = None
    summary: str
    content: str
    ts: str
    session_id: str | None = None
    workspace: str | None = None
    model_name: str | None = None


@dataclass(frozen=True, kw_only=True)
class DreamNote:
    source: ClassVar[Literal["dream"]] = "dream"
    summary: str
    content: str
    ts: str
    session_id: str
    model_name: str
    message_uuid: str
    workspace: str | None = None


@dataclass(frozen=True, kw_only=True)
class TraceSegment:
    source: ClassVar[Literal["trace"]] = "trace"
    summary: ClassVar[None] = None
    history_root: str
    session_id: str
    message_uuid: str
    segment: int
    content: str
    ts: str | None = None
    workspace: str | None = None
    model_name: str | None = None


@dataclass(frozen=True)
class TraceIndexResult:
    id: int
    inserted: bool


@dataclass(frozen=True)
class TraceState:
    has_trace: bool
    has_paused_sources: bool


@dataclass(frozen=True, kw_only=True)
class TraceSourceStatus:
    history_root: str
    session_id: str
    state: Literal["healthy", "lagging", "paused", "retrying", "missing", "oversized"]
    reason: str | None
    cursor_offset: int
    pending_offset: int
    indexed_segments: int
    projection_version: int
    source_exists: bool


@dataclass(frozen=True, kw_only=True)
class TraceRepairPlan:
    history_root: str
    session_id: str
    trace_rows: int
    cursor_present: bool
    action: Literal["reset_and_reindex"]
    requires_confirmation: bool


@dataclass(frozen=True, kw_only=True)
class TraceRepairResult:
    plan: TraceRepairPlan
    executed: bool
    trace_rows_deleted: int
    cursor_deleted: bool
    queued: bool
    source_exists: bool


@dataclass(frozen=True, kw_only=True)
class Document:
    id: int
    source: Source
    content: str
    summary: str | None = None
    ts: str | None = None
    updated_at: str | None = None
    session_id: str | None = None
    workspace: str | None = None
    model_name: str | None = None
    message_uuid: str | None = None
    history_root: str | None = None
    segment: int | None = None

    def receipt(self) -> Receipt:
        return Receipt(
            id=self.id,
            source=self.source,
            ts=self.ts,
            updated_at=self.updated_at,
            session_id=self.session_id,
            workspace=self.workspace,
            model_name=self.model_name,
            message_uuid=self.message_uuid,
        )


@dataclass(frozen=True, kw_only=True)
class Patch:
    summary: str | None = None
    content: str | None = None


@dataclass(frozen=True, kw_only=True)
class Filters:
    """Intersect exact metadata and half-open original-time bounds. Unknown values cannot match an active filter."""

    sources: frozenset[Source] = frozenset(SOURCES)
    session_id: str | None = None
    workspace: str | None = None
    model_name: str | None = None
    message_uuid: str | None = None
    since_us: int | None = None
    until_us: int | None = None


@dataclass(frozen=True, kw_only=True)
class PageWindow:
    limit: int = DEFAULT_LIMIT
    offset: int = DEFAULT_OFFSET

    def __post_init__(self) -> None:
        if type(self.limit) is not int or not MIN_LIMIT <= self.limit <= MAX_LIMIT:
            raise InvalidMemory(
                f"limit must be an integer from {MIN_LIMIT} to {MAX_LIMIT}."
            )
        if type(self.offset) is not int or not 0 <= self.offset <= SQLITE_MAX_INTEGER:
            raise InvalidMemory(
                f"offset must be an integer from 0 to {SQLITE_MAX_INTEGER}."
            )


@dataclass(frozen=True, kw_only=True)
class Browse:
    text: str | None = None
    filters: Filters = field(default_factory=Filters)
    page: PageWindow = field(default_factory=PageWindow)


class Missing(Enum):
    VALUE = auto()


MISSING: Final = Missing.VALUE


class BrowseOptions(TypedDict, total=False):
    text: str
    sources: list[Source] | tuple[Source, ...] | set[Source] | frozenset[Source]
    session_id: str
    workspace: str
    model_name: str
    message_uuid: str
    since: str
    until: str
    limit: int
    offset: int


class PatchOptions(TypedDict, total=False):
    summary: str
    content: str


class WriteOptions(PatchOptions, total=False):
    id: int
    origin: Origin


class MemoryKernel(Protocol):
    async def create(self, note: ExplicitNote | DreamNote) -> Document:
        """Always allocate a new ID and return only after commit."""
        ...

    async def index_trace(self, segment: TraceSegment) -> TraceIndexResult:
        """Commit a new segment or report an identical replay. Changed data raises MemoryConflict."""
        ...

    async def browse(self, request: Browse) -> tuple[list[Hit], bool]:
        """Filter visible rows before ordering, deduplication and paging in a single read snapshot.

        Lists order by descending ts_us and ID. Search takes the earliest matching stage,
        then orders by BM25, source priority (explicit, dream, trace), descending ts_us,
        and ascending ID. Unknown times sort last. The bool reports another matching row.
        """
        ...

    async def get(self, id: int) -> Document | None:
        """Return one visible document. Paused trace sources are invisible in both read operations."""
        ...

    async def update(self, id: int, patch: Patch) -> Document | None:
        """Atomically replace the supplied note fields and the corresponding index entries.

        Preserve ID, source, origin and original time. Set updated_at only when text changes.
        Return None for absent IDs and raise MemoryTraceReadOnly for trace rows.
        """
        ...

    async def delete(self, id: int) -> bool:
        """Atomically remove the note and its index. Missing IDs return False. Trace raises MemoryTraceReadOnly."""
        ...

    async def trace_state(self) -> TraceState:
        """Report stored trace rows and paused sources even while collection is disabled."""
        ...
