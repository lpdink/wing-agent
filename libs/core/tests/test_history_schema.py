"""历史出网条目的生成 schema 契约（HTTP 历史与 WS 快照共用 HistoryMessage）。

钉住三件事：历史条目 schema 声明 sender 的六值与可缺席性；入站请求体没有
sender（发送方由后端推导/盖章，客户端冒充不了机器种类）；serialize_message
的输出键集与 HistoryMessage 的声明一致（投影与契约不漂移）。
"""

from pydantic import BaseModel

from wing.event import SyncSessionEvent
from wing.gateway.protocol.session import SendMessageRequest, SessionGetResponse
from wing.gateway.protocol.ws import ClientRequest
from wing.schema import HistoryMessage, MediaRef, Message
from wing.session import serialize_message

_SENDERS = {"user", "agent", "wake", "system", "compaction", "mixed"}


def _history_item_schema(model: type[BaseModel]) -> dict:
    schema = model.model_json_schema(mode="validation")
    items = schema["properties"]["messages"]["items"]
    return (
        schema["$defs"][items["$ref"].rsplit("/", 1)[-1]] if "$ref" in items else items
    )


def test_history_schemas_declare_sender_values_and_optionality() -> None:
    for model in (SessionGetResponse, SyncSessionEvent):
        item = _history_item_schema(model)
        sender = item["properties"]["sender"]
        assert set(sender["enum"]) == _SENDERS, model.__name__
        assert "sender" not in item.get("required", []), model.__name__
        assert "origin_session_id" in item["properties"], model.__name__


def test_inbound_requests_have_no_sender_field() -> None:
    for model in (SendMessageRequest, ClientRequest):
        schema = model.model_json_schema(mode="validation")
        assert "sender" not in schema["properties"], model.__name__


def test_serialize_message_keys_match_the_declared_shape() -> None:
    declared = set(HistoryMessage.__annotations__)
    msg = Message(
        role="user",
        content="hello",
        uuid="u1",
        ts="2026-01-01T00:00:00",
        media=[MediaRef(id="a" * 64, mime="image/png", bytes=1, width=1, height=1)],
        origin_session_id="source",
        sender="agent",
        tool_call_id="call_1",
    )
    projected = serialize_message(msg)
    assert set(projected) <= declared
    assert set(projected) == {
        "role",
        "content",
        "uuid",
        "ts",
        "media",
        "origin_session_id",
        "sender",
        "tool_call_id",
    }
    # 缺席键不写：最小投影只有三个恒在键。
    minimal = serialize_message(Message(role="user", content="x"))
    assert set(minimal) == {"role", "content", "uuid"}
