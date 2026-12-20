"""Structured tool result contract and executor failure semantics."""

from __future__ import annotations

from typing import Any

import pytest
import pytest_asyncio

from _support import make_tool, reset_event_bus
from wing.event import ToolCallResultEvent
from wing.event_bus import event_bus
from wing.hooks import hooks
from wing.schema import MediaRef, ToolCall, ToolOutput
from wing.schema import structured as structured_module
from wing.schema.structured import (
    STRUCTURED_CONTENT_MAX_BYTES,
    StructuredContentError,
    canonical_structured_bytes,
    validate_output_schema,
    validate_structured_content,
)


_SCHEMA = {
    "type": "object",
    "properties": {
        "entries": {
            "type": "array",
            "items": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "size": {"type": "integer"},
                },
                "required": ["name", "size"],
                "additionalProperties": False,
            },
        },
        "note": {"type": "null"},
    },
    "required": ["entries", "note"],
    "additionalProperties": False,
}


@pytest.mark.parametrize(
    "value",
    [[], "root", 1, True, None, {"value": float("nan")}, {"value": b"bytes"}],
)
def test_structured_content_requires_json_object(value: Any) -> None:
    with pytest.raises(StructuredContentError):
        canonical_structured_bytes(value)


def test_canonical_encoding_is_stable_and_ascii() -> None:
    encoded = canonical_structured_bytes({"z": "中文", "a": [1, None, True]})
    assert encoded == b'{"a":[1,null,true],"z":"\\u4e2d\\u6587"}'


def test_output_schema_subset_rejects_unsupported_keywords() -> None:
    with pytest.raises(StructuredContentError, match="unsupported keywords"):
        validate_output_schema(
            {"type": "object", "additionalProperties": False, "$ref": "#/x"}
        )


@pytest.mark.parametrize(
    "schema",
    [
        [],
        {"type": "wat"},
        {"type": "array"},
        {"type": "array", "items": {"type": "string", "items": {}}},
        {"type": "object", "additionalProperties": False, "enum": "bad"},
        {"type": "object", "additionalProperties": False, "enum": ["bad"]},
        {"type": "object", "properties": [], "additionalProperties": False},
        {"type": "object", "properties": {}, "additionalProperties": True},
        {
            "type": "object",
            "properties": {},
            "required": [1],
            "additionalProperties": False,
        },
        {
            "type": "object",
            "properties": {"x": {"type": "string"}},
            "required": ["x", "x"],
            "additionalProperties": False,
        },
        {
            "type": "object",
            "properties": {},
            "required": ["missing"],
            "additionalProperties": False,
        },
        {"type": "string", "properties": {}},
    ],
)
def test_output_schema_rejects_invalid_shapes(schema: Any) -> None:
    with pytest.raises(StructuredContentError):
        validate_output_schema(schema)


def test_schema_value_types_and_errors_are_checked() -> None:
    assert structured_module._schema_type_matches(True, "boolean")
    assert structured_module._schema_type_matches(1, "number")
    assert structured_module._schema_type_matches("x", "string")
    assert structured_module._schema_type_matches([], "array")
    assert structured_module._schema_type_matches({}, "object")
    assert not structured_module._schema_type_matches("x", "unknown")
    with pytest.raises(StructuredContentError, match="must be string"):
        canonical_structured_bytes(
            {"x": 1},
            {
                "type": "object",
                "properties": {"x": {"type": "string"}},
                "additionalProperties": False,
            },
        )
    with pytest.raises(StructuredContentError, match="allowed enum"):
        canonical_structured_bytes(
            {"x": "b"},
            {
                "type": "object",
                "properties": {"x": {"type": "string", "enum": ["a"]}},
                "additionalProperties": False,
            },
        )
    with pytest.raises(StructuredContentError, match="unsupported fields"):
        canonical_structured_bytes(
            {"x": 1},
            {"type": "object", "properties": {}, "additionalProperties": False},
        )


def test_nested_values_and_schema_are_validated() -> None:
    value = {"entries": [{"name": "a.txt", "size": 3}], "note": None}
    canonical_structured_bytes(value, _SCHEMA)
    with pytest.raises(StructuredContentError, match="missing required"):
        canonical_structured_bytes(
            {"entries": [], "note": None},
            {
                **_SCHEMA,
                "required": ["entries", "missing"],
            },
        )


def test_structured_content_budget_is_fixed() -> None:
    value = {"payload": "x" * STRUCTURED_CONTENT_MAX_BYTES}
    with pytest.raises(StructuredContentError, match="exceeds 262144-byte limit"):
        validate_structured_content(value)


@pytest.fixture(autouse=True)
def cleanup_globals():
    reset_event_bus()
    hooks.clear()
    yield
    reset_event_bus()
    hooks.clear()


@pytest_asyncio.fixture
async def agent():
    from wing.runtime import WingRuntime

    session = WingRuntime().create_session()
    try:
        yield session.agent
    finally:
        await session.agent.shutdown()


@pytest.mark.asyncio
async def test_invalid_structured_result_discards_success_text_and_media(
    agent: Any,
) -> None:
    events: list[ToolCallResultEvent] = []
    event_bus.subscribe(
        lambda event: (
            events.append(event) if isinstance(event, ToolCallResultEvent) else None
        )
    )

    async def bad_tool() -> ToolOutput:
        return ToolOutput(
            content="this must not survive",
            structured_content={"entries": [{"name": "a.txt"}]},
            media=[MediaRef(id="a" * 64, mime="image/png", bytes=1, width=1, height=1)],
        )

    agent._executor._tools = {
        "ReadManifest": make_tool(
            "ReadManifest", bad_tool, params=[], output_schema=_SCHEMA
        )
    }
    result = await agent._executor.execute(
        [ToolCall(id="call-1", name="ReadManifest", arguments={})], agent.model
    )

    assert result[0].tool_success is False
    assert result[0].structured_content is None
    assert "this must not survive" not in result[0].content
    assert "missing required fields" in result[0].content
    assert result[0].media is None
    assert events[0].structured_content is None
    assert events[0].tool_media == []


@pytest.mark.asyncio
async def test_executor_rejects_over_budget_structured_result(agent: Any) -> None:
    async def oversized_tool() -> ToolOutput:
        return ToolOutput(
            content="success text",
            structured_content={"payload": "x" * STRUCTURED_CONTENT_MAX_BYTES},
        )

    agent._executor._tools = {
        "ReadManifest": make_tool("ReadManifest", oversized_tool, params=[])
    }
    result = await agent._executor.execute(
        [ToolCall(id="call-1", name="ReadManifest", arguments={})], agent.model
    )

    assert result[0].tool_success is False
    assert result[0].structured_content is None
    assert "exceeds 262144-byte limit" in result[0].content
    assert "success text" not in result[0].content


@pytest.mark.asyncio
async def test_valid_structured_result_survives_content_truncation(
    agent: Any, _isolate_config: Any
) -> None:
    _isolate_config.tool_result_truncate.max_length = 12

    async def good_tool() -> ToolOutput:
        return ToolOutput(
            content="a long human-readable result",
            structured_content={
                "entries": [{"name": "a.txt", "size": 3}],
                "note": None,
            },
        )

    agent._executor._tools = {
        "ReadManifest": make_tool(
            "ReadManifest", good_tool, params=[], output_schema=_SCHEMA
        )
    }
    result = await agent._executor.execute(
        [ToolCall(id="call-1", name="ReadManifest", arguments={})], agent.model
    )

    assert result[0].tool_success is True
    assert result[0].structured_content == {
        "entries": [{"name": "a.txt", "size": 3}],
        "note": None,
    }
    assert "truncated" in result[0].content
