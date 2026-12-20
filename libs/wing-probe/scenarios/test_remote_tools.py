"""远程工具全链路场景：注册 → 调用 → 结果回灌 → 断连三面。

远程工具是"工具不必跑在 gateway 进程内"的**唯一整机证据**：
`RemoteToolManager` 为每个注册工具构造绑定 client_id 的 dispatch 闭包注入核心 registry，
核心只看到一个普通 `Tool`——注册（HTTP + WS 归属校验）、调用（`tool_call_request` /
`tool_call_result` 往返）、断连（在途 fail + 全局注销 + 已绑定工具保护）任何一处改坏，
都只在跨进程真实调用时暴露。本文件用 probe 侧最小 tool host（`wing_probe.toolhost`）
走公开协议驱动，不 import wing。

场景：

- ``test_remote_tool_roundtrip_registers_and_returns_result``：注册响应与 `GET /api/tools`
  对账；模型调用远程工具 → `tool_call_result` 事件 + tool 消息进链；**下一轮请求体的工具
  schema 来自注册**（llm_name / description / params 逐字段）。
- ``test_remote_host_disconnect_aborts_in_flight_and_unregisters``：宿主在**在途调用**期间
  断开 → 该调用立即以 ``aborted`` 失败（不是等 ``remote_tool_timeout``）；工具从全局
  registry 注销；**已绑定该工具的会话不受影响**——继续对话仍成功、工具集声明逐字节不变
  （KV cache 保护不变量）、再次调用走 "client ... is not connected" 的立即失败路径。
  判别"立即失败 vs 超时兜底"用错误文案（`aborted` / `not connected` vs `timed out after`），
  墙钟只作宽松上界（默认 `remote_tool_timeout` = 1800s）。
- ``test_remote_tool_timeout_reloads_on_the_same_connection``：零预算调用未送达，
  正预算调用的逾期回执被丢弃，热重载后同一宿主连接上的新调用成功。

协议事实来源：`libs/core/wing/gateway/protocol/ws.py`（ToolCallRequest / ToolCallResult）与
`libs/core/wing/gateway/protocol/system.py`（RemoteToolSpec）。
"""

from __future__ import annotations

import asyncio
import time
from typing import Any, cast

import pytest
import yaml

from wing_probe import Probe, StructuredResult, ToolCall, ToolHost, Turn

ROUNDTRIP_MODEL = "probe/remote-tool-roundtrip"
STRUCTURED_MODEL = "probe/remote-tool-structured"
INVALID_STRUCTURED_MODEL = "probe/remote-tool-invalid-structured"
DISCONNECT_MODEL = "probe/remote-tool-disconnect"

#: tool host 的 client_id（= 工具 namespace；`default` 是保留字）。
CLIENT_ID = "probe-host"

#: 注册的工具名 / 描述（描述唯一化，便于在请求体里精确对账）。
TOOL_NAME = "EchoNote"
TOOL_DESCRIPTION = "Echo a token back to the caller (probe remote tool)."

#: 注册声明的参数（下一轮请求体的 parameters 必须逐字段来自它）。
TOOL_TOKEN_PARAM = {
    "name": "token",
    "type": "string",
    "description": "token to echo",
}
MANIFEST_SCHEMA = {
    "type": "object",
    "properties": {
        "entries": {
            "type": "array",
            "items": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "size": {"type": "integer"},
                    "digest": {"type": "string"},
                },
                "required": ["name", "size", "digest"],
                "additionalProperties": False,
            },
        },
        "note": {"type": "null"},
    },
    "required": ["entries", "note"],
    "additionalProperties": False,
}

#: `remote_tool_timeout` 的默认值（配置未暴露给 probe env）；墙钟上界取它的 1/60。
REMOTE_TOOL_TIMEOUT_S = 1800.0
IMMEDIATE_FAILURE_BUDGET_S = 30.0


async def _echo_note(token: str) -> str:
    return f"echo:{token}"


async def _read_manifest(path: str) -> StructuredResult:
    assert path == "workspace/manifest.json"
    return StructuredResult(
        content="2 entries",
        structured_content={
            "entries": [
                {"name": "a.txt", "size": 3, "digest": "aaa"},
                {"name": "b.txt", "size": 5, "digest": "bbb"},
            ],
            "note": None,
        },
    )


async def _invalid_manifest() -> StructuredResult:
    return StructuredResult(
        content="raw success text", structured_content=cast(Any, [])
    )


def _remote_refs(tools_payload: dict) -> list[dict]:
    return [tool for tool in tools_payload["tools"] if tool["namespace"] == CLIENT_ID]


def _tool_messages(probe: Probe, session_id: str) -> list[dict]:
    return [
        message
        for message in probe.history(session_id).messages()
        if message["role"] == "tool"
    ]


@pytest.mark.probe_env(models=[ROUNDTRIP_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_remote_tool_roundtrip_registers_and_returns_result(probe: Probe) -> None:
    """注册 → 模型调用 → 结果进链；请求体 schema 来自注册。"""
    host = ToolHost(CLIENT_ID, probe.env.gateway_url, started_at=probe.env.started_at)
    host.add_tool(
        TOOL_NAME,
        _echo_note,
        description=TOOL_DESCRIPTION,
        params=[TOOL_TOKEN_PARAM],
    )
    try:
        await host.start()
        assert host.registered == [f"{CLIENT_ID}.{TOOL_NAME}"], host.registered

        # 全局注册表视图：ref / namespace / llm_name / description 都是注册时的值。
        registry = await probe.driver_required.http.list_tools()
        remote = _remote_refs(registry)
        assert len(remote) == 1, registry
        assert remote[0]["ref"] == f"{CLIENT_ID}.{TOOL_NAME}", remote[0]
        assert remote[0]["name"] == TOOL_NAME, remote[0]
        assert remote[0]["llm_name"] == TOOL_NAME, remote[0]
        assert remote[0]["description"] == TOOL_DESCRIPTION, remote[0]

        probe.register(
            ROUNDTRIP_MODEL,
            Turn.of(tool_calls=[ToolCall(TOOL_NAME, {"token": "abc123"})]),
            Turn.of(text="done"),
        )
        session = await probe.session(
            model=ROUNDTRIP_MODEL, tools=[f"{CLIENT_ID}.{TOOL_NAME}"], yolo=True
        )

        result = await session.chat("please echo abc123")
        assert result.data["subtype"] == "success", result.data
        session.watch.assert_ordered(
            ["tool_call", "tool_call_result", "turn_result"], since=0
        )
        session.watch.assert_never("error")

        # 事件面：调用与结果；call_id 与 host 侧收到的帧一致。
        call_event = session.watch.events(type="tool_call")[0]
        result_event = session.watch.events(type="tool_call_result")[0]
        assert call_event.data["tool_name"] == TOOL_NAME, call_event.data
        assert call_event.data["tool_args"] == {"token": "abc123"}, call_event.data
        assert result_event.data["tool_result"] == "echo:abc123", result_event.data
        assert result_event.data["tool_success"] is True, result_event.data

        calls = host.calls_named(TOOL_NAME)
        assert len(calls) == 1, host.calls
        # 注意：帧上的 call_id 是 RemoteToolManager 为 pending future 生成的**独立**
        # id，不是模型侧 tool_call_id——两者不相等是协议事实（结果帧靠它寻址），
        # 归因靠 arguments 与"恰好一次"。
        assert calls[0].call_id != call_event.data["tool_call_id"], calls
        assert calls[0].arguments == {"token": "abc123"}, calls
        assert host.sent_results == [
            {
                "type": "tool_call_result",
                "call_id": calls[0].call_id,
                "result": "echo:abc123",
                "is_error": False,
            }
        ], host.sent_results

        # 落盘：tool 消息与 assistant 的 call_id 成对，结果与事件一致。
        history = probe.history(session)
        assert [message["role"] for message in history.messages()] == [
            "user",
            "assistant",
            "tool",
            "assistant",
        ], history.messages()
        tool_message = history.messages()[2]
        assert tool_message["tool_call_id"] == call_event.data["tool_call_id"]
        assert tool_message["content"] == "echo:abc123", tool_message
        history.assert_tool_pairing()

        # 请求面：下一轮声明的工具 schema **来自注册**（不是内置工具的残留）。
        follow_up = probe.context(ROUNDTRIP_MODEL, index=1)
        assert follow_up.tool_names == [TOOL_NAME], follow_up.describe()
        assert follow_up.messages[-1].role == "tool", follow_up.describe()
        body_tools = probe.request(ROUNDTRIP_MODEL, index=1).body["tools"]
        assert body_tools == [
            {
                "type": "function",
                "function": {
                    "name": TOOL_NAME,
                    "description": TOOL_DESCRIPTION,
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "token": {"type": "string", "description": "token to echo"}
                        },
                        "required": ["token"],
                    },
                },
            }
        ], body_tools
        assert (await session.info())["tools"] == [TOOL_NAME]
    finally:
        await host.close()


@pytest.mark.probe_env(models=[STRUCTURED_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_structured_read_manifest_round_trip_and_provider_compatibility(
    probe: Probe,
) -> None:
    """结构化结果经过事件、history 和下一轮 Provider 请求。"""
    host = ToolHost(CLIENT_ID, probe.env.gateway_url, started_at=probe.env.started_at)
    host.add_tool(
        "ReadManifest",
        _read_manifest,
        description="Read a fixed manifest without side effects.",
        params=[{"name": "path", "type": "string", "required": True}],
        output_schema=MANIFEST_SCHEMA,
    )
    try:
        await host.start()
        tools = await probe.driver_required.http.list_tools()
        manifest = [item for item in tools["tools"] if item["name"] == "ReadManifest"]
        assert len(manifest) == 1
        assert manifest[0]["output_schema"] == MANIFEST_SCHEMA

        probe.register(
            STRUCTURED_MODEL,
            Turn.of(
                tool_calls=[
                    ToolCall("ReadManifest", {"path": "workspace/manifest.json"})
                ]
            ),
            Turn.of(text="manifest loaded"),
        )
        session = await probe.session(
            model=STRUCTURED_MODEL, tools=[f"{CLIENT_ID}.ReadManifest"], yolo=True
        )
        result = await session.chat("load the manifest")
        assert result.data["subtype"] == "success", result.data
        event = session.watch.events(type="tool_call_result")[0].data
        expected = {
            "entries": [
                {"name": "a.txt", "size": 3, "digest": "aaa"},
                {"name": "b.txt", "size": 5, "digest": "bbb"},
            ],
            "note": None,
        }
        assert event["tool_result"] == "2 entries"
        assert event["structured_content"] == expected
        assert event["tool_success"] is True

        history = probe.history(session)
        tool_message = history.messages()[2]
        assert tool_message["structured_content"] == expected
        reloaded = probe.history(session.session_id)
        assert reloaded.messages()[2]["structured_content"] == expected

        provider_body = probe.request(STRUCTURED_MODEL, index=1).body
        assert all(
            "structured_content" not in message for message in provider_body["messages"]
        )
        content = provider_body["messages"][-1]["content"]
        if isinstance(content, list):
            assert content[-1]["text"] == "2 entries"
        else:
            assert content == "2 entries"
        assert host.sent_results[0]["structured_content"] == expected
    finally:
        await host.close()


@pytest.mark.probe_env(models=[INVALID_STRUCTURED_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_invalid_remote_structured_root_is_visible_failure(probe: Probe) -> None:
    host = ToolHost(CLIENT_ID, probe.env.gateway_url, started_at=probe.env.started_at)
    host.add_tool("ReadManifest", _invalid_manifest)
    try:
        await host.start()
        probe.register(
            INVALID_STRUCTURED_MODEL,
            Turn.of(tool_calls=[ToolCall("ReadManifest", {})]),
            Turn.of(text="handled"),
        )
        session = await probe.session(
            model=INVALID_STRUCTURED_MODEL,
            tools=[f"{CLIENT_ID}.ReadManifest"],
            yolo=True,
        )
        result = await session.chat("read manifest")
        assert result.data["subtype"] == "success", result.data
        event = session.watch.events(type="tool_call_result")[0].data
        assert event["tool_success"] is False
        assert "root value must be an object" in event["tool_result"]
        assert "raw success text" not in event["tool_result"]
        assert "structured_content" not in event
        assert "structured_content" not in probe.history(session).messages()[2]
    finally:
        await host.close()


@pytest.mark.probe_env(models=[DISCONNECT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_remote_host_disconnect_aborts_in_flight_and_unregisters(
    probe: Probe,
) -> None:
    """断连：在途调用立即失败 + 全局注销；已绑定会话不受影响（KV cache 保护）。"""
    gate = asyncio.Event()

    async def hang(**_: object) -> str:
        """永不应答（除非场景放行）——在途调用的素材。"""
        await gate.wait()
        return "never"

    host = ToolHost(CLIENT_ID, probe.env.gateway_url, started_at=probe.env.started_at)
    host.add_tool(TOOL_NAME, hang, params=[TOOL_TOKEN_PARAM])
    try:
        await host.start()
        probe.register(
            DISCONNECT_MODEL,
            Turn.of(tool_calls=[ToolCall(TOOL_NAME, {"token": "hang"})]),
            Turn.of(text="recovered"),
            Turn.of(tool_calls=[ToolCall(TOOL_NAME, {"token": "again"})]),
            Turn.of(text="after second"),
        )
        session = await probe.session(
            model=DISCONNECT_MODEL, tools=[f"{CLIENT_ID}.{TOOL_NAME}"], yolo=True
        )

        # 第一轮：模型调用挂起工具 → 等到 host 真的收到请求（在途）→ 宿主断开。
        turn = asyncio.create_task(session.chat("hang please", within=90))
        call = await host.wait_for_call(TOOL_NAME, timeout=30)
        assert call.arguments == {"token": "hang"}, call

        started = time.monotonic()
        await host.close()
        result = await turn
        elapsed = time.monotonic() - started

        assert result.data["subtype"] == "success", result.data
        session.watch.assert_never("error")

        # 在途失败：文案是 fail_client 的 aborted 路径，**不是**超时兜底。
        first_result = session.watch.events(type="tool_call_result")[0]
        content = first_result.data["tool_result"]
        assert "aborted" in content, content
        assert "connection closed" in content, content
        assert "timed out" not in content, content
        assert first_result.data["tool_success"] is False, first_result.data
        # 二级旁证：立即失败远快于 remote_tool_timeout（1800s）——超时路径不可能
        # 在 30s 内完成，宽松上界只做"没有挂到超时"的常识校验。
        assert elapsed < IMMEDIATE_FAILURE_BUDGET_S, (
            f"disconnect→turn 收尾耗时 {elapsed:.1f}s，疑似走了超时兜底"
            f"（remote_tool_timeout 默认 {REMOTE_TOOL_TIMEOUT_S:.0f}s）"
        )
        assert _tool_messages(probe, session.session_id)[0]["content"] == content

        # 全局 registry：断连即注销该 namespace 的全部工具。
        registry = await probe.driver_required.http.list_tools()
        assert _remote_refs(registry) == [], registry

        # 第二轮：已绑定该工具的会话不受影响——对话仍成功，工具集声明逐字节不变
        # （KV cache 保护：fail_client 只清全局 registry，不动 agent 的 _tools）。
        assert probe.context(DISCONNECT_MODEL, index=1).tool_names == [TOOL_NAME]
        again = await session.chat("again please")
        assert again.data["subtype"] == "success", again.data

        second_result = session.watch.events(type="tool_call_result")[1]
        second_content = second_result.data["tool_result"]
        assert "is not connected" in second_content, second_content
        assert "unavailable" in second_content, second_content
        assert "timed out" not in second_content, second_content
        assert second_result.data["tool_success"] is False, second_result.data

        third_request = probe.request(DISCONNECT_MODEL, index=2)
        third_context = third_request.context()
        assert third_context.tool_names == [TOOL_NAME], third_context.describe()
        assert (
            third_request.body["tools"]
            == probe.request(DISCONNECT_MODEL, 0).body["tools"]
        ), "断连不得改动已绑定 agent 的工具集声明（KV cache 保护）"

        # host 侧只收到过第一次调用（断连后的调用在 gateway 侧就被拒了）。
        assert len(host.calls_named(TOOL_NAME)) == 1, host.calls
    finally:
        await host.close()


@pytest.mark.probe_env(models=[ROUNDTRIP_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
@pytest.mark.parametrize("initial_timeout", [0.0, 2.0], ids=["unsent", "late-reply"])
async def test_remote_tool_timeout_reloads_on_the_same_connection(
    probe: Probe, initial_timeout: float
) -> None:
    config_path = probe.env.gateway_config_path()
    config = yaml.safe_load(config_path.read_text(encoding="utf-8"))
    http = probe.driver_required.http

    async def reload_timeout(timeout: float) -> None:
        config["gateway"]["remote_tool_timeout"] = timeout
        config_path.write_text(yaml.safe_dump(config), encoding="utf-8")
        assert (await http.reload())["ok"] is True

    release_reply = asyncio.Event()

    async def echo_after_timeout(token: str) -> str:
        if token == "expired":
            await release_reply.wait()
        return await _echo_note(token)

    host = ToolHost(CLIENT_ID, probe.env.gateway_url, started_at=probe.env.started_at)
    host.add_tool(TOOL_NAME, echo_after_timeout, params=[TOOL_TOKEN_PARAM])
    try:
        await host.start()
        await reload_timeout(initial_timeout)
        probe.register(
            ROUNDTRIP_MODEL,
            Turn.of(tool_calls=[ToolCall(TOOL_NAME, {"token": "expired"})]),
            Turn.of(text="after timeout"),
            Turn.of(tool_calls=[ToolCall(TOOL_NAME, {"token": "fresh"})]),
            Turn.of(text="after success"),
        )
        session = await probe.session(
            model=ROUNDTRIP_MODEL, tools=[f"{CLIENT_ID}.{TOOL_NAME}"], yolo=True
        )

        expired = await session.chat("echo expired")
        assert expired.data["subtype"] == "success", expired.data
        (first_result,) = session.watch.events(type="tool_call_result")
        assert first_result.data["tool_success"] is False, first_result.data
        assert (
            f"timed out after {initial_timeout:.0f}s"
            in first_result.data["tool_result"]
        ), first_result.data
        release_reply.set()

        await reload_timeout(REMOTE_TOOL_TIMEOUT_S)
        fresh = await session.chat("echo fresh")
        assert fresh.data["subtype"] == "success", fresh.data
        session.watch.assert_ordered(
            ["tool_call", "tool_call_result", "turn_result"] * 2, since=0
        )
        assert not session.watch.events(type="error")
        _, second_result = session.watch.events(type="tool_call_result")
        assert second_result.data["tool_success"] is True, second_result.data
        assert second_result.data["tool_result"] == "echo:fresh", second_result.data

        # The fresh reply confirms the host has read through both turns on this connection.
        calls = host.calls
        tokens = ["expired", "fresh"] if initial_timeout > 0 else ["fresh"]
        assert [(call.name, call.arguments) for call in calls] == [
            (TOOL_NAME, {"token": token}) for token in tokens
        ], calls
        replies = host.sent_results
        assert len(replies) == len(calls), replies
        assert {reply["call_id"]: reply for reply in replies} == {
            call.call_id: {
                "type": "tool_call_result",
                "call_id": call.call_id,
                "result": f"echo:{token}",
                "is_error": False,
            }
            for call, token in zip(calls, tokens, strict=True)
        }, host.sent_results
    finally:
        await host.close()
