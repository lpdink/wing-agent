"""Request bodies and the delete response for the gateway's memory endpoints."""

from typing import Annotated, get_args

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
