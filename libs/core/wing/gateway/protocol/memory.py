"""Request bodies and the delete response for the gateway's memory endpoints."""

from typing import Annotated

from pydantic import AfterValidator, BaseModel, ConfigDict, Field
from pydantic.json_schema import SkipJsonSchema

from wing.memory.types import Origin, Source


def _require_value[T](value: T | None) -> T:
    if value is None:
        raise ValueError("omit unused fields")
    return value


type _Omittable[T] = Annotated[T | SkipJsonSchema[None], AfterValidator(_require_value)]


class _OriginInput(Origin):
    workspace: _Omittable[str] = Field(default_factory=lambda: None)


class _MemoryRequest(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)


class MemoryCreateRequest(_MemoryRequest):
    summary: str
    content: str
    origin: _Omittable[_OriginInput] = Field(default_factory=lambda: None)


class MemoryListRequest(_MemoryRequest):
    sources: _Omittable[list[Source]] = Field(default_factory=lambda: None)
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
