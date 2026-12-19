"""Request bodies for the gateway's memory endpoints."""

from pydantic import BaseModel, ConfigDict, field_validator

from wing.memory.types import Origin


class MemorySaveRequest(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    summary: str
    content: str
    origin: Origin | None = None

    @field_validator("origin")
    @classmethod
    def reject_null_origin(cls, origin: Origin | None) -> Origin:
        if origin is None:
            raise ValueError("omit origin when it is unknown")
        if origin.workspace is None and "workspace" in origin.model_fields_set:
            raise ValueError("omit origin.workspace when it is unknown")
        return origin


class MemoryQueryRequest(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    text: str | None = None
    id: str | None = None
    limit: int = 5

    @field_validator("text", "id")
    @classmethod
    def reject_null_selector(cls, value: str | None) -> str:
        if value is None:
            raise ValueError("omit unused query fields")
        return value
