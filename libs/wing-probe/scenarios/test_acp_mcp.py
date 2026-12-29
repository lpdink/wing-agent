"""MCP carried by the real ACP agent and the gateway's private prompt socket."""

from __future__ import annotations

import base64
import hashlib
import json
import os
from typing import Any

import pytest
from _probe_media_images import png
from test_acp_protocol import Acp, acp, answer_card, prompt_card
from test_scoped_tools import ARGS, SCHEMA, _configure

from wing_probe import Probe, ToolCall, Turn

pytestmark = [
    pytest.mark.asyncio,
    pytest.mark.skipif(
        "WING_BIN" not in os.environ, reason="requires the built Rust CLI"
    ),
]
MODEL = "probe/acp-mcp"
TRUST = ("--trust-mcp-acp", "t3-code")
SERVER = {"name": "t3-code", "type": "acp", "serverId": "t3-code"}
NAME = "queue.item"
PROMPT = [{"type": "text", "text": "execute"}]


def alias(server: str, name: str) -> str:
    digest = hashlib.sha256(f"{server}\0{name}".encode()).hexdigest()[:16]
    return f"mcp_{server}_{name.replace('.', '_')}_{digest}"


def spec(name: str = NAME) -> dict[str, Any]:
    return {"name": name, "description": "test item", "inputSchema": SCHEMA}


async def expect(client: Acp, method: str) -> dict[str, Any]:
    while (frame := await client.read()).get("method") == "session/update":
        pass
    assert frame.get("method") == method, frame
    return frame


async def rpc(client: Acp, connection: str, method: str) -> dict[str, Any]:
    frame = await expect(client, "mcp/message")
    assert frame["params"]["connectionId"] == connection
    assert frame["params"]["method"] == method
    return frame


async def connect(client: Acp, key: str, **restore: Any) -> None:
    await client.send(
        "session/resume" if restore else "session/new",
        2,
        cwd=client.cwd,
        mcpServers=[SERVER],
        **restore,
    )
    request = await expect(client, "mcp/connect")
    assert request["params"] == {"serverId": "t3-code"}
    await answer_card(client, request, result={"connectionId": key})


async def activate(client: Acp, key: str, **restore: Any) -> str:
    await connect(client, key, **restore)
    hello = await rpc(client, key, "initialize")
    await answer_card(
        client,
        hello,
        result={
            "serverInfo": {"name": "loopback", "version": "1"},
            "protocolVersion": hello["params"]["params"]["protocolVersion"],
            "capabilities": {"tools": {"listChanged": True}},
        },
    )
    assert "id" not in await rpc(client, key, "notifications/initialized")
    first = await rpc(client, key, "tools/list")
    await answer_card(
        client, first, result={"tools": [spec("queue_item")], "nextCursor": "next"}
    )
    second = await rpc(client, key, "tools/list")
    assert second["params"]["params"] == {"cursor": "next"}
    await answer_card(client, second, result={"tools": [spec()]})
    result = (await client.reply(2))["result"]
    return restore["sessionId"] if restore else result["sessionId"]


async def disconnect(client: Acp, key: str) -> None:
    request = await expect(client, "mcp/disconnect")
    assert request["params"] == {"connectionId": key}
    await answer_card(client, request, result={})


async def changed(client: Acp, key: str) -> None:
    await client.send(
        "mcp/message",
        connectionId=key,
        method="notifications/tools/list_changed",
        params={},
    )


async def decide(client: Acp, card: dict[str, Any], kind: str) -> None:
    options = card["params"]["options"]
    assert [o["kind"] for o in options] == ["allow_once", "reject_once"]
    choice = next(o["optionId"] for o in options if o["kind"] == kind)
    await answer_card(
        client, card, result={"outcome": {"outcome": "selected", "optionId": choice}}
    )


@pytest.mark.probe_env(
    model=MODEL, models=[{"name": MODEL, "capabilities": {"vision": True}}]
)
@pytest.mark.parametrize("failed", [False, True])
async def test_acp_mcp_result_replay_and_clear(probe: Probe, failed: bool) -> None:
    await _configure(probe)
    name = alias("t3-code", NAME)
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall(name, ARGS, id="record")]),
        Turn.of(text="done"),
        Turn.of(text="empty"),
    )
    image = base64.b64encode(png()).decode("ascii")
    async with acp(probe, 2, *TRUST) as client:
        sid = await activate(client, "first")
        card = await prompt_card(client, sid, 2, "session/request_permission")
        call = card["params"]["subject"]["toolCall"]
        assert call["rawInput"] == {
            "server": "t3-code",
            "tool": NAME,
            "arguments": ARGS,
        }
        assert call["kind"] == "execute"
        await decide(client, card, "allow_once")
        execute = await rpc(client, "first", "tools/call")
        assert execute["params"]["params"] == {"name": NAME, "arguments": ARGS}
        await answer_card(
            client,
            execute,
            result={
                "content": [
                    {"type": "text", "text": "one"},
                    {"type": "image", "mimeType": "image/png", "data": image},
                    {"type": "text", "text": "two"},
                ],
                "isError": failed,
            },
        )
        assert (await client.idle(sid))["stopReason"] == "end_turn"
        specs = {
            t["function"]["name"]: t["function"]
            for t in probe.request(MODEL, 0).body["tools"]
        }
        assert (
            specs[name]["parameters"] == SCHEMA
            and alias("t3-code", "queue_item") in specs
        )
        assert image in json.dumps(probe.request(MODEL, 1).body)
        status = "failed" if failed else "completed"

        def check_card() -> None:
            updates = [
                c
                for c in client.events(sid, "tool_call_update")
                if c["toolCallId"] == "record"
            ]
            final = next(c for c in updates if c.get("status") == status)
            assert final["rawOutput"] == "one\ntwo"
            assert any(
                block["content"].get("data") == image
                for c in updates
                for block in c.get("content", [])
            )

        check_card()
        client.updates.clear()
        await client.send(
            "session/resume",
            4,
            cwd=client.cwd,
            sessionId=sid,
            mcpServers=[],
            replayFrom={"type": "start"},
        )
        await disconnect(client, "first")
        assert "result" in await client.reply(4)
        check_card()
        await client.request(5, "session/prompt", sessionId=sid, prompt=PROMPT)
        assert (await client.idle(sid))["stopReason"] == "end_turn"
        assert name not in probe.context(MODEL, 2).tool_names


async def test_acp_mcp_parallel_sessions_and_cancel(probe: Probe) -> None:
    await _configure(probe)
    call = ToolCall(alias("t3-code", NAME), ARGS, id="same")
    probe.register(
        probe.env.model,
        Turn.of(tool_calls=[call]),
        Turn.of(tool_calls=[call]),
        Turn.of(text="second done"),
    )
    async with acp(probe, 2, *TRUST) as client:
        first = await activate(client, "a")
        await connect(client, "a")
        assert "Duplicate" in str((await client.reply(2))["error"])
        second = await activate(client, "b")
        await decide(
            client,
            await prompt_card(client, first, 2, "session/request_permission"),
            "allow_once",
        )
        pending = await rpc(client, "a", "tools/call")
        await decide(
            client,
            await prompt_card(client, second, 2, "session/request_permission"),
            "allow_once",
        )
        other = await rpc(client, "b", "tools/call")
        await answer_card(
            client, other, result={"content": [{"type": "text", "text": "only second"}]}
        )
        assert (await client.idle(second))["stopReason"] == "end_turn"
        await client.send("session/cancel", sessionId=first)
        cancel = await expect(client, "$/cancel_request")
        assert cancel["params"]["requestId"] == pending["id"]
        await answer_card(
            client, pending, result={"content": [{"type": "text", "text": "late"}]}
        )
        assert (await client.idle(first))["stopReason"] == "cancelled"
        assert "late" not in str(client.events(first, "tool_call_update"))
        assert "only second" not in str(client.events(first, "tool_call_update"))
        assert "only second" in str(client.events(second, "tool_call_update"))
        for i, (sid, key) in enumerate([(first, "a"), (second, "b")], 4):
            await client.send("session/close", i, sessionId=sid)
            await disconnect(client, key)
            assert "result" in await client.reply(i)


@pytest.mark.parametrize(
    "action", ["reject_once", "unavailable", "cancel", "resource", "path", "audio"]
)
async def test_acp_mcp_fail_closed(probe: Probe, action: str) -> None:
    await _configure(probe)
    probe.register(
        probe.env.model,
        Turn.of(tool_calls=[ToolCall(alias("t3-code", NAME), ARGS, id="test")]),
        Turn.of(text="done"),
    )
    async with acp(probe, 2, *TRUST) as client:
        sid = await activate(client, "route")
        card = await prompt_card(client, sid, 2, "session/request_permission")
        if action == "cancel":
            await client.send("session/cancel", sessionId=sid)
            assert (await expect(client, "$/cancel_request"))["params"][
                "requestId"
            ] == card["id"]
            await decide(client, card, "allow_once")
            assert (await client.idle(sid))["stopReason"] == "cancelled"
            return
        if action == "unavailable":
            await answer_card(
                client, card, error={"code": -32601, "message": "synthetic-private"}
            )
        elif action == "reject_once":
            await decide(client, card, action)
        else:
            await decide(client, card, "allow_once")
            execute = await rpc(client, "route", "tools/call")
            await answer_card(
                client,
                execute,
                result={
                    "content": [
                        {
                            "type": "image" if action == "path" else action,
                            "path": "synthetic-private",
                        }
                    ]
                },
            )
        assert (await client.idle(sid))["stopReason"] == "end_turn"
        final = next(
            c
            for c in client.events(sid, "tool_call_update")
            if c.get("status") == "failed"
        )
        assert "MCP" in str(final) and "synthetic-private" not in str(client.updates)
        assert "synthetic-private" not in str(probe.last_request(probe.env.model).body)


async def test_acp_mcp_refresh_atomic(probe: Probe) -> None:
    await _configure(probe)
    model = probe.env.model
    probe.register(
        model,
        Turn.of(tool_calls=[ToolCall(alias("t3-code", NAME), ARGS, id="active")]),
        Turn.of(text="old"),
        Turn.of(text="new"),
    )
    async with acp(probe, 2, *TRUST) as client:
        sid = await activate(client, "live")
        card = await prompt_card(client, sid, 2, "session/request_permission")
        await changed(client, "live")
        await decide(client, card, "allow_once")
        execute = await rpc(client, "live", "tools/call")
        await answer_card(
            client,
            execute,
            result={"content": [{"type": "text", "text": "old response"}]},
        )
        assert (await client.idle(sid))["stopReason"] == "end_turn"
        assert alias("t3-code", NAME) in probe.context(model, 1).tool_names
        await client.send("session/prompt", 4, sessionId=sid, prompt=PROMPT)
        page = await rpc(client, "live", "tools/list")
        await answer_card(
            client, page, result={"tools": [spec("partial")], "nextCursor": "loop"}
        )
        page = await rpc(client, "live", "tools/list")
        await answer_card(client, page, result={"tools": [], "nextCursor": "loop"})
        assert "cursor" in str((await client.reply(4))["error"])
        await client.send("session/prompt", 5, sessionId=sid, prompt=PROMPT)
        page = await rpc(client, "live", "tools/list")
        await answer_card(client, page, result={"tools": [spec("new")]})
        assert "result" in await client.reply(5)
        assert (await client.idle(sid))["stopReason"] == "end_turn"
        assert {
            n for n in probe.context(model, 2).tool_names if n.startswith("mcp_")
        } == {alias("t3-code", "new")}


async def test_acp_mcp_cancel_refresh(probe: Probe) -> None:
    await _configure(probe)
    probe.register(probe.env.model, Turn.of(text="no tools"))
    async with acp(probe, 2, *TRUST) as client:
        sid = await activate(client, "refresh")
        await changed(client, "refresh")
        await client.send("session/prompt", 3, sessionId=sid, prompt=PROMPT)
        request = await rpc(client, "refresh", "tools/list")
        await client.send("session/cancel", sessionId=sid)
        assert (await expect(client, "$/cancel_request"))["params"][
            "requestId"
        ] == request["id"]
        assert (await client.reply(3))["error"]["code"] == -32800
        await answer_card(client, request, result={"tools": [spec("late")]})
        await client.send("session/prompt", 4, sessionId=sid, prompt=PROMPT)
        await answer_card(
            client, await rpc(client, "refresh", "tools/list"), result={"tools": []}
        )
        assert "result" in await client.reply(4)
        assert (await client.idle(sid))["stopReason"] == "end_turn"
        assert not any(
            n.startswith("mcp_") for n in probe.context(probe.env.model).tool_names
        )


async def test_acp_mcp_gateway_timeout(probe: Probe) -> None:
    await _configure(probe, remote_tool_timeout=1)
    probe.register(
        probe.env.model,
        Turn.of(tool_calls=[ToolCall(alias("t3-code", NAME), ARGS)]),
        Turn.of(text="timed out"),
    )
    async with acp(probe, 2, *TRUST) as client:
        sid = await activate(client, "timeout")
        await decide(
            client,
            await prompt_card(client, sid, 2, "session/request_permission"),
            "allow_once",
        )
        call = await rpc(client, "timeout", "tools/call")
        assert (await expect(client, "$/cancel_request"))["params"][
            "requestId"
        ] == call["id"]
        await answer_card(
            client, call, result={"content": [{"type": "text", "text": "expired"}]}
        )
        assert (await client.idle(sid))["stopReason"] == "end_turn"
        assert "expired" not in str(client.updates)
        assert any(
            c.get("status") == "failed" for c in client.events(sid, "tool_call_update")
        )
