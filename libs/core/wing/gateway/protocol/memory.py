"""Request bodies and the delete response for the gateway's memory endpoints."""

from typing import Annotated, Literal, get_args

from pydantic import (
    BaseModel,
    BeforeValidator,
    ConfigDict,
    Field,
    GetCoreSchemaHandler,
    GetPydanticSchema,
)
from pydantic_core import CoreSchema

from wing.memory.types import SOURCES, Origin


def _require_value[T](value: T | None) -> T:
    if value is None:
        raise ValueError("omit unused fields")
    return value


def _provided_schema(value_type: object, handler: GetCoreSchemaHandler) -> CoreSchema:
    provided, _ = get_args(value_type)
    return handler.generate_schema(provided)


# None is an internal default for absence. Validate a supplied value only against T.
type _Omittable[T] = Annotated[
    T | None, GetPydanticSchema(_provided_schema), BeforeValidator(_require_value)
]
type _SourceInput = Annotated[str, Field(json_schema_extra={"enum": list(SOURCES)})]


class _OriginInput(Origin):
    workspace: _Omittable[str] = Field(default_factory=lambda: None)


class _MemoryRequest(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)


class MemoryCreateRequest(_MemoryRequest):
    summary: str
    content: str
    origin: _Omittable[_OriginInput] = Field(default_factory=lambda: None)


class MemoryListRequest(_MemoryRequest):
    sources: _Omittable[list[_SourceInput]] = Field(default_factory=lambda: None)
    session_id: _Omittable[str] = Field(default_factory=lambda: None)
    workspace: _Omittable[str] = Field(default_factory=lambda: None)
    model_name: _Omittable[str] = Field(default_factory=lambda: None)
    message_uuid: _Omittable[str] = Field(default_factory=lambda: None)
    since: _Omittable[str] = Field(default_factory=lambda: None)
    until: _Omittable[str] = Field(default_factory=lambda: None)
    limit: _Omittable[int] = Field(default_factory=lambda: None)
    offset: _Omittable[int] = Field(default_factory=lambda: None)


class MemorySearchRequest(MemoryListRequest):
    text: str


class MemoryUpdateRequest(_MemoryRequest):
    summary: _Omittable[str] = Field(default_factory=lambda: None)
    content: _Omittable[str] = Field(default_factory=lambda: None)


class MemoryDeleteResponse(BaseModel):
    id: int


class TraceSourceStatusResponse(BaseModel):
    history_root: str
    session_id: str
    state: Literal["healthy", "lagging", "paused", "retrying", "missing", "oversized"]
    reason: str | None = None
    cursor_offset: int
    pending_offset: int
    indexed_segments: int
    projection_version: int
    source_exists: bool


class TraceStatusResponse(BaseModel):
    source: Literal["trace"] = "trace"
    items: list[TraceSourceStatusResponse]
    next_session_id: str | None = None


class MemoryTraceRepairRequest(_MemoryRequest):
    history_root: str | None = None
    session_id: str
    confirm: bool = False
    dry_run: bool = True


class TraceRepairResponse(BaseModel):
    history_root: str
    session_id: str
    trace_rows: int
    cursor_present: bool
    action: Literal["reset_and_reindex"]
    requires_confirmation: bool
    executed: bool
    trace_rows_deleted: int
    cursor_deleted: bool
    queued: bool
    source_exists: bool
