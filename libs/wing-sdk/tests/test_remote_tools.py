"""Normal remote tool wire frames and full-schema declarations."""

import json
from pathlib import Path

from wing_sdk.schema import RemoteToolSpec


def test_go_remote_tool_frames_are_unscoped():
    root = Path(__file__).resolve().parents[3]
    fixture = root / "crates/wing/tests/fixtures/wire_remote_tools.jsonl"
    call, cancel = map(json.loads, fixture.read_text().splitlines())
    assert call["type"] == "tool_call_request"
    assert "session_id" not in call and "request_id" not in call
    assert call["call_id"] and call["name"] and isinstance(call["arguments"], dict)
    assert cancel == {"type": "tool_call_cancel", "call_id": call["call_id"]}


def test_remote_tool_spec_carries_full_input_schema():
    schema = {"type": "object", "properties": {"n": {"const": 9007199254740993}}}
    spec = RemoteToolSpec(
        name="Echo", description="echo", llm_name="EchoLLM", input_schema=schema
    )
    assert spec.to_dict() == {
        "name": "Echo",
        "description": "echo",
        "llm_name": "EchoLLM",
        "input_schema": schema,
    }
