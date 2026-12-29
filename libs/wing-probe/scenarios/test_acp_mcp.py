"""MCP carried by the real ACP agent and the gateway's private prompt socket."""

from __future__ import annotations

import asyncio
import base64
import hashlib
import json
import os
from contextlib import closing
from pathlib import Path
from typing import Any

import pytest
from _probe_media_images import png
from test_acp_protocol import Acp, acp, answer_card, prompt_card
from test_scoped_tools import ARGS, SCHEMA, _configure

from wing_probe import Probe, ToolCall, Turn, Usage, read_only_connect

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
    return {
        "name": name,
        "description": "test item",
        "inputSchema": SCHEMA
        | {"examples": [{"bounds": [9007199254740993, 90.33333333333333]}]},
    }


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
                    {
                        "type": "text",
                        "text": "one",
                        "annotations": {"audience": ["user"]},
                        "_meta": {"note": "metadata-only"},
                    },
                    {
                        "type": "image",
                        "mimeType": "image/png",
                        "data": image,
                        "annotations": {"priority": 0.75},
                        "_meta": {"note": "metadata-only"},
                    },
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
            specs[name]["parameters"] == spec()["inputSchema"]
            and alias("t3-code", "queue_item") in specs
        )
        assert image in json.dumps(probe.request(MODEL, 1).body)
        assert "metadata-only" not in json.dumps(probe.request(MODEL, 1).body)
        assert "metadata-only" not in str(client.updates)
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
    "action",
    [
        "reject_once",
        "unavailable",
        "cancel",
        "resource",
        "path",
        "audio",
        "structured",
        "rpc_error",
    ],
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
            if action == "rpc_error":
                await answer_card(
                    client,
                    execute,
                    error={"code": -32603, "message": "synthetic-private"},
                )
            elif action == "structured":
                await answer_card(
                    client,
                    execute,
                    result={
                        "content": [],
                        "structuredContent": {"value": "synthetic-private"},
                    },
                )
            else:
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
        assert "cursor" in (await client.reply(4))["error"]["message"]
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


STDIO = r"""
import json, os, sys
assert set(os.environ) <= {"FIXTURE_KEY", "LC_CTYPE"}
assert os.environ["FIXTURE_KEY"] == "synthetic-private-value"
assert os.getcwd()=="/"
print(os.environ["FIXTURE_KEY"],file=sys.stderr)
with open(sys.argv[1],"w") as marker:
    marker.write(str(os.getpid()))
def send(**obj):
    print(json.dumps({"jsonrpc":"2.0",**obj}),flush=True)
for line in sys.stdin:
    request=json.loads(line)
    method=request["method"]
    if method=="initialize":
        result={"serverInfo":{"name":"local","version":"1"},"protocolVersion":"2025-06-18","capabilities":{"tools":{"listChanged":True}}}
    elif method=="notifications/initialized":
        continue
    elif method=="tools/list":
        if os.path.exists(sys.argv[1]+".broken"):
            os.close(0)
        if os.path.exists(sys.argv[1]+".refresh"):
            open(sys.argv[1]+".refreshing","w").close()
            continue
        if os.path.exists(sys.argv[1]+".page"):
            with open(sys.argv[1]+".page") as page:
                print(page.read().replace('"REQUEST_ID"',json.dumps(request["id"])),flush=True)
            continue
        schema={"type":"object","properties":{"limit":{"const":90.33333333333333}}}
        result={"tools":[{"name":"local","inputSchema":schema}]}
    elif method=="tools/call":
        assert request["params"]["name"]=="local"
        args=request["params"]["arguments"]
        with open(sys.argv[1]+".calls","a") as log:
            log.write(request["id"]+"\n")
        if "n" in args:
            assert args["n"] == 9007199254740993
        if args.get("notify"):
            open(sys.argv[1]+".refresh","w").close()
            send(method="notifications/tools/list_changed",params={})
        if args.get("large"):
            import time
            time.sleep(0.4)
            send(id=request["id"],result={"content":[{"type":"text","text":"r"*131072}]})
            continue
        if args.get("stop_reading"):
            import time
            assert os.read(0,1)==b"{"
            open(sys.argv[1]+".writing","w").close()
            time.sleep(15)
        if args.get("hold"): continue
        if args.get("exit"): sys.exit(1)
        result={"content":[{"type":"text","text":"local reply"}]}
    elif method=="notifications/cancelled":
        with open(sys.argv[1]+".cancelled","w") as log:
            log.write(request["params"]["requestId"])
        continue
    else:
        raise AssertionError(method)
    send(id=request["id"],result=result)
    if method=="tools/list" and os.path.exists(sys.argv[1]+".broken"):
        import time
        time.sleep(15)
"""


def stdio_fixture(probe: Probe, version: int) -> tuple[str, dict[str, Any]]:
    import sys

    script = probe.env.root / "server.py"
    script.write_text(STDIO)
    entry = {
        "name": "fixture",
        "command": sys.executable,
        "args": ["-I", "-S", str(script), str(probe.env.root / "pid")],
        "env": [{"name": "FIXTURE_KEY", "value": "synthetic-private-value"}],
    }
    manifest = probe.env.root / "trusted.json"
    manifest.write_text(json.dumps([entry]))
    manifest.chmod(0o600)
    if version == 2:
        entry["type"] = "stdio"
    return str(manifest), entry


@pytest.mark.parametrize("version", [1, 2])
async def test_acp_stdio_exact_grant_and_reap(
    probe: Probe, version: int, monkeypatch: pytest.MonkeyPatch
) -> None:
    await _configure(probe)
    path, entry = stdio_fixture(probe, version)
    monkeypatch.setenv("RUST_LOG", "trace")
    monkeypatch.setenv("T3_ACP_MCP_AUTHORIZATION", "synthetic-inherited")
    probe.register(
        probe.env.model,
        Turn.of(
            tool_calls=[ToolCall(alias("fixture", "local"), {}, id="local")],
            usage=Usage(100, 20),
        ),
        Turn.of(text="done", usage=Usage(150, 5)),
    )
    marker = probe.env.root / "pid"
    async with acp(probe, version, "--trust-mcp-stdio", path) as client:
        for change in [
            {"name": "other"},
            {"command": "python3"},
            {"args": entry["args"] + ["extra"]},
            {"env": []},
            {"env": entry["env"] * 2},
            {"env": [{"name": "FIXTURE_KEY", "value": "wrong"}]},
            {"type": "sse"},
            {"type": "http"},
            {"extra": True},
        ]:
            await client.send(
                "session/new", 2, cwd=client.cwd, mcpServers=[entry | change]
            )
            error = (await client.reply(2))["error"]
            assert error["code"] == -32602 and "synthetic-private" not in str(error)
        assert not marker.exists()
        sid = (
            await client.request(2, "session/new", cwd=client.cwd, mcpServers=[entry])
        )["sessionId"]
        pid = int(marker.read_text())
        card = await prompt_card(client, sid, version, "session/request_permission")
        assert "FIXTURE_KEY" not in str(card) and "synthetic-private" not in str(card)
        assert not marker.with_suffix(".calls").exists()
        await decide(client, card, "allow_once")
        done = (
            await client.idle(sid)
            if version == 2
            else (await client.reply(3))["result"]
        )
        assert done["stopReason"] == "end_turn"
        assert "local reply" in str(client.events(sid, "tool_call_update"))
        declarations = probe.request(probe.env.model, 0).body["tools"]
        [schema] = [
            t["function"]["parameters"]
            for t in declarations
            if t["function"]["name"] == alias("fixture", "local")
        ]
        assert schema["properties"]["limit"]["const"] == 90.33333333333333
        assert len(marker.with_suffix(".calls").read_text().splitlines()) == 1
        if version == 1:
            await client.request(4, "session/close", sessionId=sid)
    with pytest.raises(ProcessLookupError):
        os.kill(pid, 0)

    def check_private(data: object) -> None:
        text = str(data)
        assert "synthetic-private" not in text
        assert "synthetic-inherited" not in text
        assert "FIXTURE_KEY" not in text

    check_private(card)
    check_private(client.updates)
    for request in probe.requests_for(probe.env.model):
        check_private(request.body)
    check_private((probe.env.session_dir(sid) / "history.jsonl").read_text())
    usage = await probe.driver_required.http.request("GET", "/api/usage")
    assert usage["totals"]["llm_calls"] == 2
    for log in probe.env.root.rglob("*.log"):
        check_private(log.read_text(errors="replace"))
    with closing(read_only_connect(probe.env.wing_home / "core" / "wing.db")) as db:
        for table in ("audit_user_message", "audit_llm_call", "audit_tool_call"):
            rows = db.execute(
                f"SELECT * FROM {table} WHERE session_id=?", (sid,)
            ).fetchall()
            assert rows, table
            check_private([dict(row) for row in rows])


async def test_acp_stdio_cancel_exit_and_reactivate(probe: Probe) -> None:
    await _configure(probe)
    path, entry = stdio_fixture(probe, 2)
    alias_name = alias("fixture", "local")
    probe.register(
        probe.env.model,
        Turn.of(tool_calls=[ToolCall(alias_name, {"hold": True}, id="held")]),
        Turn.of(tool_calls=[ToolCall(alias_name, {"exit": True}, id="exit")]),
        Turn.of(text="disconnected"),
        Turn.of(tool_calls=[ToolCall(alias_name, {}, id="retry")]),
        Turn.of(text="reconnected"),
    )
    marker = probe.env.root / "pid"
    async with acp(probe, 2, "--trust-mcp-stdio", path) as client:
        setup = {"cwd": client.cwd, "mcpServers": [entry]}
        sid = (await client.request(2, "session/new", **setup))["sessionId"]
        original = int(marker.read_text())
        for expected in ["held", "exit", "retry"]:
            client.updates.clear()
            if expected == "retry":
                await client.send("session/prompt", 4, sessionId=sid, prompt=PROMPT)
                assert "disconnected" in (await client.reply(4))["error"]["message"]
                await client.request(5, "session/resume", sessionId=sid, **setup)
                with pytest.raises(ProcessLookupError):
                    os.kill(original, 0)
                assert int(marker.read_text()) != original
            await decide(
                client,
                await prompt_card(client, sid, 2, "session/request_permission"),
                "allow_once",
            )
            if expected == "held":
                async with asyncio.timeout(5):
                    while not marker.with_suffix(".calls").exists():
                        await asyncio.sleep(0.01)
                    await client.send("session/cancel", sessionId=sid)
                    assert (await client.idle(sid))["stopReason"] == "cancelled"
                    while not marker.with_suffix(".cancelled").exists():
                        await asyncio.sleep(0.01)
                    assert (
                        marker.with_suffix(".cancelled").read_text()
                        == marker.with_suffix(".calls").read_text().strip()
                    )
            else:
                assert (await client.idle(sid))["stopReason"] == "end_turn"
                status = "failed" if expected == "exit" else "completed"
                assert any(
                    c.get("status") == status and c["toolCallId"] == expected
                    for c in client.events(sid, "tool_call_update")
                )
        pid = int(marker.read_text())
        await client.request(
            6, "session/resume", sessionId=sid, cwd=client.cwd, mcpServers=[]
        )
        with pytest.raises(ProcessLookupError):
            os.kill(pid, 0)


@pytest.mark.parametrize("close", [True, False])
async def test_acp_stdio_shutdown_during_setup(probe: Probe, close: bool) -> None:
    path, entry = stdio_fixture(probe, 2)
    marker = probe.env.root / "pid"
    script = probe.env.root / "server.py"
    script.write_text(
        STDIO.replace(
            'if method=="initialize":', 'if method=="initialize":\n        continue'
        )
    )
    async with acp(probe, 2, "--trust-mcp-stdio", path) as client:
        sid = (await client.request(2, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        await client.send(
            "session/resume", 3, sessionId=sid, cwd=client.cwd, mcpServers=[entry]
        )
        async with asyncio.timeout(5):
            while not marker.exists() or not marker.read_text():
                await asyncio.sleep(0.01)
        pid = int(marker.read_text())
        if close:
            await client.send("session/close", 4, sessionId=sid)
            assert "error" in await client.reply(3)
            assert "result" in await client.reply(4)
    with pytest.raises(ProcessLookupError):
        os.kill(pid, 0)


async def test_acp_mcp_restricted_template(probe: Probe) -> None:
    async with acp(probe, 2, *TRUST, "--tools", "Read") as client:
        sid = await activate(client, "narrow")
        await client.send("session/prompt", 3, sessionId=sid, prompt=PROMPT)
        assert "scoped" in str((await client.reply(3))["error"])
        assert not probe.requests_for(probe.env.model)


async def test_acp_mcp_failed_activation_cleans_up(probe: Probe) -> None:
    path, entry = stdio_fixture(probe, 2)
    async with acp(probe, 2, *TRUST, "--trust-mcp-stdio", path) as client:
        await client.send(
            "session/new", 2, cwd=client.cwd, mcpServers=[entry, SERVER, SERVER]
        )
        assert (await client.reply(2))["error"]["code"] == -32602
        assert not (probe.env.root / "pid").exists()
        await client.send("session/new", 3, cwd=client.cwd, mcpServers=[entry, SERVER])
        await answer_card(
            client, await expect(client, "mcp/connect"), result={"connectionId": "test"}
        )
        pid = int((probe.env.root / "pid").read_text())
        request = await rpc(client, "test", "initialize")
        await answer_card(
            client,
            request,
            result={
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "test", "version": "1"},
            },
        )
        await rpc(client, "test", "notifications/initialized")
        await answer_card(
            client,
            await rpc(client, "test", "tools/list"),
            result={"tools": [spec(), spec()]},
        )
        await disconnect(client, "test")
        assert "Duplicate" in str((await client.reply(3))["error"])
        with pytest.raises(ProcessLookupError):
            os.kill(pid, 0)
        sid = await activate(client, "fresh")
        await client.send("session/close", 4, sessionId=sid)
        await disconnect(client, "fresh")
        assert "result" in await client.reply(4)


async def test_acp_mcp_concurrent_approvals_and_reconnect(probe: Probe) -> None:
    await _configure(probe)
    name = alias("t3-code", NAME)
    model = probe.env.model
    probe.register(
        model,
        Turn.of(
            tool_calls=[
                ToolCall(name, {"before": "allow"}, id="one"),
                ToolCall(name, {"before": "reject"}, id="two"),
            ]
        ),
        Turn.of(text="done"),
        Turn.of(tool_calls=[ToolCall(name, ARGS, id="three")]),
        Turn.of(text="reconnected"),
    )
    async with acp(probe, 2, *TRUST) as client:
        sid = await activate(client, "old")
        cards = [
            await prompt_card(client, sid, 2, "session/request_permission"),
            await expect(client, "session/request_permission"),
        ]
        for card in reversed(cards):
            decision = card["params"]["subject"]["toolCall"]["rawInput"]["arguments"][
                "before"
            ]
            await decide(client, card, decision + "_once")
        call = await rpc(client, "old", "tools/call")
        assert call["params"]["params"]["arguments"] == {"before": "allow"}
        await answer_card(
            client, call, result={"content": [{"type": "text", "text": "permitted"}]}
        )
        assert (await client.idle(sid))["stopReason"] == "end_turn"
        outcomes = {
            c["toolCallId"]: c["status"]
            for c in client.events(sid, "tool_call_update")
            if c.get("status") in ("completed", "failed")
        }
        assert outcomes == {"one": "completed", "two": "failed"}
        await client.send("session/close", 4, sessionId=sid)
        await disconnect(client, "old")
        assert "result" in await client.reply(4)
    async with acp(probe, 2, *TRUST) as client:
        assert await activate(client, "new", sessionId=sid) == sid
        await changed(client, "old")
        card = await prompt_card(client, sid, 2, "session/request_permission")
        await decide(client, card, "allow_once")
        call = await rpc(client, "new", "tools/call")
        await answer_card(
            client,
            call,
            result={"content": [{"type": "text", "text": "new connection"}]},
        )
        assert (await client.idle(sid))["stopReason"] == "end_turn"
        assert "new connection" in str(client.events(sid, "tool_call_update"))


async def test_acp_mcp_oversized_catalog_does_not_disconnect_others(
    probe: Probe,
) -> None:
    await _configure(probe)
    async with acp(probe, 2, *TRUST) as client:
        other = (await client.request(9, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        sid = await activate(client, "huge")
        await changed(client, "huge")
        await client.send("session/prompt", 3, sessionId=sid, prompt=PROMPT)
        for n in range(5):
            frame = await rpc(client, "huge", "tools/list")
            tool = spec(str(n)) | {"description": "x" * 3_500_000}
            await answer_card(
                client,
                frame,
                result={"tools": [tool], "nextCursor": str(n) if n < 4 else None},
            )
        assert "16 MiB" in (await client.reply(3))["error"]["message"]
        assert not probe.requests_for(probe.env.model)
        await client.request(6, "session/close", sessionId=other)


async def test_acp_mcp_gateway_loss_revokes_call_and_reaps_process(
    probe: Probe,
) -> None:
    await _configure(probe)
    path, entry = stdio_fixture(probe, 2)
    marker = probe.env.root / "pid"
    probe.register(
        probe.env.model,
        Turn.of(tool_calls=[ToolCall(alias("fixture", "local"), {"hold": True})]),
    )
    env = probe.env.env_vars()
    env["WING_GATEWAY_CMD"] = str(probe.env.root / "no-autostart")
    env.pop("WING_SESSION_ID", None)
    child = await asyncio.create_subprocess_exec(
        os.environ["WING_BIN"],
        "acp",
        "--trust-mcp-stdio",
        path,
        env=env,
        cwd=probe.workspace,
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )
    try:
        client = Acp(child, probe.workspace)
        await client.initialize(2)
        sid = (
            await client.request(2, "session/new", cwd=client.cwd, mcpServers=[entry])
        )["sessionId"]
        pid = int(marker.read_text())
        await decide(
            client,
            await prompt_card(client, sid, 2, "session/request_permission"),
            "allow_once",
        )
        async with asyncio.timeout(10):
            while not marker.with_suffix(".calls").exists():
                await asyncio.sleep(0.01)
            await probe.env.kill_gateway()
            assert await child.wait() == 1
        with pytest.raises(ProcessLookupError):
            os.kill(pid, 0)
        assert child.stderr
        assert b"synthetic-private" not in await child.stderr.read()
    finally:
        if child.returncode is None:
            child.kill()
            await child.wait()
    await probe.restart_gateway()


LOSSY = ["18446744073709551617", "0.123456789012345678901", "1.0e-500", "1.0e500"]


@pytest.mark.parametrize("number", LOSSY)
async def test_acp_mcp_lossy_arguments_are_call_errors(
    probe: Probe, number: str
) -> None:
    await _configure(probe)
    model = probe.env.model
    name = alias("t3-code", NAME)
    bounds = [9007199254740991, -9007199254740991, 0.375, 90.33333333333333]
    probe.register(
        model,
        Turn.of(
            tool_calls=[
                ToolCall(
                    name,
                    '{"before":null,"bounds":[' + number + "]}",
                    id="invalid-number",
                )
            ]
        ),
        Turn.of(text="rejected"),
        Turn.of(
            tool_calls=[ToolCall(name, {"before": None, "bounds": bounds}, id="exact")]
        ),
        Turn.of(text="recovered"),
    )
    async with acp(probe, 2, *TRUST) as client:
        sid = await activate(client, "precision")
        await client.request(3, "session/prompt", sessionId=sid, prompt=PROMPT)
        assert (await client.idle(sid))["stopReason"] == "end_turn"
        result = next(
            c
            for c in client.events(sid, "tool_call_update")
            if c.get("status") == "failed"
        )
        assert result["toolCallId"] == "invalid-number" and "lossless" in str(result)
        assert "lossless" in str(probe.request(model, 1).body["messages"])
        client.updates.clear()
        card = await prompt_card(client, sid, 2, "session/request_permission")
        approved = card["params"]["subject"]["toolCall"]["rawInput"]["arguments"]
        assert approved["bounds"] == bounds
        await decide(client, card, "allow_once")
        call = await rpc(client, "precision", "tools/call")
        assert call["params"]["params"]["arguments"]["bounds"] == bounds
        await answer_card(
            client, call, result={"content": [{"type": "text", "text": "ok"}]}
        )
        assert (await client.idle(sid))["stopReason"] == "end_turn"


@pytest.mark.parametrize("number", LOSSY)
@pytest.mark.parametrize("transport", ["stdio", "acp"])
async def test_acp_mcp_list_precision_at_first_decode(
    probe: Probe, number: str, transport: str
) -> None:
    await _configure(probe)
    path, entry = stdio_fixture(probe, 2)

    # Write the token verbatim so even a Python float or int conversion cannot change the test.
    def raw_page(request_id: str) -> str:
        item = spec() | {
            "inputSchema": {"type": "object", "properties": {"n": {"const": "RAW"}}}
        }
        return json.dumps(
            {"jsonrpc": "2.0", "id": request_id, "result": {"tools": [item]}}
        ).replace('"RAW"', number)

    (probe.env.root / "pid.page").write_text(raw_page("REQUEST_ID"))
    async with acp(probe, 2, *TRUST, "--trust-mcp-stdio", path) as client:
        if transport == "stdio":
            await client.send("session/new", 2, cwd=client.cwd, mcpServers=[entry])
        else:
            await connect(client, "precision")
            hello = await rpc(client, "precision", "initialize")
            await answer_card(
                client,
                hello,
                result={
                    "serverInfo": {"name": "test", "version": "1"},
                    "protocolVersion": "2025-06-18",
                    "capabilities": {"tools": {}},
                },
            )
            await rpc(client, "precision", "notifications/initialized")
            page = await rpc(client, "precision", "tools/list")
            await answer_card(
                client, page, result={"tools": [spec("first")], "nextCursor": "next"}
            )
            page = await rpc(client, "precision", "tools/list")
            line = raw_page(page["id"])
            assert client.process.stdin
            client.process.stdin.write(line.encode() + b"\n")
            await client.process.stdin.drain()
            await disconnect(client, "precision")
        error = (await client.reply(2))["error"]
        assert "lossless" in str(error) and number not in str(error)
        assert not probe.requests_for(probe.env.model)
        await client.request(9, "session/new", cwd=client.cwd, mcpServers=[])


async def wait_file(path: Path) -> None:
    async with asyncio.timeout(5):
        while not path.exists():
            await asyncio.sleep(0.01)


@pytest.mark.parametrize("version", [1, 2])
async def test_acp_stdio_broken_pipe_is_local(probe: Probe, version: int) -> None:
    await _configure(probe)
    path, entry = stdio_fixture(probe, version)
    marker = probe.env.root / "pid"
    marker.with_suffix(".broken").touch()
    probe.register(
        probe.env.model,
        Turn.of(tool_calls=[ToolCall(alias("fixture", "local"), {}, id="broken")]),
        Turn.of(text="failed locally"),
        Turn.of(text="other survived"),
    )
    async with acp(probe, version, "--trust-mcp-stdio", path) as client:
        other = (await client.request(7, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        sid = (
            await client.request(2, "session/new", cwd=client.cwd, mcpServers=[entry])
        )["sessionId"]
        pid = int(marker.read_text())
        await decide(
            client,
            await prompt_card(client, sid, version, "session/request_permission"),
            "allow_once",
        )
        end = (
            await client.idle(sid)
            if version == 2
            else (await client.reply(3))["result"]
        )
        assert end["stopReason"] == "end_turn"
        assert any(
            c.get("status") == "failed" and "disconnected" in str(c)
            for c in client.events(sid, "tool_call_update")
        )
        response = await client.request(
            8, "session/prompt", sessionId=other, prompt=PROMPT
        )
        if version == 2:
            response = await client.idle(other)
        assert response["stopReason"] == "end_turn" and "other survived" in str(
            client.events(other, "agent_message_chunk")
        )
        await client.request(9, "session/close", sessionId=sid)
        with pytest.raises(ProcessLookupError):
            os.kill(pid, 0)


@pytest.mark.parametrize("size", [32, 262144])
async def test_acp_stdio_duplex_and_followup(probe: Probe, size: int) -> None:
    await _configure(probe, remote_tool_timeout=3)
    path, entry = stdio_fixture(probe, 2)
    name = alias("fixture", "local")
    probe.register(
        probe.env.model,
        Turn.of(
            tool_calls=[
                ToolCall(name, {"large": True}, id="large"),
                ToolCall(name, {"body": "x" * size}, id="second"),
            ]
        ),
        Turn.of(text="first done"),
        Turn.of(tool_calls=[ToolCall(name, {"n": 9007199254740993}, id="third")]),
        Turn.of(text="second done"),
    )
    async with acp(probe, 2, "--trust-mcp-stdio", path) as client:
        sid = (
            await client.request(2, "session/new", cwd=client.cwd, mcpServers=[entry])
        )["sessionId"]
        cards = [
            await prompt_card(client, sid, 2, "session/request_permission"),
            await expect(client, "session/request_permission"),
        ]
        cards.sort(
            key=lambda card: (
                "large"
                not in card["params"]["subject"]["toolCall"]["rawInput"]["arguments"]
            )
        )
        await decide(client, cards[0], "allow_once")
        await wait_file(probe.env.root / "pid.calls")
        await decide(client, cards[1], "allow_once")
        assert (await client.idle(sid))["stopReason"] == "end_turn"
        third = await prompt_card(client, sid, 2, "session/request_permission")
        assert "9007199254740993" in third["params"]["title"]
        await decide(client, third, "allow_once")
        assert (await client.idle(sid))["stopReason"] == "end_turn"
        completed = {
            c["toolCallId"]
            for c in client.events(sid, "tool_call_update")
            if c.get("status") == "completed"
        }
        assert completed == {"large", "second", "third"}
        assert len((probe.env.root / "pid.calls").read_text().splitlines()) == 3


@pytest.mark.skipif(os.name != "posix", reason="Unix process group and SIGPIPE")
async def test_acp_stdio_output_pipe_cleanup(probe: Probe) -> None:
    import signal

    path, entry = stdio_fixture(probe, 2)
    script = probe.env.root / "server.py"
    script.write_text(
        STDIO.replace(
            "for line in sys.stdin:",
            """import subprocess
helper=subprocess.Popen([sys.executable,"-I","-c","import time;time.sleep(15)"])
with open(sys.argv[1]+".helper","w") as h:h.write(str(helper.pid))
for line in sys.stdin:""",
        )
    )
    read, write = os.pipe()
    env = probe.env.env_vars()
    env.pop("WING_SESSION_ID", None)
    env["WING_GATEWAY_CMD"] = str(probe.env.root / "no-autostart")
    child = await asyncio.create_subprocess_exec(
        os.environ["WING_BIN"],
        "acp",
        "--trust-mcp-stdio",
        path,
        cwd=probe.workspace,
        env=env,
        stdin=asyncio.subprocess.PIPE,
        stdout=write,
        stderr=asyncio.subprocess.PIPE,
    )
    os.close(write)
    reader = asyncio.StreamReader()
    transport, _ = await asyncio.get_running_loop().connect_read_pipe(
        lambda: asyncio.StreamReaderProtocol(reader), os.fdopen(read, "rb")
    )
    child.stdout = reader
    try:
        client = Acp(child, probe.workspace)
        await client.initialize(2)
        await client.request(2, "session/new", cwd=client.cwd, mcpServers=[entry])
        pid = int((probe.env.root / "pid").read_text())
        helper = int((probe.env.root / "pid.helper").read_text())
        await client.request(4, "session/list")
        transport.close()
        await asyncio.sleep(0)
        await client.send("session/list", 3)
        assert await asyncio.wait_for(child.wait(), 6) == -signal.SIGPIPE
        assert child.stderr and not await child.stderr.read()
        with pytest.raises(ProcessLookupError):
            os.kill(pid, 0)
        await wait_reaped(helper)
    finally:
        transport.close()
        if child.returncode is None:
            child.kill()
            await child.wait()


async def test_acp_stdio_cancel_during_partial_write(probe: Probe) -> None:
    await _configure(probe)
    path, entry = stdio_fixture(probe, 2)
    name = alias("fixture", "local")
    probe.register(
        probe.env.model,
        Turn.of(
            tool_calls=[
                ToolCall(name, {"stop_reading": True}, id="first"),
                ToolCall(name, {"body": "x" * 262144}, id="blocked"),
            ]
        ),
    )
    async with acp(probe, 2, "--trust-mcp-stdio", path) as client:
        sid = (
            await client.request(2, "session/new", cwd=client.cwd, mcpServers=[entry])
        )["sessionId"]
        marker = probe.env.root / "pid"
        pid = int(marker.read_text())
        cards = [
            await prompt_card(client, sid, 2, "session/request_permission"),
            await expect(client, "session/request_permission"),
        ]
        cards.sort(
            key=lambda card: (
                "stop_reading"
                not in card["params"]["subject"]["toolCall"]["rawInput"]["arguments"]
            )
        )
        await decide(client, cards[0], "allow_once")
        await wait_file(marker.with_suffix(".calls"))
        await decide(client, cards[1], "allow_once")
        await wait_file(marker.with_suffix(".writing"))
        await client.send("session/cancel", sessionId=sid)
        assert (await client.idle(sid))["stopReason"] == "cancelled"
        await wait_reaped(pid)
        await client.send("session/prompt", 7, sessionId=sid, prompt=PROMPT)
        assert "disconnected" in (await client.reply(7))["error"]["message"]
        assert len(marker.with_suffix(".calls").read_text().splitlines()) == 1


async def wait_reaped(pid: int) -> None:
    async with asyncio.timeout(3):
        while True:
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                return
            await asyncio.sleep(0.01)


async def test_acp_mcp_unstable_catalog_retries_next_prompt(probe: Probe) -> None:
    await _configure(probe)
    probe.register(probe.env.model, Turn.of(text="stable"))
    async with acp(probe, 2, *TRUST) as client:
        sid = await activate(client, "unstable")
        await changed(client, "unstable")
        await client.send("session/prompt", 4, sessionId=sid, prompt=PROMPT)
        for n in range(3):
            page = await rpc(client, "unstable", "tools/list")
            assert page["params"]["params"] == {}
            await changed(client, "unstable")
            await answer_card(client, page, result={"tools": [spec(f"stale{n}")]})
        assert "kept changing" in (await client.reply(4))["error"]["message"]
        assert not probe.requests_for(probe.env.model)
        await client.send("session/prompt", 5, sessionId=sid, prompt=PROMPT)
        page = await rpc(client, "unstable", "tools/list")
        await answer_card(client, page, result={"tools": [spec("final")]})
        assert "result" in await client.reply(5)
        assert (await client.idle(sid))["stopReason"] == "end_turn"
        assert {
            n for n in probe.context(probe.env.model).tool_names if n.startswith("mcp_")
        } == {alias("t3-code", "final")}


async def test_acp_mcp_changed_during_pagination(probe: Probe) -> None:
    await _configure(probe)
    probe.register(probe.env.model, Turn.of(text="stable"))
    async with acp(probe, 2, *TRUST) as client:
        sid = await activate(client, "changing")
        await changed(client, "changing")
        await client.send("session/prompt", 7, sessionId=sid, prompt=PROMPT)
        await answer_card(
            client,
            await rpc(client, "changing", "tools/list"),
            result={"tools": [spec("removed")], "nextCursor": "offset1"},
        )
        second = await rpc(client, "changing", "tools/list")
        await changed(client, "changing")
        await answer_card(client, second, result={"tools": [spec("new_second")]})
        retry = await rpc(client, "changing", "tools/list")
        assert retry["params"]["params"] == {}
        await answer_card(
            client, retry, result={"tools": [spec("new_first"), spec("new_second")]}
        )
        assert "result" in await client.reply(7)
        assert (await client.idle(sid))["stopReason"] == "end_turn"
        assert {
            n for n in probe.context(probe.env.model).tool_names if n.startswith("mcp_")
        } == {alias("t3-code", n) for n in ["new_first", "new_second"]}


@pytest.mark.parametrize("version", [1, 2])
async def test_acp_mcp_refresh_gateway_loss(probe: Probe, version: int) -> None:
    await _configure(probe)
    path, entry = stdio_fixture(probe, version)
    probe.register(
        probe.env.model,
        Turn.of(
            tool_calls=[
                ToolCall(alias("fixture", "local"), {"notify": True}, id="refresh")
            ]
        ),
        Turn.of(text="ready"),
    )
    async with acp(probe, version, "--trust-mcp-stdio", path, crash=True) as client:
        sid = (
            await client.request(2, "session/new", cwd=client.cwd, mcpServers=[entry])
        )["sessionId"]
        pid = int((probe.env.root / "pid").read_text())
        await decide(
            client,
            await prompt_card(client, sid, version, "session/request_permission"),
            "allow_once",
        )
        end = (
            await client.idle(sid)
            if version == 2
            else (await client.reply(3))["result"]
        )
        assert end["stopReason"] == "end_turn"
        await client.send("session/prompt", 7, sessionId=sid, prompt=PROMPT)
        await wait_file(probe.env.root / "pid.refreshing")
        await probe.env.kill_gateway()
        response = await client.reply(7)
        assert await asyncio.wait_for(client.process.wait(), 10) == 1
        with pytest.raises(ProcessLookupError):
            os.kill(pid, 0)
        assert len(probe.requests_for(probe.env.model)) == 2
        assert (
            response["error"]["code"] == -32603
            and "Gateway connection lost" in response["error"]["message"]
        )
    await probe.restart_gateway()


@pytest.mark.parametrize(
    "number", [9007199254740992, -9007199254740992, 9007199254740993, 1e20, -0.0]
)
async def test_acp_t3_numbers_rejected_before_approval(
    probe: Probe, number: float
) -> None:
    await _configure(probe)
    probe.register(
        probe.env.model,
        Turn.of(
            tool_calls=[
                ToolCall(
                    alias("t3-code", NAME), {"nested": [{"v": number}]}, id="unsafe"
                )
            ]
        ),
        Turn.of(text="not executed"),
    )
    async with acp(probe, 2, *TRUST) as client:
        sid = await activate(client, "numbers")
        await client.request(3, "session/prompt", sessionId=sid, prompt=PROMPT)
        assert (await client.idle(sid))["stopReason"] == "end_turn"
        result = next(
            c
            for c in client.events(sid, "tool_call_update")
            if c.get("status") == "failed"
        )
        assert "JavaScript" in str(result)


async def test_acp_mcp_permission_preserves_backticks(probe: Probe) -> None:
    await _configure(probe)
    args = {
        "action": "echo",
        "nested": [{"`key`": r"Please read `README.md` and \u0060"}],
    }
    probe.register(
        probe.env.model,
        Turn.of(tool_calls=[ToolCall(alias("t3-code", NAME), args, id="quotes")]),
        Turn.of(text="done"),
    )
    async with acp(probe, 2, *TRUST) as client:
        sid = await activate(client, "quotes")
        card = await prompt_card(client, sid, 2, "session/request_permission")
        call = card["params"]["subject"]["toolCall"]
        title = call["title"]
        assert "`" not in title and title == card["params"]["title"]
        assert (
            json.loads(title.split("\n", 1)[1])
            == call["rawInput"]
            == {"server": "t3-code", "tool": NAME, "arguments": args}
        )
        await decide(client, card, "allow_once")
        tool = await rpc(client, "quotes", "tools/call")
        assert tool["params"]["params"] == {"name": NAME, "arguments": args}
        await answer_card(
            client, tool, result={"content": [{"type": "text", "text": "ok"}]}
        )
        assert (await client.idle(sid))["stopReason"] == "end_turn"


async def test_acp_mcp_failed_resume_requires_reactivation(probe: Probe) -> None:
    await _configure(probe)
    probe.register(probe.env.model, Turn.of(text="recovered"))
    async with acp(probe, 2, *TRUST) as client:
        sid = await activate(client, "old")
        await client.send(
            "session/resume", 5, sessionId=sid, cwd=client.cwd, mcpServers=[SERVER]
        )
        await disconnect(client, "old")
        connect_request = await expect(client, "mcp/connect")
        await answer_card(
            client, connect_request, error={"code": -32603, "message": "private-marker"}
        )
        error = (await client.reply(5))["error"]
        assert "MCP" in error["message"] and "private-marker" not in str(error)
        await client.send("session/prompt", 6, sessionId=sid, prompt=PROMPT)
        assert "Reactivate" in (await client.reply(6))["error"]["message"]
        assert not probe.requests_for(probe.env.model)
        assert await activate(client, "new", sessionId=sid) == sid
        client.updates.clear()
        await client.request(7, "session/prompt", sessionId=sid, prompt=PROMPT)
        assert (await client.idle(sid))["stopReason"] == "end_turn"
        assert alias("t3-code", NAME) in probe.context(probe.env.model).tool_names


@pytest.mark.skipif(os.name != "posix", reason="Unix process group and inherited pipes")
async def test_acp_stdio_reaps_helpers_after_leader_exit(probe: Probe) -> None:
    path, entry = stdio_fixture(probe, 2)
    script = probe.env.root / "server.py"
    script.write_text(
        STDIO.replace(
            'if method=="initialize":',
            """if method=="initialize":
        import subprocess
        helper=subprocess.Popen([sys.executable,"-I","-c","import time;time.sleep(15)"])
        with open(sys.argv[1]+".helper","w") as h:h.write(str(helper.pid))
        sys.exit(1)""",
        )
    )
    async with acp(probe, 2, "--trust-mcp-stdio", path) as client:
        await client.send("session/new", 2, cwd=client.cwd, mcpServers=[entry])
        error = (await client.reply(2))["error"]
        assert "disconnected" in error["message"]
        for filename in ("pid", "pid.helper"):
            await wait_reaped(int((probe.env.root / filename).read_text()))
        await client.request(3, "session/new", cwd=client.cwd, mcpServers=[])
