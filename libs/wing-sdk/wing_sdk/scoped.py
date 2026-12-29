"""Wire types for tools offered by the owner of one WebSocket prompt."""

from dataclasses import dataclass
from typing import Any


@dataclass(frozen=True, slots=True)
class ScopedToolSpec:
    name: str
    input_schema: dict[str, Any]
    description: str = ""

    def to_dict(self) -> dict[str, Any]:
        spec = {"name": self.name, "input_schema": self.input_schema}
        if self.description:
            spec["description"] = self.description
        return spec


@dataclass(frozen=True, slots=True)
class ScopedToolCall:
    session_id: str
    request_id: str
    call_id: str
    name: str
    arguments: dict[str, Any]


@dataclass(frozen=True, slots=True)
class ToolCallCancel:
    call_id: str


def decode_scoped_rpc(frame: dict[str, Any]) -> ScopedToolCall | ToolCallCancel | None:
    """Ignore events and ordinary RPCs. Match calls to this socket's prompt before dispatch."""

    def required(key: str) -> str:
        value = frame.get(key)
        if not isinstance(value, str) or not value:
            raise ValueError(f"missing or invalid {key} in scoped tool RPC")
        return value

    if frame.get("type") == "tool_call_cancel":
        return ToolCallCancel(required("call_id"))
    if frame.get("type") != "tool_call_request":
        return None
    if "session_id" not in frame and "request_id" not in frame:
        return None
    arguments = frame.get("arguments")
    if not isinstance(arguments, dict):
        raise ValueError("expected an object for scoped tool arguments")
    return ScopedToolCall(
        required("session_id"),
        required("request_id"),
        required("call_id"),
        required("name"),
        arguments,
    )
