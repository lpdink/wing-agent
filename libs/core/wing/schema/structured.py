"""Validation and canonical encoding for structured tool results."""

from __future__ import annotations

import json
import math
from typing import Any

STRUCTURED_CONTENT_MAX_BYTES = 262_144
_SCHEMA_KEYS = frozenset(
    {"type", "properties", "required", "items", "additionalProperties", "enum"}
)
_SCHEMA_TYPES = frozenset(
    {"object", "array", "string", "integer", "number", "boolean", "null"}
)


class StructuredContentError(ValueError):
    """A tool result is outside the structured-content contract."""


def _check_json_value(value: Any, path: str) -> None:
    if value is None or isinstance(value, str) or isinstance(value, bool):
        return
    if isinstance(value, int):
        return
    if isinstance(value, float):
        if not math.isfinite(value):
            raise StructuredContentError(f"{path} contains a non-finite number")
        return
    if isinstance(value, list):
        for index, item in enumerate(value):
            _check_json_value(item, f"{path}[{index}]")
        return
    if isinstance(value, dict):
        for key, item in value.items():
            if not isinstance(key, str):
                raise StructuredContentError(f"{path} has a non-string object key")
            _check_json_value(item, f"{path}.{key}")
        return
    raise StructuredContentError(
        f"{path} contains unsupported JSON value {type(value).__name__}"
    )


def _schema_type_matches(value: Any, schema_type: str) -> bool:
    if schema_type == "null":
        return value is None
    if schema_type == "boolean":
        return isinstance(value, bool)
    if schema_type == "integer":
        return isinstance(value, int) and not isinstance(value, bool)
    if schema_type == "number":
        return (isinstance(value, int) and not isinstance(value, bool)) or isinstance(
            value, float
        )
    if schema_type == "string":
        return isinstance(value, str)
    if schema_type == "array":
        return isinstance(value, list)
    if schema_type == "object":
        return isinstance(value, dict)
    return False


def _validate_schema(schema: Any, path: str, *, root: bool = False) -> None:
    if not isinstance(schema, dict):
        raise StructuredContentError(f"{path} must be an object")
    unknown = set(schema) - _SCHEMA_KEYS
    if unknown:
        raise StructuredContentError(
            f"{path} contains unsupported keywords: {', '.join(sorted(unknown))}"
        )
    schema_type = schema.get("type")
    if schema_type not in _SCHEMA_TYPES:
        raise StructuredContentError(f"{path}.type must be a supported JSON type")
    if root and schema_type != "object":
        raise StructuredContentError("output_schema root type must be object")

    if "enum" in schema:
        values = schema["enum"]
        if not isinstance(values, list):
            raise StructuredContentError(f"{path}.enum must be an array")
        for value in values:
            _check_json_value(value, f"{path}.enum")
            if not _schema_type_matches(value, schema_type):
                raise StructuredContentError(
                    f"{path}.enum contains a value incompatible with {schema_type}"
                )

    if schema_type == "object":
        properties = schema.get("properties", {})
        if not isinstance(properties, dict) or not all(
            isinstance(key, str) for key in properties
        ):
            raise StructuredContentError(f"{path}.properties must be an object map")
        if schema.get("additionalProperties") is not False:
            raise StructuredContentError(f"{path}.additionalProperties must be false")
        required = schema.get("required", [])
        if not isinstance(required, list) or not all(
            isinstance(key, str) for key in required
        ):
            raise StructuredContentError(f"{path}.required must be an array of strings")
        if len(required) != len(set(required)):
            raise StructuredContentError(f"{path}.required contains duplicates")
        missing = set(required) - set(properties)
        if missing:
            raise StructuredContentError(
                f"{path}.required references unknown fields: {', '.join(sorted(missing))}"
            )
        for key, child in properties.items():
            _validate_schema(child, f"{path}.properties.{key}")
    elif (
        "properties" in schema
        or "required" in schema
        or "additionalProperties" in schema
    ):
        raise StructuredContentError(
            f"{path} has object keywords but type is {schema_type}"
        )

    if schema_type == "array":
        if "items" not in schema:
            raise StructuredContentError(f"{path}.items is required for arrays")
        _validate_schema(schema["items"], f"{path}.items")
    elif "items" in schema:
        raise StructuredContentError(f"{path}.items requires type array")


def validate_output_schema(schema: dict[str, Any]) -> dict[str, Any]:
    """Validate and return the supported output-schema subset."""
    _validate_schema(schema, "output_schema", root=True)
    return schema


def _validate_value(value: Any, schema: dict[str, Any], path: str) -> None:
    schema_type = schema["type"]
    if not _schema_type_matches(value, schema_type):
        raise StructuredContentError(f"{path} must be {schema_type}")
    if "enum" in schema and value not in schema["enum"]:
        raise StructuredContentError(f"{path} is not an allowed enum value")
    if schema_type == "object":
        properties = schema.get("properties", {})
        missing = set(schema.get("required", [])) - set(value)
        if missing:
            raise StructuredContentError(
                f"{path} is missing required fields: {', '.join(sorted(missing))}"
            )
        unknown = set(value) - set(properties)
        if unknown:
            raise StructuredContentError(
                f"{path} has unsupported fields: {', '.join(sorted(unknown))}"
            )
        for key, item in value.items():
            _validate_value(item, properties[key], f"{path}.{key}")
    elif schema_type == "array":
        for index, item in enumerate(value):
            _validate_value(item, schema["items"], f"{path}[{index}]")


def canonical_structured_bytes(
    value: Any, schema: dict[str, Any] | None = None
) -> bytes:
    """Validate a structured object and return its canonical JSON bytes."""
    if not isinstance(value, dict):
        raise StructuredContentError("root value must be an object")
    _check_json_value(value, "structured_content")
    if schema is not None:
        _validate_value(value, schema, "structured_content")
    try:
        return json.dumps(
            value,
            ensure_ascii=True,
            allow_nan=False,
            sort_keys=True,
            separators=(",", ":"),
        ).encode("utf-8")
    except (TypeError, ValueError) as exc:
        raise StructuredContentError(f"canonical JSON encoding failed: {exc}") from exc


def validate_structured_content(
    value: Any, schema: dict[str, Any] | None = None
) -> bytes:
    """Validate value and return its canonical bytes when within budget."""
    encoded = canonical_structured_bytes(value, schema)
    if len(encoded) > STRUCTURED_CONTENT_MAX_BYTES:
        raise StructuredContentError(
            f"canonical JSON is {len(encoded)} bytes, exceeds "
            f"{STRUCTURED_CONTENT_MAX_BYTES}-byte limit"
        )
    return encoded
