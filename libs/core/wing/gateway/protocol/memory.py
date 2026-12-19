"""Request bodies for the gateway's memory endpoints."""

from pydantic import BaseModel, ConfigDict, Field, field_validator
from pydantic.json_schema import SkipJsonSchema

from wing.memory.types import Origin


class _OriginInput(Origin):
    """Request schema for the shared origin."""

    workspace: str | SkipJsonSchema[None] = Field(default_factory=lambda: None)


class MemorySaveRequest(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    summary: str
    content: str
    origin: Origin | None = Field(default_factory=lambda: None)

    @field_validator("origin", mode="before", json_schema_input_type=_OriginInput)
    @classmethod
    def validate_origin(cls, value: object) -> Origin:
        origin = Origin.model_validate(value)
        if origin.workspace is None and "workspace" in origin.model_fields_set:
            raise ValueError("omit origin.workspace when it is unknown")
        return origin


class MemoryQueryRequest(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    text: str | None = Field(default_factory=lambda: None)
    id: str | None = Field(default_factory=lambda: None)
    limit: int = 5

    @field_validator("text", "id", mode="before", json_schema_input_type=str)
    @classmethod
    def reject_null_selector(cls, value: object) -> object:
        if value is None:
            raise ValueError("omit unused query fields")
        return value
