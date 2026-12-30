"""ACP MCP hosts over the ordinary remote tool protocol."""

from __future__ import annotations

import asyncio
import base64
import hashlib
import json
import os
import signal
import sys
from contextlib import AbstractAsyncContextManager, suppress
from pathlib import Path
from typing import Any

import pytest
from _probe_media_images import png
from _sdk_helpers import results_of
from test_acp_protocol import Acp, acp as start_acp, answer_card
from test_scoped_tools import ARGS, SCHEMA, _configure

from wing_probe import Driver, Probe, ToolCall, Turn

pytestmark = [
    pytest.mark.asyncio,
    pytest.mark.skipif(
        "WING_BIN" not in os.environ, reason="requires the built Rust CLI"
    ),
]

MODEL = "probe/acp-mcp"
NAME = "queue.item"
PROMPT = [{"type": "text", "text": "execute"}]
SERVER_NAME = "peer"
SERVER_ID = "custom-id"
SERVER = {"name": SERVER_NAME, "type": "acp", "serverId": SERVER_ID}
CONNECTION = "route"
HOST = "probe-host"


def acp(
    probe: Probe, version: int, *args: str, crash: bool = False
) -> AbstractAsyncContextManager[Acp]:
    return start_acp(probe, version, "--host-id", HOST, *args, crash=crash)


def alias(
    server: str, name: str, *, server_id: str | None = SERVER_ID, host: str = HOST
) -> str:
    identity = (
        f"stdio\0{server}" if server_id is None else f"acp\0{server}\0{server_id}"
    )
    digest = hashlib.sha256(f"{host}\0{identity}\0{name}".encode()).hexdigest()[:16]
    return f"mcp_{server}_{name.replace('.', '_')}_{digest}"


def spec(name: str = NAME) -> dict[str, Any]:
    return {
        "name": name,
        "description": "test item",
        "inputSchema": SCHEMA
        | {"examples": [{"bounds": [9007199254740993, 90.33333333333333]}]},
    }


async def next_non_update(client: Acp) -> dict[str, Any]:
    while True:
        frame = await client.read()
        if frame.get("method") == "session/update":
            continue
        return frame


async def next_mcp_request(
    client: Acp, connection: str | None = None, prompt_id: int | None = None
) -> dict[str, Any]:
    while True:
        frame = await client.read()
        if frame.get("method") == "session/update":
            continue
        if frame.get("method") == "session/request_permission":
            raise AssertionError(f"unexpected permission card: {frame}")
        if "method" not in frame:
            if prompt_id is not None and frame.get("id") == prompt_id:
                continue
            raise AssertionError(f"unexpected response while awaiting MCP: {frame}")
        assert frame["method"] == "mcp/message", frame
        params = frame["params"]
        if connection is not None:
            assert params["connectionId"] == connection, frame
        return frame


async def activate_proxy(
    client: Acp,
    *,
    server_name: str = SERVER_NAME,
    server_id: str = SERVER_ID,
    connection: str = CONNECTION,
    pages: list[dict[str, Any]] | None = None,
    restore: int | None = None,
    session_id: str | None = None,
    request_id: int | None = None,
) -> str:
    pages = pages if pages is not None else [{"tools": [spec()]}]
    params: dict[str, Any] = {
        "cwd": client.cwd,
        "mcpServers": [{"type": "acp", "name": server_name, "serverId": server_id}],
    }
    if session_id is not None:
        params["sessionId"] = session_id
    request_id = restore or request_id or 2
    method = "session/resume" if restore else "session/new"
    await client.send(method, request_id, **params)
    remaining = list(pages)
    while True:
        frame = await client.read()
        if frame.get("method") == "session/update":
            continue
        if frame.get("method") == "session/request_permission":
            raise AssertionError(f"unexpected permission card: {frame}")
        if frame.get("id") == request_id and "method" not in frame:
            assert "result" in frame, frame
            return frame["result"].get("sessionId") or session_id or ""
        assert frame["method"] == "mcp/connect", frame
        assert frame["params"] == {"serverId": server_id}, frame
        await connect_proxy(client, frame, connection, remaining)


async def connect_proxy(
    client: Acp, frame: dict[str, Any], connection: str, remaining: list[dict[str, Any]]
) -> None:
    await answer_card(client, frame, result={"connectionId": connection})
    while True:
        message = await next_mcp_request(client, connection)
        method_name = message["params"]["method"]
        if method_name == "initialize":
            await answer_card(
                client,
                message,
                result={
                    "serverInfo": {"name": "proxy", "version": "1"},
                    "protocolVersion": message["params"]["params"]["protocolVersion"],
                    "capabilities": {"tools": {"listChanged": True}},
                },
            )
        elif method_name == "notifications/initialized":
            assert "id" not in message
        elif method_name == "tools/list":
            assert remaining, "unexpected extra tools/list"
            await answer_card(client, message, result=remaining.pop(0))
            if not remaining:
                break
        else:
            raise AssertionError(f"unexpected MCP method {method_name}: {message}")


def agent_text(client: Acp, sid: str) -> str:
    return "".join(
        chunk["content"]["text"] for chunk in client.events(sid, "agent_message_chunk")
    )


async def send_prompt(
    client: Acp, sid: str, text: str = "run", request_id: int = 3
) -> None:
    await client.send(
        "session/prompt",
        request_id,
        sessionId=sid,
        prompt=[{"type": "text", "text": text}],
    )


async def wait_idle(client: Acp, sid: str) -> dict[str, Any]:
    while True:
        states = client.events(sid, "state_update")
        if states and states[-1]["state"] == "idle":
            return states[-1]
        frame = await client.read()
        if frame.get("method") == "mcp/message":
            raise AssertionError(f"unhandled MCP request before idle: {frame}")


async def finish_prompt(
    client: Acp, sid: str, version: int, request_id: int = 3
) -> dict[str, Any]:
    if version == 2:
        return await wait_idle(client, sid)
    reply = await client.reply(request_id)
    assert "result" in reply, reply
    return reply["result"]


async def wait_tool_call(
    client: Acp, connection: str = CONNECTION, prompt_id: int | None = 3
) -> dict[str, Any]:
    while True:
        frame = await next_mcp_request(client, connection, prompt_id)
        if frame["params"]["method"] == "tools/call":
            return frame


async def changed(client: Acp, connection: str = CONNECTION) -> None:
    await client.send(
        "mcp/message",
        connectionId=connection,
        method="notifications/tools/list_changed",
        params={},
    )


async def close_session(
    client: Acp,
    request_id: int,
    sid: str,
    connection: str | None = None,
) -> None:
    await client.send("session/close", request_id, sessionId=sid)
    while True:
        frame = await client.read()
        if frame.get("method") == "session/update":
            continue
        if "method" not in frame:
            assert frame.get("id") == request_id and "result" in frame, frame
            return
        assert frame["method"] != "session/request_permission", frame
        raise AssertionError(
            f"unexpected frame before close (connection={connection}): {frame}"
        )


async def wait_file(path: Path, timeout: float = 5.0) -> None:
    async with asyncio.timeout(timeout):
        while not path.exists():
            await asyncio.sleep(0.01)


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
        schema={"type":"object","properties":{"limit":{"const":9007199254740993},"ratio":{"const":90.33333333333333}}}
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


def stdio_fixture(
    probe: Probe,
    version: int,
    *,
    name: str = "fixture",
    extra_args: list[str] | None = None,
    env: list[dict[str, str]] | None = None,
) -> tuple[dict[str, Any], Path]:
    script = probe.env.root / "server.py"
    script.write_text(STDIO)
    marker = probe.env.root / "pid"
    entry: dict[str, Any] = {
        "name": name,
        "command": sys.executable,
        "args": ["-I", "-S", str(script), str(marker), *(extra_args or [])],
        "env": env
        if env is not None
        else [{"name": "FIXTURE_KEY", "value": "synthetic-private-value"}],
    }
    if version == 2:
        entry["type"] = "stdio"
    return entry, marker


def _check_stdio_schema(body: dict[str, Any], server: str = "fixture") -> None:
    declarations = {
        tool["function"]["name"]: tool["function"] for tool in body["tools"]
    }
    assert declarations[alias(server, "local", server_id=None)]["parameters"] == {
        "type": "object",
        "properties": {
            "limit": {"const": 9007199254740993},
            "ratio": {"const": 90.33333333333333},
        },
    }


@pytest.mark.probe_env(
    model=MODEL, models=[{"name": MODEL, "capabilities": {"vision": True}}]
)
async def test_acp_mcp_proxy_call_media_and_close_without_permission(
    probe: Probe,
) -> None:
    await _configure(probe)
    name = alias(SERVER_NAME, NAME)
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall(name, ARGS, id="record")]),
        Turn.of(text="done"),
    )
    image = png()
    encoded = base64.b64encode(image).decode("ascii")
    async with acp(probe, 2) as client:
        sid = await activate_proxy(client)
        listing = await probe.driver_required.http.list_tools()
        host_tool = next(tool for tool in listing["tools"] if tool["name"] == name)
        ref = host_tool["ref"]
        assert host_tool["namespace"] != "default"
        info = await probe.driver_required.http.get_session_info(sid)
        assert ref in info["tool_refs"]
        watched = await probe.driver_required.attach(sid)
        await send_prompt(client, sid)
        call = await wait_tool_call(client)
        assert call["params"]["params"] == {"name": NAME, "arguments": ARGS}
        await answer_card(
            client,
            call,
            result={
                "content": [
                    {"type": "text", "text": "one"},
                    {"type": "image", "mimeType": "image/png", "data": encoded},
                    {"type": "text", "text": "two"},
                ],
                "isError": False,
            },
        )
        end = await finish_prompt(client, sid, 2)
        assert end["stopReason"] == "end_turn"
        result = results_of(watched)["record"]
        assert result["tool_result"] == "one\ntwo"
        assert result["tool_success"] is True
        assert len(result["tool_media"]) == 1
        media_ref = result["tool_media"][0]
        assert media_ref["mime"] == "image/png" and media_ref["bytes"] == len(image)
        tool_message = next(
            message
            for message in probe.history(sid).messages()
            if message["role"] == "tool"
        )
        assert tool_message["content"] == "one\ntwo"
        assert tool_message["media"][0]["id"] == media_ref["id"]
        parameters = {
            tool["function"]["name"]: tool["function"]["parameters"]
            for tool in probe.request(MODEL, 0).body["tools"]
        }
        assert parameters[name] == spec()["inputSchema"]
        assert "data:image/png;base64," + encoded in json.dumps(
            probe.request(MODEL, 1).body
        )
        assert client.permission_requests == []
        user_messages = [
            message["content"]
            for message in probe.history(sid).messages()
            if message["role"] == "user"
        ]
        assert user_messages == ["run"]
        assert (
            "Available tools (full schema)" not in probe.history(sid).path.read_text()
        )
        await close_session(client, 4, sid, CONNECTION)
        assert any(
            tool["name"] == name
            for tool in (await probe.driver_required.http.list_tools())["tools"]
        )


@pytest.mark.probe_env(
    model=MODEL, models=[{"name": MODEL, "capabilities": {"vision": True}}]
)
@pytest.mark.parametrize("version", [1, 2])
async def test_acp_stdio_discovery_call_and_reap(probe: Probe, version: int) -> None:
    await _configure(probe)
    entry, marker = stdio_fixture(probe, version)
    name = alias("fixture", "local", server_id=None)
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall(name, {"n": 9007199254740993}, id="local")]),
        Turn.of(text="done"),
    )
    async with acp(probe, version) as client:
        sid = (
            await client.request(2, "session/new", cwd=client.cwd, mcpServers=[entry])
        )["sessionId"]
        watched = await probe.driver_required.attach(sid)
        await send_prompt(client, sid)
        end = await finish_prompt(client, sid, version)
        assert end["stopReason"] == "end_turn"
        assert client.permission_requests == []
        final = next(
            update
            for update in client.events(sid, "tool_call_update")
            if update.get("status") in {"completed", "failed"}
        )
        assert final["status"] == "completed" and "local reply" in str(final)
        _check_stdio_schema(probe.request(MODEL, 0).body)
        calls = marker.with_suffix(".calls").read_text().splitlines()
        assert len(calls) == 1
        assert "synthetic-private-value" not in str(client.updates)
        assert "synthetic-private-value" not in json.dumps(probe.request(MODEL, 0).body)
        assert "synthetic-private-value" not in probe.history(sid).path.read_text()
        for saved in probe.env.session_dir(sid).rglob("*"):
            if saved.is_file():
                assert b"synthetic-private-value" not in saved.read_bytes(), saved
        for log in probe.env.root.glob("*.log"):
            assert "synthetic-private-value" not in log.read_text(errors="replace")
        pid = int(marker.read_text())
        await close_session(client, 4, sid)
        await client.request(5, "session/list")
        os.kill(pid, 0)
    await wait_reaped(pid)
    assert watched.session_id == sid


@pytest.mark.probe_env(model=MODEL)
async def test_acp_stdio_spec_is_received_without_trust_file(probe: Probe) -> None:
    await _configure(probe)
    entry, marker = stdio_fixture(
        probe,
        2,
        name="custom-name",
        extra_args=["extra"],
        env=[{"name": "FIXTURE_KEY", "value": "synthetic-private-value"}],
    )
    name = alias("custom-name", "local", server_id=None)
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall(name, {}, id="custom")]),
        Turn.of(text="done"),
    )
    async with acp(probe, 2) as client:
        sid = (
            await client.request(2, "session/new", cwd=client.cwd, mcpServers=[entry])
        )["sessionId"]
        await send_prompt(client, sid)
        end = await finish_prompt(client, sid, 2)
        assert end["stopReason"] == "end_turn"
        assert client.permission_requests == []
        _check_stdio_schema(probe.request(MODEL, 0).body, "custom-name")
        assert len(marker.with_suffix(".calls").read_text().splitlines()) == 1

        broken_marker = marker.with_name("broken-pid")
        bad_entry = entry | {
            "name": "broken",
            "args": [
                entry["args"][0],
                entry["args"][1],
                entry["args"][2],
                str(broken_marker),
            ],
            "env": [],
        }
        await client.send("session/new", 6, cwd=client.cwd, mcpServers=[bad_entry])
        error = (await client.reply(6))["error"]
        assert error["code"] == -32603 and (
            "start" in error["message"] or "disconnected" in error["message"]
        ), error
        assert not broken_marker.exists()
        for invalid in [
            [entry, entry],
            [entry | {"type": "http", "url": "https://private-marker"}],
            [entry | {"type": "sse"}],
            [entry | {"extra": True}],
            [entry | {"command": "python3"}],
            [entry | {"env": entry["env"] * 2}],
        ]:
            await client.send("session/new", 7, cwd=client.cwd, mcpServers=invalid)
            error = (await client.reply(7))["error"]
            assert error["code"] == -32602, (invalid, error)
            assert "private-marker" not in str(error)
        await close_session(client, 8, sid)
        pid = int(marker.read_text())
        os.kill(pid, 0)
    await wait_reaped(pid)


def _assert_stdio_disconnect(
    probe: Probe, client: Acp, sid: str, name: str, call_id: str
) -> None:
    history = probe.history(sid)
    history.assert_tool_pairing()
    messages = history.messages()
    assert [
        call["name"]
        for message in messages
        for call in message.get("tool_calls") or []
        if call["id"] == call_id
    ] == [name]
    (result,) = [
        message
        for message in messages
        if message["role"] == "tool" and message["tool_call_id"] == call_id
    ]
    assert result["tool_success"] is False
    # The process, its monitor or gateway catalog withdrawal can settle the same call first.
    assert result["content"] in {
        "MCP process disconnected.",
        "MCP tool unavailable: upstream disconnected.",
        f"remote tool call aborted: tool '{name}' unavailable (removed or changed)",
    }
    assert [
        (update["status"], update["rawOutput"])
        for update in client.events(sid, "tool_call_update")
        if update.get("toolCallId") == call_id
        and update.get("status") in {"failed", "completed"}
    ] == [("failed", result["content"])]


@pytest.mark.probe_env(model=MODEL)
async def test_acp_stdio_cancel_exit_and_automatic_recovery(probe: Probe) -> None:
    await _configure(probe)
    entry, marker = stdio_fixture(probe, 2)
    name = alias("fixture", "local", server_id=None)
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall(name, {"hold": True}, id="held")]),
        Turn.of(tool_calls=[ToolCall(name, {"exit": True}, id="exit")]),
        Turn.of(text="after"),
        Turn.of(tool_calls=[ToolCall(name, {}, id="retry")]),
        Turn.of(text="reconnected"),
    )
    async with acp(probe, 2) as client:
        sid = (
            await client.request(2, "session/new", cwd=client.cwd, mcpServers=[entry])
        )["sessionId"]
        original = int(marker.read_text())
        await send_prompt(client, sid)
        await wait_file(marker.with_suffix(".calls"))
        await client.send("session/cancel", sessionId=sid)
        end = await wait_idle(client, sid)
        assert end["stopReason"] == "cancelled"
        await wait_file(marker.with_suffix(".cancelled"))
        assert (
            marker.with_suffix(".cancelled").read_text()
            == marker.with_suffix(".calls").read_text().strip()
        )

        client.updates.clear()
        await send_prompt(client, sid)
        end = await wait_idle(client, sid)
        assert end["stopReason"] == "end_turn"
        _assert_stdio_disconnect(probe, client, sid, name, "exit")
        async with asyncio.timeout(5):
            while True:
                try:
                    os.kill(original, 0)
                except ProcessLookupError:
                    break
                await asyncio.sleep(0.01)
        async with asyncio.timeout(5):
            while marker.read_text() in ("", str(original)):
                await asyncio.sleep(0.01)
        await wait_tool_listed(probe, name)
        assert int(marker.read_text()) != original
        client.updates.clear()
        await send_prompt(client, sid)
        end = await wait_idle(client, sid)
        assert end["stopReason"] == "end_turn"
        assert any(
            update.get("status") == "completed" and update.get("toolCallId") == "retry"
            for update in client.events(sid, "tool_call_update")
        )
        assert name in probe.last_request(MODEL).context().tool_names
        await close_session(client, 7, sid)
        pid = int(marker.read_text())
        os.kill(pid, 0)
    await wait_reaped(pid)


@pytest.mark.probe_env(model=MODEL)
@pytest.mark.parametrize(
    ("version", "restore"),
    [(1, "session/load"), (1, "session/resume"), (2, "session/resume")],
)
async def test_acp_stdio_restore_during_restart(
    probe: Probe, version: int, restore: str
) -> None:
    await _configure(probe)
    entry, marker = stdio_fixture(probe, version)
    name = alias("fixture", "local", server_id=None)
    ref = f"{HOST}.{name}"
    http = probe.driver_required.http
    probe.register(
        MODEL,
        Turn.of(text="chat while restarting"),
        Turn.of(tool_calls=[ToolCall(name, {}, id="recovered")]),
        Turn.of(text="done"),
    )
    async with acp(probe, version, "--tools", "") as client:
        params = {"cwd": client.cwd, "mcpServers": [entry]}
        sid = (await client.request(2, "session/new", **params))["sessionId"]
        assert (await http.get_session_info(sid))["tool_refs"] == [ref]
        await close_session(client, 3, sid)
        original = int(marker.read_text())
        # Keep the replacement process in initialize until the restore and prompt have finished.
        pause = marker.with_suffix(".pause")
        pause.touch()
        (probe.env.root / "server.py").write_text(
            STDIO.replace(
                'if method=="initialize":',
                """if method=="initialize":
        import time
        open(sys.argv[1]+".restarting","w").close()
        while os.path.exists(sys.argv[1]+".pause"): time.sleep(0.01)""",
            )
        )
        os.kill(original, signal.SIGTERM)
        await wait_reaped(original)
        await wait_file(marker.with_suffix(".restarting"))
        replacement = int(marker.read_text())
        await wait_tool_listed(probe, name, present=False)
        await client.request(4, restore, sessionId=sid, **params)
        await client.send("session/new", 5, **params)
        error = (await client.reply(5))["error"]
        assert (
            error["code"] == -32603
            and "restarting" in error["message"]
            and "retry" in error["message"]
        )
        assert "synthetic-private-value" not in str(error)
        await send_prompt(client, sid, request_id=6)
        assert (await finish_prompt(client, sid, version, 6))[
            "stopReason"
        ] == "end_turn"
        assert agent_text(client, sid) == "chat while restarting"
        info = await http.get_session_info(sid)
        assert info["tool_refs"] == [ref] and info["tools"] == []
        assert probe.context(MODEL, 0).tool_names == [name]
        pause.unlink()
        await wait_tool_listed(probe, name)
        assert int(marker.read_text()) == replacement
        client.updates.clear()
        await send_prompt(client, sid, request_id=7)
        assert (await finish_prompt(client, sid, version, 7))[
            "stopReason"
        ] == "end_turn"
        assert any(
            update.get("toolCallId") == "recovered"
            and update.get("status") == "completed"
            and update["rawOutput"] == "local reply"
            for update in client.events(sid, "tool_call_update")
        )
        assert (await http.get_session_info(sid))["tool_refs"] == [ref]
        assert len(marker.with_suffix(".calls").read_text().splitlines()) == 1
    await wait_reaped(replacement)


@pytest.mark.probe_env(model=MODEL)
async def test_acp_mcp_proxy_failed_activation_and_resume(probe: Probe) -> None:
    await _configure(probe)
    model = probe.env.model
    probe.register(model, Turn.of(text="still active"), Turn.of(text="recovered"))
    async with acp(probe, 2) as client:
        for invalid in [
            [
                {"name": "dup", "command": "/bin/sh", "args": [], "env": []},
                {"name": "dup", "command": "/bin/sh", "args": [], "env": []},
            ],
            [{"type": "http", "name": "remote", "url": "https://private-marker"}],
            [{"type": "sse", "name": "remote", "url": "https://private-marker"}],
            [{"type": "acp", "name": "peer", "serverId": ""}],
            [{"type": "acp", "name": "peer", "serverId": "s", "extra": True}],
            [
                {
                    "type": "stdio",
                    "name": "missing",
                    "command": "/nonexistent-mcp",
                    "args": [],
                    "env": [],
                }
                | {"command": "python3"}
            ],
        ]:
            await client.send("session/new", 2, cwd=client.cwd, mcpServers=invalid)
            error = (await client.reply(2))["error"]
            assert error["code"] == -32602, (invalid, error)
            assert "private-marker" not in str(error)

        await client.send("session/new", 2, cwd=client.cwd, mcpServers=[SERVER])
        connect = await next_non_update(client)
        assert connect["method"] == "mcp/connect"
        assert connect["params"] == {"serverId": SERVER_ID}
        await answer_card(client, connect, result={"connectionId": "duplicate"})
        hello = await next_mcp_request(client, "duplicate")
        assert hello["params"]["method"] == "initialize"
        await answer_card(
            client,
            hello,
            result={
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "dup", "version": "1"},
            },
        )
        initialized = await next_mcp_request(client, "duplicate")
        assert initialized["params"]["method"] == "notifications/initialized"
        listing = await next_mcp_request(client, "duplicate")
        await answer_card(client, listing, result={"tools": [spec(), spec()]})
        disconnect = await next_non_update(client)
        assert disconnect["method"] == "mcp/disconnect"
        await answer_card(client, disconnect, result={})
        error = (await client.reply(2))["error"]
        assert "Duplicate" in error["message"] and "private" not in error["message"]

        sid = await activate_proxy(client, server_id="first", connection="one")
        first_name = alias(SERVER_NAME, NAME, server_id="first")
        listing = await probe.driver_required.http.list_tools()
        assert any(tool["name"] == first_name for tool in listing["tools"])
        await client.send(
            "session/resume",
            5,
            cwd=client.cwd,
            sessionId=sid,
            mcpServers=[SERVER | {"serverId": "second"}],
        )
        rejected = await next_non_update(client)
        assert rejected["method"] == "mcp/connect", rejected
        assert rejected["params"] == {"serverId": "second"}
        await answer_card(
            client,
            rejected,
            error={"code": -32603, "message": "private-marker"},
        )
        assert "result" in await client.reply(5)
        retry = await next_non_update(client)
        assert retry["method"] == "mcp/connect" and retry["params"] == {
            "serverId": "second"
        }
        # Reusing a pending upstream must not start another attempt or block other attachments.
        await client.request(
            10,
            "session/resume",
            cwd=client.cwd,
            sessionId=sid,
            mcpServers=[SERVER | {"serverId": "second"}],
        )
        listing = await probe.driver_required.http.list_tools()
        assert any(tool["name"] == first_name for tool in listing["tools"])
        await send_prompt(client, sid, request_id=6)
        assert "result" in await client.reply(6)
        assert (await wait_idle(client, sid))["stopReason"] == "end_turn"
        assert agent_text(client, sid) == "still active"
        assert first_name in probe.context(model, 0).tool_names

        sid = await activate_proxy(
            client,
            server_id="third",
            connection="three",
            restore=7,
            session_id=sid,
        )
        third_name = alias(SERVER_NAME, NAME, server_id="third")
        client.updates.clear()
        await send_prompt(client, sid, request_id=8)
        assert "result" in await client.reply(8)
        end = await wait_idle(client, sid)
        assert end["stopReason"] == "end_turn"
        assert third_name not in probe.context(model, 1).tool_names
        assert first_name in probe.context(model, 1).tool_names
        info = await probe.driver_required.http.get_session_info(sid)
        assert [ref for ref in info["tool_refs"] if ref.startswith(HOST + ".")] == [
            f"{HOST}.{first_name}"
        ]
        await wait_tool_listed(probe, third_name)
        await connect_proxy(client, retry, "two", [{"tools": [spec()]}])
        await wait_tool_listed(probe, alias(SERVER_NAME, NAME, server_id="second"))
        assert (await probe.driver_required.http.get_session_info(sid))[
            "tool_refs"
        ] == info["tool_refs"]
        await close_session(client, 9, sid, "three")


@pytest.mark.probe_env(
    model=MODEL, models=[{"name": MODEL, "capabilities": {"vision": True}}]
)
async def test_acp_mcp_restricted_templates_and_cross_clients(probe: Probe) -> None:
    templates = [
        {
            "name": "no-glob-grep",
            "model": MODEL,
            "default": False,
            "system_prompt": "No glob or grep.",
            "tools": ["Bash", "Read", "Write", "Edit", "AskUserQuestion"],
            "skills": [],
            "rules": [],
        },
        {
            "name": "no-ask",
            "model": MODEL,
            "default": False,
            "system_prompt": "No ask.",
            "tools": ["Bash", "Read", "Write", "Edit", "Glob", "Grep"],
            "skills": [],
            "rules": [],
        },
    ]
    await _configure(probe, templates=templates)
    image = png()
    encoded = base64.b64encode(image).decode("ascii")
    executions: list[str] = []

    async def run_wing(args: list[str]) -> tuple[int, str, str]:
        env = probe.env.env_vars()
        env["WING_GATEWAY_CMD"] = str(probe.env.root / "no-autostart")
        env.pop("WING_SESSION_ID", None)
        child = await asyncio.create_subprocess_exec(
            os.environ["WING_BIN"],
            *args,
            cwd=probe.workspace,
            env=env,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        stdout, stderr = await asyncio.wait_for(child.communicate(), timeout=20)
        return child.returncode or 0, stdout.decode(), stderr.decode()

    variants = [
        ("no-glob-grep", ["--agent", "no-glob-grep"]),
        ("no-ask", ["--agent", "no-ask"]),
        ("explicit", ["--tools", "Read"]),
    ]
    all_turns: list[Turn] = []
    for variant, _ in variants:
        variant_name = alias(SERVER_NAME, NAME, server_id=f"{variant}-id")
        all_turns.extend(
            [
                Turn.of(tool_calls=[ToolCall(variant_name, ARGS, id="a")]),
                Turn.of(text="a done"),
                Turn.of(tool_calls=[ToolCall(variant_name, ARGS, id="b")]),
                Turn.of(text="b done"),
                Turn.of(tool_calls=[ToolCall(variant_name, ARGS, id="c")]),
                Turn.of(text="c done"),
                Turn.of(text="b removed"),
                Turn.of(tool_calls=[ToolCall(variant_name, ARGS, id="c2")]),
                Turn.of(text="c2 done"),
            ]
        )
    probe.register(MODEL, *all_turns)
    for variant, args in variants:
        connection = f"{variant}-route"
        server_id = f"{variant}-id"
        name = alias(SERVER_NAME, NAME, server_id=server_id)
        async with acp(probe, 2, *args) as client:
            sid = await activate_proxy(
                client, server_id=server_id, connection=connection
            )
            watched = await probe.driver_required.attach(sid)
            base = len(probe.requests_for(MODEL))
            await send_prompt(client, sid)
            call = await wait_tool_call(client, connection)
            executions.append("a")
            await answer_card(
                client, call, result={"content": [{"type": "text", "text": "ok"}]}
            )
            end = await finish_prompt(client, sid, 2)
            assert end["stopReason"] == "end_turn"
            assert results_of(watched)["a"]["tool_result"] == "ok"
            tools = set(probe.context(MODEL, base).tool_names)
            assert name in tools
            if variant == "no-glob-grep":
                assert "Glob" not in tools and "Grep" not in tools
            elif variant == "no-ask":
                assert "AskUserQuestion" not in tools
            else:
                assert tools == {"Read", name}
            assert client.permission_requests == []

            listing = await probe.driver_required.http.list_tools()
            host_tool = next(tool for tool in listing["tools"] if tool["name"] == name)
            ref = host_tool["ref"]

            b_driver = await Driver.connect(probe.env)
            try:
                b = await b_driver.session(model=MODEL, tools=["Read"])
                code, out, err = await run_wing(
                    ["update", b.session_id, "--tools", f"Read,{ref}"]
                )
                assert code == 0, (out, err)
                assert ref in (await b.info())["tool_refs"]
                b_base = len(probe.requests_for(MODEL))
                b_task = asyncio.create_task(b.chat(f"{variant}-b", within=30))
                b_call = await wait_tool_call(client, connection, prompt_id=None)
                executions.append("b")
                await answer_card(
                    client,
                    b_call,
                    result={
                        "content": [
                            {"type": "text", "text": "b ok"},
                            {
                                "type": "image",
                                "mimeType": "image/png",
                                "data": encoded,
                            },
                        ]
                    },
                )
                assert (await b_task).data["subtype"] == "success"
                b_result = results_of(b)["b"]
                assert b_result["tool_result"] == "b ok"
                assert len(b_result["tool_media"]) == 1
                assert b_result["tool_media"][0]["bytes"] == len(image)
                b_tool_message = next(
                    message
                    for message in probe.history(b.session_id).messages()
                    if message["role"] == "tool"
                )
                assert b_tool_message["content"] == "b ok"
                assert (
                    b_tool_message["media"][0]["id"] == b_result["tool_media"][0]["id"]
                )
                assert "data:image/png;base64," + encoded in json.dumps(
                    probe.request(MODEL, b_base + 1).body["messages"]
                )
                assert {name, "Read"} <= set(probe.context(MODEL, b_base).tool_names)
                assert ref in (await b.info())["tool_refs"]

                c = await probe.session(model=MODEL, tools=[ref])
                c_base = len(probe.requests_for(MODEL))
                c_task = asyncio.create_task(c.chat(f"{variant}-c", within=30))
                c_call = await wait_tool_call(client, connection, prompt_id=None)
                executions.append("c")
                await answer_card(
                    client,
                    c_call,
                    result={"content": [{"type": "text", "text": "c ok"}]},
                )
                assert (await c_task).data["subtype"] == "success"
                assert results_of(c)["c"]["tool_result"] == "c ok"
                _assert_tool_schema_for(probe.request(MODEL, c_base).body, name)

                code, out, err = await run_wing(
                    ["update", b.session_id, "--tools", "Read"]
                )
                assert code == 0, (out, err)
                assert (await b.info())["tool_refs"] == ["Read"]
                removed_base = len(probe.requests_for(MODEL))
                assert (await b.chat(f"{variant}-b-removed")).data[
                    "subtype"
                ] == "success"
                assert (
                    probe.request(MODEL, removed_base).body["tools"]
                    == probe.request(MODEL, b_base).body["tools"]
                )
                await b_driver.close()
                c2_base = len(probe.requests_for(MODEL))
                c2_task = asyncio.create_task(c.chat(f"{variant}-c2", within=30))
                c2_call = await wait_tool_call(client, connection, prompt_id=None)
                executions.append("c2")
                await answer_card(
                    client,
                    c2_call,
                    result={"content": [{"type": "text", "text": "c2 ok"}]},
                )
                assert (await c2_task).data["subtype"] == "success"
                assert results_of(c)["c2"]["tool_result"] == "c2 ok"
                assert name in probe.context(MODEL, c2_base).tool_names
            finally:
                with suppress(Exception):
                    await b_driver.close()
            assert client.permission_requests == []
            assert executions[-4:] == ["a", "b", "c", "c2"]
            for session_id, expected_user in [
                (sid, ["run"]),
                (b.session_id, [f"{variant}-b", f"{variant}-b-removed"]),
                (c.session_id, [f"{variant}-c", f"{variant}-c2"]),
            ]:
                saved = probe.history(session_id)
                assert [
                    message["content"]
                    for message in saved.messages()
                    if message["role"] == "user" and message.get("sender") != "system"
                ] == expected_user
                reminders = [
                    msg["content"]
                    for msg in saved.messages()
                    if msg.get("sender") == "system"
                    and "Available tools (full schema)" in msg["content"]
                ]
                if session_id == b.session_id:
                    assert len(reminders) == 1 and f"Removed: {name}" in reminders[0]
                else:
                    assert not reminders
            await close_session(client, 10, sid, connection)
            assert any(
                tool["name"] == name
                for tool in (await probe.driver_required.http.list_tools())["tools"]
            )


def _assert_tool_schema_for(body: dict[str, Any], name: str) -> None:
    declarations = {
        tool["function"]["name"]: tool["function"]["parameters"]
        for tool in body["tools"]
    }
    assert declarations[name] == spec()["inputSchema"]


async def wait_method(
    client: Acp, method: str, *, prompt_id: int | None = None
) -> dict[str, Any]:
    while True:
        frame = await client.read()
        if frame.get("method") == "session/update":
            continue
        if frame.get("method") == method:
            return frame
        if "method" not in frame and frame.get("id") == prompt_id:
            continue
        raise AssertionError(f"expected {method}, got {frame}")


async def wait_tools_list(client: Acp, connection: str) -> dict[str, Any]:
    request = await next_mcp_request(client, connection)
    assert request["params"]["method"] == "tools/list", request
    return request


@pytest.mark.probe_env(model=MODEL)
async def test_acp_mcp_paginated_refresh_and_changed_during_pagination(
    probe: Probe,
) -> None:
    await _configure(probe)
    probe.register(MODEL, Turn.of(text="stable"))
    async with acp(probe, 2) as client:
        sid = await activate_proxy(
            client,
            connection="changing",
            pages=[{"tools": [spec("initial")]}],
        )
        await changed(client, "changing")
        first = await wait_tools_list(client, "changing")
        assert first["params"]["params"] == {}
        await answer_card(
            client,
            first,
            result={"tools": [spec("removed")], "nextCursor": "offset1"},
        )
        second = await wait_tools_list(client, "changing")
        assert second["params"]["params"] == {"cursor": "offset1"}
        await changed(client, "changing")
        await answer_card(
            client,
            second,
            result={"tools": [spec("new_second")]},
        )
        retry = await wait_tools_list(client, "changing")
        assert retry["params"]["params"] == {}
        await answer_card(
            client,
            retry,
            result={"tools": [spec("new_first"), spec("new_second")]},
        )
        await wait_tool_listed(probe, alias(SERVER_NAME, "new_first"))
        await send_prompt(client, sid, request_id=7)
        assert "result" in await client.reply(7)
        end = await wait_idle(client, sid)
        assert end["stopReason"] == "end_turn"
        expected = {alias(SERVER_NAME, "initial")}
        assert {
            n for n in probe.context(MODEL, 0).tool_names if n.startswith("mcp_")
        } == expected
        listing = await probe.driver_required.http.list_tools()
        assert {
            tool["name"] for tool in listing["tools"] if tool["namespace"] != "default"
        } == {alias(SERVER_NAME, "new_first"), alias(SERVER_NAME, "new_second")}
        assert client.permission_requests == []
        await close_session(client, 4, sid, "changing")


@pytest.mark.probe_env(model=MODEL)
async def test_acp_mcp_unstable_catalog_retries_in_background(probe: Probe) -> None:
    await _configure(probe)
    probe.register(MODEL, Turn.of(text="stable"))
    async with acp(probe, 2) as client:
        sid = await activate_proxy(client, connection="unstable")
        await changed(client, "unstable")
        for n in range(3):
            page = await wait_tools_list(client, "unstable")
            assert page["params"]["params"] == {}
            await changed(client, "unstable")
            await answer_card(client, page, result={"tools": [spec(f"stale{n}")]})
        page = await wait_tools_list(client, "unstable")
        assert page["params"]["params"] == {}
        await wait_tool_listed(probe, alias(SERVER_NAME, NAME))
        await answer_card(client, page, result={"tools": [spec("final")]})
        await wait_tool_listed(probe, alias(SERVER_NAME, "final"))
        await send_prompt(client, sid, request_id=5)
        assert "result" in await client.reply(5)
        end = await wait_idle(client, sid)
        assert end["stopReason"] == "end_turn"
        assert {
            n for n in probe.context(MODEL, 0).tool_names if n.startswith("mcp_")
        } == {alias(SERVER_NAME, NAME)}
        assert client.permission_requests == []
        await close_session(client, 6, sid, "unstable")


@pytest.mark.probe_env(model=MODEL)
async def test_acp_mcp_cancel_refresh(probe: Probe) -> None:
    await _configure(probe)
    probe.register(
        MODEL, Turn.of(text="cancelled", first_delay=2), Turn.of(text="no tools")
    )
    async with acp(probe, 2) as client:
        sid = await activate_proxy(client, connection="refresh")
        await changed(client, "refresh")
        request = await wait_tools_list(client, "refresh")
        await send_prompt(client, sid, request_id=3)
        assert "result" in await client.reply(3)
        async with asyncio.timeout(5):
            while not probe.requests_for(MODEL):
                await asyncio.sleep(0.01)
        await client.send("session/cancel", sessionId=sid)
        assert (await wait_idle(client, sid))["stopReason"] == "cancelled"
        client.updates.clear()
        await answer_card(client, request, result={"tools": [spec("late")]})
        await send_prompt(client, sid, request_id=4)
        assert "result" in await client.reply(4)
        end = await wait_idle(client, sid)
        assert end["stopReason"] == "end_turn"
        await wait_tool_listed(probe, alias(SERVER_NAME, "late"))
        assert (
            probe.request(MODEL, 0).body["tools"]
            == probe.request(MODEL, 1).body["tools"]
        )
        assert alias(SERVER_NAME, "late") not in probe.context(MODEL, 1).tool_names
        assert alias(SERVER_NAME, NAME) in probe.context(MODEL, 1).tool_names
        assert client.permission_requests == []
        await close_session(client, 5, sid, "refresh")


@pytest.mark.probe_env(model=MODEL)
async def test_acp_mcp_gateway_timeout_cancels_and_ignores_late_result(
    probe: Probe,
) -> None:
    await _configure(probe, remote_tool_timeout=1)
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall(alias(SERVER_NAME, NAME), ARGS)]),
        Turn.of(text="timed out"),
    )
    async with acp(probe, 2) as client:
        sid = await activate_proxy(client, connection="timeout")
        await send_prompt(client, sid)
        call = await wait_tool_call(client, "timeout")
        cancelled = await wait_method(client, "$/cancel_request", prompt_id=3)
        assert cancelled["params"]["requestId"] == call["id"]
        await answer_card(
            client,
            call,
            result={"content": [{"type": "text", "text": "expired"}]},
        )
        end = await wait_idle(client, sid)
        assert end["stopReason"] == "end_turn"
        assert "expired" not in str(client.updates)
        assert any(
            update.get("status") == "failed"
            for update in client.events(sid, "tool_call_update")
        )
        assert client.permission_requests == []
        await close_session(client, 4, sid, "timeout")


LOSSY = ["18446744073709551617", "0.123456789012345678901", "1.0e-500", "1.0e500"]


@pytest.mark.probe_env(model=MODEL)
@pytest.mark.parametrize("number", LOSSY)
async def test_acp_mcp_lossy_arguments_are_call_errors(
    probe: Probe, number: str
) -> None:
    await _configure(probe)
    name = alias(SERVER_NAME, NAME)
    bounds = [9007199254740991, -9007199254740991, 0.375, 90.33333333333333]
    probe.register(
        MODEL,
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
    async with acp(probe, 2) as client:
        sid = await activate_proxy(client, connection="precision")
        await send_prompt(client, sid)
        end = await wait_idle(client, sid)
        assert end["stopReason"] == "end_turn"
        result = next(
            update
            for update in client.events(sid, "tool_call_update")
            if update.get("status") == "failed"
            and update.get("toolCallId") == "invalid-number"
        )
        assert "lossless" in str(result)
        assert "lossless" in str(probe.request(MODEL, 1).body["messages"])
        client.updates.clear()
        await send_prompt(client, sid)
        call = await wait_tool_call(client, "precision")
        assert call["params"]["params"]["arguments"]["bounds"] == bounds
        await answer_card(
            client, call, result={"content": [{"type": "text", "text": "ok"}]}
        )
        await wait_idle(client, sid)
        assert client.permission_requests == []
        await close_session(client, 4, sid, "precision")


@pytest.mark.probe_env(model=MODEL)
@pytest.mark.parametrize(
    "number", [9007199254740992, -9007199254740992, 9007199254740993, 1e20, -0.0]
)
async def test_acp_proxy_unsafe_numbers_rejected_without_permission(
    probe: Probe, number: float
) -> None:
    await _configure(probe)
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[
                ToolCall(
                    alias(SERVER_NAME, NAME),
                    {"nested": [{"v": number}]},
                    id="unsafe",
                )
            ]
        ),
        Turn.of(text="not executed"),
    )
    async with acp(probe, 2) as client:
        sid = await activate_proxy(client, connection="numbers")
        await send_prompt(client, sid)
        end = await wait_idle(client, sid)
        assert end["stopReason"] == "end_turn"
        result = next(
            update
            for update in client.events(sid, "tool_call_update")
            if update.get("status") == "failed"
        )
        assert "JavaScript" in str(result)
        assert client.permission_requests == []
        await close_session(client, 4, sid, "numbers")


@pytest.mark.probe_env(model=MODEL)
@pytest.mark.parametrize("transport", ["stdio", "acp"])
@pytest.mark.parametrize("number", LOSSY)
async def test_acp_mcp_list_precision_at_first_decode(
    probe: Probe, number: str, transport: str
) -> None:
    await _configure(probe)

    def raw_page(request_id: str) -> str:
        item = spec() | {
            "inputSchema": {"type": "object", "properties": {"n": {"const": "RAW"}}}
        }
        return json.dumps(
            {"jsonrpc": "2.0", "id": request_id, "result": {"tools": [item]}}
        ).replace('"RAW"', number)

    if transport == "stdio":
        entry, marker = stdio_fixture(probe, 2)
        marker.with_suffix(".page").write_text(raw_page("REQUEST_ID"))
        async with acp(probe, 2) as client:
            await client.send("session/new", 2, cwd=client.cwd, mcpServers=[entry])
            error = (await client.reply(2))["error"]
            assert "lossless" in str(error) and number not in str(error)
            assert not probe.requests_for(MODEL)
            await client.request(9, "session/new", cwd=client.cwd, mcpServers=[])
    else:
        async with acp(probe, 2) as client:
            await client.send(
                "session/new",
                2,
                cwd=client.cwd,
                mcpServers=[
                    {"type": "acp", "name": SERVER_NAME, "serverId": SERVER_ID}
                ],
            )
            connect_req = await next_non_update(client)
            assert connect_req["method"] == "mcp/connect"
            await answer_card(client, connect_req, result={"connectionId": "precision"})
            hello = await next_mcp_request(client, "precision")
            assert hello["params"]["method"] == "initialize"
            await answer_card(
                client,
                hello,
                result={
                    "serverInfo": {"name": "test", "version": "1"},
                    "protocolVersion": "2025-06-18",
                    "capabilities": {"tools": {}},
                },
            )
            await next_mcp_request(client, "precision")
            page = await wait_tools_list(client, "precision")
            await answer_card(
                client,
                page,
                result={"tools": [spec("first")], "nextCursor": "next"},
            )
            page = await wait_tools_list(client, "precision")
            line = raw_page(page["id"])
            assert client.process.stdin
            client.process.stdin.write(line.encode() + b"\n")
            await client.process.stdin.drain()
            disconnect = await next_non_update(client)
            assert disconnect["method"] == "mcp/disconnect"
            await answer_card(client, disconnect, result={})
            error = (await client.reply(2))["error"]
            assert "lossless" in str(error) and number not in str(error)
            assert not probe.requests_for(MODEL)
            await client.request(9, "session/new", cwd=client.cwd, mcpServers=[])


@pytest.mark.probe_env(model=MODEL)
async def test_acp_mcp_oversized_catalog_does_not_disconnect_others(
    probe: Probe,
) -> None:
    await _configure(probe)
    async with acp(probe, 2) as client:
        other = (await client.request(9, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        sid = await activate_proxy(client, connection="huge")
        await changed(client, "huge")
        for n in range(5):
            frame = await wait_tools_list(client, "huge")
            tool = spec(str(n)) | {"description": "x" * 3_500_000}
            await answer_card(
                client,
                frame,
                result={"tools": [tool], "nextCursor": str(n) if n < 4 else None},
            )
        retry = await wait_tools_list(client, "huge")
        assert retry["params"]["params"] == {}
        await wait_tool_listed(probe, alias(SERVER_NAME, NAME))
        await answer_card(client, retry, result={"tools": [spec("small")]})
        await wait_tool_listed(probe, alias(SERVER_NAME, "small"))
        assert not probe.requests_for(MODEL)
        assert client.permission_requests == []
        await close_session(client, 4, sid, "huge")
        await close_session(client, 5, other)


async def wait_reaped(pid: int) -> None:
    async with asyncio.timeout(5):
        while True:
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                return
            await asyncio.sleep(0.01)


@pytest.mark.probe_env(model=MODEL)
@pytest.mark.parametrize("version", [1, 2])
async def test_acp_stdio_broken_pipe_is_local(probe: Probe, version: int) -> None:
    await _configure(probe)
    entry, marker = stdio_fixture(probe, version)
    marker.with_suffix(".broken").touch()
    name = alias("fixture", "local", server_id=None)
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall(name, {}, id="broken")]),
        Turn.of(text="failed locally"),
        Turn.of(text="other survived"),
    )
    async with acp(probe, version) as client:
        other = (await client.request(7, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        sid = (
            await client.request(2, "session/new", cwd=client.cwd, mcpServers=[entry])
        )["sessionId"]
        pid = int(marker.read_text())
        await send_prompt(client, sid)
        end = await finish_prompt(client, sid, version)
        assert end["stopReason"] == "end_turn"
        _assert_stdio_disconnect(probe, client, sid, name, "broken")
        await send_prompt(client, other)
        end = await finish_prompt(client, other, version)
        assert end["stopReason"] == "end_turn" and "other survived" in str(
            client.events(other, "agent_message_chunk")
        )
        assert client.permission_requests == []
        await close_session(client, 9, sid)
        await wait_reaped(pid)


@pytest.mark.probe_env(model=MODEL)
async def test_acp_stdio_cancel_during_partial_write(probe: Probe) -> None:
    await _configure(probe)
    entry, marker = stdio_fixture(probe, 2)
    name = alias("fixture", "local", server_id=None)
    huge = {"stop_reading": True, "body": "x" * 100_000}
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[
                ToolCall(name, huge, id="first"),
                ToolCall(name, huge, id="blocked"),
            ]
        ),
        Turn.of(text="can still chat"),
    )
    async with acp(probe, 2) as client:
        sid = (
            await client.request(2, "session/new", cwd=client.cwd, mcpServers=[entry])
        )["sessionId"]
        pid = int(marker.read_text())
        await send_prompt(client, sid)
        await wait_file(marker.with_suffix(".writing"))
        await asyncio.sleep(0.2)
        await client.send("session/cancel", sessionId=sid)
        end = await wait_idle(client, sid)
        assert end["stopReason"] == "cancelled"
        await wait_reaped(pid)
        await send_prompt(client, sid, request_id=7)
        client.updates.clear()
        assert "result" in await client.reply(7)
        assert (await wait_idle(client, sid))["stopReason"] == "end_turn"
        assert len(marker.with_suffix(".calls").read_text().splitlines()) == 1
        assert client.permission_requests == []


@pytest.mark.skipif(os.name != "posix", reason="Unix process group and SIGPIPE")
async def test_acp_stdio_output_pipe_cleanup(probe: Probe) -> None:
    entry, marker = stdio_fixture(probe, 2)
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
        pid = int(marker.read_text())
        helper = int(marker.with_suffix(".helper").read_text())
        await client.request(4, "session/list")
        transport.close()
        await asyncio.sleep(0)
        await client.send("session/list", 3)
        assert await asyncio.wait_for(child.wait(), 6) == -signal.SIGPIPE
        assert child.stderr and not await child.stderr.read()
        await wait_reaped(pid)
        await wait_reaped(helper)
    finally:
        transport.close()
        if child.returncode is None:
            child.kill()
            await child.wait()


@pytest.mark.skipif(os.name != "posix", reason="Unix process group and helpers")
async def test_acp_stdio_reaps_helpers_after_leader_exit(probe: Probe) -> None:
    entry, marker = stdio_fixture(probe, 2)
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
    async with acp(probe, 2) as client:
        await client.send("session/new", 2, cwd=client.cwd, mcpServers=[entry])
        error = (await client.reply(2))["error"]
        assert "disconnected" in error["message"] or "start" in error["message"]
        for suffix in ("", ".helper"):
            path = Path(str(marker) + suffix)
            await wait_reaped(int(path.read_text()))
        await client.request(3, "session/new", cwd=client.cwd, mcpServers=[])
        assert client.permission_requests == []


@pytest.mark.probe_env(model=MODEL)
@pytest.mark.parametrize("version", [1, 2])
async def test_acp_mcp_refresh_gateway_loss(probe: Probe, version: int) -> None:
    await _configure(probe)
    entry, marker = stdio_fixture(probe, version)
    stdio_name = alias("fixture", "local", server_id=None)
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall(stdio_name, {"notify": True}, id="refresh")]),
        Turn.of(text="ready"),
        Turn.of(text="pending", first_delay=10),
    )
    async with acp(probe, version, crash=True) as client:
        sid = (
            await client.request(2, "session/new", cwd=client.cwd, mcpServers=[entry])
        )["sessionId"]
        pid = int(marker.read_text())
        await send_prompt(client, sid)
        end = await finish_prompt(client, sid, version)
        assert end["stopReason"] == "end_turn"
        await wait_file(marker.with_suffix(".refreshing"))
        client.updates.clear()
        await send_prompt(client, sid, request_id=7)
        async with asyncio.timeout(5):
            while len(probe.requests_for(MODEL)) < 3:
                await asyncio.sleep(0.01)
        if version == 2:
            assert "result" in await client.reply(7)
        await probe.env.kill_gateway()
        response = (
            await wait_idle(client, sid) if version == 2 else await client.reply(7)
        )
        assert response["error"]["code"] == -32603
        assert "Gateway connection lost" in response["error"]["message"]
        assert await asyncio.wait_for(client.process.wait(), 10) == 1
        await wait_reaped(pid)
        assert len(probe.requests_for(MODEL)) == 3
    await probe.restart_gateway()


async def wait_any_tool_call(client: Acp, prompt_ids: set[int]) -> dict[str, Any]:
    while True:
        frame = await client.read()
        if frame.get("method") == "session/update":
            continue
        if frame.get("method") == "session/request_permission":
            raise AssertionError(f"unexpected permission card: {frame}")
        if "method" not in frame:
            if frame.get("id") in prompt_ids:
                continue
            raise AssertionError(f"unexpected response: {frame}")
        assert frame["method"] == "mcp/message", frame
        assert frame["params"]["method"] == "tools/call", frame
        return frame


@pytest.mark.probe_env(model=MODEL)
async def test_acp_mcp_parallel_sessions_duplicate_connection_and_cancel(
    probe: Probe,
) -> None:
    await _configure(probe)
    name_one = alias(SERVER_NAME, NAME, server_id="one")
    name_two = alias(SERVER_NAME, NAME, server_id="two")
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall(name_one, ARGS, id="same")]),
        Turn.of(tool_calls=[ToolCall(name_two, ARGS, id="same")]),
        Turn.of(text="second done"),
    )
    async with acp(probe, 2) as client:
        first = await activate_proxy(client, server_id="one", connection="a")
        await client.send(
            "session/new", 11, cwd=client.cwd, mcpServers=[SERVER | {"serverId": "two"}]
        )
        connect_req = await next_non_update(client)
        assert connect_req["method"] == "mcp/connect"
        await answer_card(client, connect_req, result={"connectionId": "a"})
        error = (await client.reply(11))["error"]
        assert "Duplicate" in error["message"], error

        second = await activate_proxy(client, server_id="two", connection="b")
        await send_prompt(client, first, request_id=3)
        call_a = await wait_any_tool_call(client, {3})
        assert call_a["params"]["connectionId"] == "a", call_a
        await send_prompt(client, second, request_id=4)
        call_b = await wait_any_tool_call(client, {3, 4})
        assert call_b["params"]["connectionId"] == "b", call_b
        await answer_card(
            client,
            call_b,
            result={"content": [{"type": "text", "text": "only second"}]},
        )
        end_b = await wait_idle(client, second)
        assert end_b["stopReason"] == "end_turn"
        await client.send("session/cancel", sessionId=first)
        cancelled = await wait_method(client, "$/cancel_request", prompt_id=3)
        assert cancelled["params"]["requestId"] == call_a["id"]
        end_a = await wait_idle(client, first)
        assert end_a["stopReason"] == "cancelled"
        await answer_card(
            client,
            call_a,
            result={"content": [{"type": "text", "text": "late"}]},
        )
        await asyncio.sleep(0.1)
        assert "only second" in str(client.events(second, "tool_call_update"))
        assert "late" not in str(client.events(first, "tool_call_update"))
        assert "only second" not in str(client.events(first, "tool_call_update"))
        assert client.permission_requests == []
        await close_session(client, 5, first, "a")
        await close_session(client, 6, second, "b")


@pytest.mark.probe_env(model=MODEL)
async def test_acp_mcp_refresh_cursor_loop_retries_in_background(probe: Probe) -> None:
    await _configure(probe)
    probe.register(MODEL, Turn.of(text="stable"))
    async with acp(probe, 2) as client:
        sid = await activate_proxy(client, connection="cursors")
        await changed(client, "cursors")
        page = await wait_tools_list(client, "cursors")
        await answer_card(
            client, page, result={"tools": [spec("partial")], "nextCursor": "loop"}
        )
        page = await wait_tools_list(client, "cursors")
        await answer_card(client, page, result={"tools": [], "nextCursor": "loop"})
        page = await wait_tools_list(client, "cursors")
        assert page["params"]["params"] == {}
        await wait_tool_listed(probe, alias(SERVER_NAME, NAME))
        await answer_card(client, page, result={"tools": [spec("new")]})
        await wait_tool_listed(probe, alias(SERVER_NAME, "new"))
        await send_prompt(client, sid, request_id=5)
        assert "result" in await client.reply(5)
        end = await wait_idle(client, sid)
        assert end["stopReason"] == "end_turn"
        assert {
            n for n in probe.context(MODEL, 0).tool_names if n.startswith("mcp_")
        } == {alias(SERVER_NAME, NAME)}
        assert client.permission_requests == []
        await close_session(client, 6, sid, "cursors")


@pytest.mark.probe_env(model=MODEL)
@pytest.mark.parametrize("kind", ["rpc_error", "structured", "path"])
async def test_acp_mcp_proxy_errors_are_sanitized(probe: Probe, kind: str) -> None:
    await _configure(probe)
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall(alias(SERVER_NAME, NAME), ARGS, id="test")]),
        Turn.of(text="done"),
    )
    async with acp(probe, 2) as client:
        sid = await activate_proxy(client, connection="errors")
        await send_prompt(client, sid)
        call = await wait_tool_call(client, "errors")
        if kind == "rpc_error":
            await answer_card(
                client,
                call,
                error={"code": -32603, "message": "synthetic-private"},
            )
        elif kind == "structured":
            await answer_card(
                client,
                call,
                result={
                    "content": [],
                    "structuredContent": {"value": "synthetic-private"},
                },
            )
        else:
            await answer_card(
                client,
                call,
                result={"content": [{"type": "image", "path": "synthetic-private"}]},
            )
        end = await wait_idle(client, sid)
        assert end["stopReason"] == "end_turn"
        final = next(
            update
            for update in client.events(sid, "tool_call_update")
            if update.get("status") == "failed"
        )
        assert "MCP" in str(final)
        assert "synthetic-private" not in str(client.updates)
        assert "synthetic-private" not in json.dumps(probe.request(MODEL, 1).body)
        assert client.permission_requests == []
        await close_session(client, 4, sid, "errors")


@pytest.mark.parametrize("phase", ["close", "shutdown", "retry"])
async def test_acp_stdio_shutdown_during_setup(probe: Probe, phase: str) -> None:
    entry, marker = stdio_fixture(probe, 2)
    script = probe.env.root / "server.py"
    script.write_text(
        STDIO.replace(
            'if method=="initialize":',
            """if method=="initialize":
        if os.path.exists(sys.argv[1]+".fail"):
            os.remove(sys.argv[1]+".fail")
            sys.exit(1)
        open(sys.argv[1]+".starting","w").close()
        continue""",
        )
    )
    if phase == "retry":
        marker.with_suffix(".fail").touch()
    async with acp(probe, 2) as client:
        sid = (await client.request(2, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        await client.send(
            "session/resume", 3, sessionId=sid, cwd=client.cwd, mcpServers=[entry]
        )
        if phase == "retry":
            assert "result" in await client.reply(3)
        await wait_file(marker.with_suffix(".starting"), timeout=10)
        pid = int(marker.read_text())
        if phase == "close":
            await client.send("session/close", 4, sessionId=sid)
            error = (await client.reply(3))["error"]
            assert "closing" in error["message"].lower(), error
            assert "result" in await client.reply(4)
    await wait_reaped(pid)


@pytest.mark.probe_env(model=MODEL)
@pytest.mark.parametrize("size", [32, 131072])
async def test_acp_stdio_duplex_and_followup(probe: Probe, size: int) -> None:
    await _configure(probe, remote_tool_timeout=3)
    entry, marker = stdio_fixture(probe, 2)
    name = alias("fixture", "local", server_id=None)
    probe.register(
        MODEL,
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
    async with acp(probe, 2) as client:
        sid = (
            await client.request(2, "session/new", cwd=client.cwd, mcpServers=[entry])
        )["sessionId"]
        await send_prompt(client, sid)
        end = await wait_idle(client, sid)
        assert end["stopReason"] == "end_turn"
        first = {
            update["toolCallId"]
            for update in client.events(sid, "tool_call_update")
            if update.get("status") == "completed"
        }
        assert first == {"large", "second"}
        client.updates.clear()
        await send_prompt(client, sid)
        end = await wait_idle(client, sid)
        assert end["stopReason"] == "end_turn"
        completed = {
            update["toolCallId"]
            for update in client.events(sid, "tool_call_update")
            if update.get("status") == "completed"
        }
        assert completed == {"third"}
        assert client.permission_requests == []
        assert len(marker.with_suffix(".calls").read_text().splitlines()) == 3
        await close_session(client, 4, sid)


async def wait_tool_listed(probe: Probe, name: str, present: bool = True) -> None:
    async with asyncio.timeout(10):
        while True:
            tools = (await probe.driver_required.http.list_tools())["tools"]
            found = any(tool["name"] == name for tool in tools)
            if found == present:
                return
            await asyncio.sleep(0.02)


@pytest.mark.probe_env(model=MODEL)
async def test_acp_mcp_host_owns_upstream_after_source_close_and_withdraws_on_exit(
    probe: Probe,
) -> None:
    await _configure(probe)
    name = alias(SERVER_NAME, NAME)
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall(name, ARGS, id="external")]),
        Turn.of(text="external done"),
        Turn.of(text="offline"),
        Turn.of(tool_calls=[ToolCall(name, ARGS, id="reconnected")]),
        Turn.of(text="back done"),
    )
    async with acp(probe, 2) as client:
        sid = await activate_proxy(client, connection="shared")
        listing = await probe.driver_required.http.list_tools()
        tool = next(tool for tool in listing["tools"] if tool["name"] == name)
        ref = tool["ref"]
        c = await probe.session(model=MODEL, tools=[ref])
        await close_session(client, 4, sid, "shared")
        await wait_tool_listed(probe, name, present=True)

        base = len(probe.requests_for(MODEL))
        c_task = asyncio.create_task(c.chat("external", within=30))
        call = await wait_tool_call(client, "shared", prompt_id=None)
        await answer_card(
            client,
            call,
            result={"content": [{"type": "text", "text": "external ok"}]},
        )
        assert (await c_task).data["subtype"] == "success"
        assert results_of(c)["external"]["tool_result"] == "external ok"
        assert name in probe.context(MODEL, base).tool_names
        assert ref in (await c.info())["tool_refs"]
    await wait_tool_listed(probe, name, present=False)

    info = await c.info()
    assert info["tool_refs"] == [ref]
    assert info["tools"] == []
    base = len(probe.requests_for(MODEL))
    assert (await c.chat("offline")).data["subtype"] == "success"
    assert (await c.info())["tool_refs"] == [ref]

    async with acp(probe, 2) as client:
        await activate_proxy(client, connection="reconnected")
        await wait_tool_listed(probe, name, present=True)
        info = await c.info()
        assert info["tool_refs"] == [ref]
        assert info["tools"] == [name]
        resumed = asyncio.create_task(c.chat("back", within=30))
        call = await wait_tool_call(client, "reconnected", prompt_id=None)
        await answer_card(
            client,
            call,
            result={"content": [{"type": "text", "text": "back ok"}]},
        )
        assert (await resumed).data["subtype"] == "success"
        assert results_of(c)["reconnected"]["tool_result"] == "back ok"
        assert (await c.info())["tool_refs"] == [ref]
        assert (await c.info())["tools"] == [name]
        assert (
            probe.request(MODEL, base).body["tools"]
            == probe.request(MODEL, 0).body["tools"]
        )


@pytest.mark.probe_env(model=MODEL)
async def test_acp_mcp_same_server_name_routes_by_upstream_identity(
    probe: Probe,
) -> None:
    await _configure(probe)
    pages_one = [
        {
            "tools": [
                {
                    "name": NAME,
                    "description": "one",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"which": {"const": "one"}},
                    },
                }
            ]
        }
    ]
    pages_two = [
        {
            "tools": [
                {
                    "name": NAME,
                    "description": "two",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"which": {"const": "two"}},
                    },
                }
            ]
        }
    ]
    name_one = alias(SERVER_NAME, NAME, server_id="one")
    name_two = alias(SERVER_NAME, NAME, server_id="two")
    assert name_one != name_two
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall(name_one, ARGS, id="one")]),
        Turn.of(text="one done"),
        Turn.of(tool_calls=[ToolCall(name_two, ARGS, id="two")]),
        Turn.of(text="two done"),
    )
    async with acp(probe, 2) as client:
        first = await activate_proxy(
            client,
            server_id="one",
            connection="conn-one",
            pages=pages_one,
            request_id=2,
        )
        second = await activate_proxy(
            client,
            server_id="two",
            connection="conn-two",
            pages=pages_two,
            request_id=4,
        )
        listing = await probe.driver_required.http.list_tools()
        remote = {
            tool["name"]: tool
            for tool in listing["tools"]
            if tool["namespace"] != "default"
        }
        assert set(remote) == {name_one, name_two}, remote
        assert remote[name_one]["description"] == "one"
        assert remote[name_two]["description"] == "two"

        first_base = len(probe.requests_for(MODEL))
        client.updates.clear()
        await send_prompt(client, first, request_id=3)
        call_one = await wait_tool_call(client, "conn-one", prompt_id=3)
        assert call_one["params"]["params"]["name"] == NAME
        await answer_card(
            client,
            call_one,
            result={"content": [{"type": "text", "text": "from one"}]},
        )
        assert (await wait_idle(client, first))["stopReason"] == "end_turn"
        schema_one = {
            tool["function"]["name"]: tool["function"]["parameters"]
            for tool in probe.request(MODEL, first_base).body["tools"]
        }
        assert schema_one[name_one] == pages_one[0]["tools"][0]["inputSchema"]
        assert name_two not in schema_one

        second_base = len(probe.requests_for(MODEL))
        client.updates.clear()
        await send_prompt(client, second, request_id=5)
        call_two = await wait_tool_call(client, "conn-two", prompt_id=5)
        assert call_two["params"]["params"]["name"] == NAME
        await answer_card(
            client,
            call_two,
            result={"content": [{"type": "text", "text": "from two"}]},
        )
        assert (await wait_idle(client, second))["stopReason"] == "end_turn"
        schema_two = {
            tool["function"]["name"]: tool["function"]["parameters"]
            for tool in probe.request(MODEL, second_base).body["tools"]
        }
        assert schema_two[name_two] == pages_two[0]["tools"][0]["inputSchema"]
        assert name_one not in schema_two
        await close_session(client, 6, first, "conn-one")
        await close_session(client, 7, second, "conn-two")


@pytest.mark.probe_env(model=MODEL)
async def test_acp_stdio_same_name_requires_distinct_hosts(
    probe: Probe,
) -> None:
    await _configure(probe)
    root = probe.env.root

    def entry_for(tag: str, const: str) -> tuple[dict[str, Any], Path]:
        script = root / f"server-{tag}.py"
        script.write_text(STDIO.replace('"const":9007199254740993', f'"const":{const}'))
        marker = root / f"pid-{tag}"
        entry = {
            "type": "stdio",
            "name": "dup",
            "command": sys.executable,
            "args": ["-I", "-S", str(script), str(marker)],
            "env": [{"name": "FIXTURE_KEY", "value": "synthetic-private-value"}],
        }
        return entry, marker

    first_entry, first_marker = entry_for("one", "111")
    second_entry, second_marker = entry_for("two", "222")
    name_one = alias("dup", "local", server_id=None)
    name_two = alias("dup", "local", server_id=None, host="other")
    assert name_one != name_two
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall(name_one, {}, id="one")]),
        Turn.of(text="one done"),
        Turn.of(tool_calls=[ToolCall(name_two, {}, id="two")]),
        Turn.of(text="two done"),
    )
    async with (
        acp(probe, 2) as client,
        start_acp(probe, 2, "--host-id", "other") as other,
    ):
        first = (
            await client.request(
                2, "session/new", cwd=client.cwd, mcpServers=[first_entry]
            )
        )["sessionId"]
        await client.send("session/new", 4, cwd=client.cwd, mcpServers=[second_entry])
        error = (await client.reply(4))["error"]
        assert "already in use" in error["message"] and str(second_marker) not in str(
            error
        )
        assert not second_marker.exists()
        second = (
            await other.request(
                2, "session/new", cwd=other.cwd, mcpServers=[second_entry]
            )
        )["sessionId"]
        first_pid = int(first_marker.read_text())
        second_pid = int(second_marker.read_text())
        assert first_pid != second_pid
        listing = await probe.driver_required.http.list_tools()
        remote = {
            tool["name"]: tool
            for tool in listing["tools"]
            if tool["namespace"] != "default"
        }
        assert set(remote) == {name_one, name_two}, remote

        base = len(probe.requests_for(MODEL))
        client.updates.clear()
        await send_prompt(client, first, request_id=3)
        assert (await wait_idle(client, first))["stopReason"] == "end_turn"
        schema_one = {
            tool["function"]["name"]: tool["function"]["parameters"]
            for tool in probe.request(MODEL, base).body["tools"]
        }
        assert schema_one[name_one]["properties"]["limit"]["const"] == 111
        assert name_two not in schema_one
        assert len(first_marker.with_suffix(".calls").read_text().splitlines()) == 1

        base = len(probe.requests_for(MODEL))
        await send_prompt(other, second, request_id=5)
        assert (await wait_idle(other, second))["stopReason"] == "end_turn"
        schema_two = {
            tool["function"]["name"]: tool["function"]["parameters"]
            for tool in probe.request(MODEL, base).body["tools"]
        }
        assert schema_two[name_two]["properties"]["limit"]["const"] == 222
        assert name_one not in schema_two
        assert len(second_marker.with_suffix(".calls").read_text().splitlines()) == 1
        assert not first_marker.with_suffix(".calls").exists() or (
            len(first_marker.with_suffix(".calls").read_text().splitlines()) == 1
        )
        await close_session(client, 6, first)
        await close_session(other, 7, second)


@pytest.mark.probe_env(model=MODEL)
async def test_acp_mcp_list_changed_refreshes_catalog_without_source_prompt(
    probe: Probe,
) -> None:
    await _configure(probe)
    old_name = alias(SERVER_NAME, NAME)
    new_name = alias(SERVER_NAME, "replacement")
    probe.register(
        MODEL,
        Turn.of(text="offline"),
        Turn.of(tool_calls=[ToolCall(new_name, ARGS, id="replacement")]),
        Turn.of(text="replacement done"),
    )
    async with acp(probe, 2) as client:
        sid = await activate_proxy(client, connection="live")
        listing = await probe.driver_required.http.list_tools()
        tool = next(tool for tool in listing["tools"] if tool["name"] == old_name)
        old_ref = tool["ref"]
        b = await probe.session(model=MODEL, tools=[old_ref])

        await changed(client, "live")
        list_request = await wait_tools_list(client, "live")
        await answer_card(
            client,
            list_request,
            result={"tools": [spec("replacement")]},
        )
        await wait_tool_listed(probe, old_name, present=False)
        await wait_tool_listed(probe, new_name, present=True)

        base = len(probe.requests_for(MODEL))
        assert (await b.chat("offline")).data["subtype"] == "success"
        info = await b.info()
        assert info["tool_refs"] == [old_ref]
        assert info["tools"] == []

        listing = await probe.driver_required.http.list_tools()
        new_ref = next(
            tool["ref"] for tool in listing["tools"] if tool["name"] == new_name
        )
        c = await probe.session(model=MODEL, tools=[new_ref])
        task = asyncio.create_task(c.chat("new", within=30))
        call = await wait_tool_call(client, "live", prompt_id=None)
        assert call["params"]["params"]["name"] == "replacement", call
        await answer_card(
            client,
            call,
            result={"content": [{"type": "text", "text": "new ok"}]},
        )
        assert (await task).data["subtype"] == "success"
        assert results_of(c)["replacement"]["tool_result"] == "new ok"
        assert old_name in probe.context(MODEL, base).tool_names
        await close_session(client, 4, sid, "live")


@pytest.mark.probe_env(model=MODEL)
async def test_acp_mcp_refresh_never_changes_selection(
    probe: Probe,
) -> None:
    await _configure(probe)
    local_name = alias(SERVER_NAME, NAME)
    second_name = alias(SERVER_NAME, "second")
    probe.register(
        MODEL,
        Turn.of(text="first sync"),
        Turn.of(text="second removed"),
    )
    async with acp(probe, 2) as client:
        sid = await activate_proxy(client, connection="sync")
        listing = await probe.driver_required.http.list_tools()
        local_ref = next(
            tool["ref"] for tool in listing["tools"] if tool["name"] == local_name
        )
        assert (
            local_ref
            in (await probe.driver_required.http.get_session_info(sid))["tool_refs"]
        )
        http = probe.driver_required.http
        await http.update_session(sid, tools=["Read"])
        assert (await http.get_session_info(sid))["tool_refs"] == ["Read"]

        await changed(client, "sync")
        page = await wait_tools_list(client, "sync")
        await answer_card(
            client,
            page,
            result={"tools": [spec(), spec("second")]},
        )
        await wait_tool_listed(probe, second_name, present=True)
        listing = await probe.driver_required.http.list_tools()
        second_ref = next(
            tool["ref"] for tool in listing["tools"] if tool["name"] == second_name
        )
        client.updates.clear()
        await send_prompt(client, sid, request_id=3)
        assert (await wait_idle(client, sid))["stopReason"] == "end_turn"
        info = await http.get_session_info(sid)
        assert info["tool_refs"] == ["Read"], info
        assert local_name not in probe.context(MODEL, 0).tool_names
        assert second_name not in probe.context(MODEL, 0).tool_names
        await http.update_session(sid, tools_add=[second_ref])

        await changed(client, "sync")
        page = await wait_tools_list(client, "sync")
        await answer_card(client, page, result={"tools": [spec()]})
        await wait_tool_listed(probe, second_name, present=False)
        client.updates.clear()
        await send_prompt(client, sid, request_id=4)
        assert (await wait_idle(client, sid))["stopReason"] == "end_turn"
        info = await http.get_session_info(sid)
        assert info["tool_refs"] == ["Read", second_ref], info
        assert local_name not in probe.context(MODEL, 1).tool_names
        assert second_name not in probe.context(MODEL, 1).tool_names
        await close_session(client, 5, sid, "sync")


@pytest.mark.probe_env(model=MODEL)
@pytest.mark.parametrize("code", [-32602, -32603])
async def test_acp_mcp_proxy_rpc_error_is_call_local(
    probe: Probe,
    code: int,
) -> None:
    await _configure(probe)
    name = alias(SERVER_NAME, NAME)
    async with acp(probe, 2) as client:
        sid = await activate_proxy(client, connection="lost")
        listing = await probe.driver_required.http.list_tools()
        ref = next(tool["ref"] for tool in listing["tools"] if tool["name"] == name)
        b = await probe.session(model=MODEL, tools=[ref])
        probe.register(
            MODEL,
            Turn.of(tool_calls=[ToolCall(name, ARGS, id="fail")]),
            Turn.of(text="failed"),
            Turn.of(tool_calls=[ToolCall(name, ARGS, id="next")]),
            Turn.of(text="after failure"),
            Turn.of(text="source ok"),
        )
        task = asyncio.create_task(b.chat("fail", within=30))
        call = await wait_tool_call(client, "lost", prompt_id=None)
        await answer_card(
            client,
            call,
            error={"code": code, "message": "private-upstream"},
        )
        assert (await task).data["subtype"] == "success"
        assert results_of(b)["fail"]["tool_success"] is False
        assert "private-upstream" not in str(client.updates)
        assert (await b.info())["tools"] == [name]
        task = asyncio.create_task(b.chat("next", within=30))
        call = await wait_tool_call(client, "lost", prompt_id=None)
        await answer_card(
            client, call, result={"content": [{"type": "text", "text": "recovered"}]}
        )
        assert (await task).data["subtype"] == "success"
        assert results_of(b)["next"]["tool_result"] == "recovered"
        assert (await b.info())["tool_refs"] == [ref]
        await send_prompt(client, sid, request_id=4)
        assert (await wait_idle(client, sid))["stopReason"] == "end_turn"
        await close_session(client, 5, sid, "lost")


@pytest.mark.probe_env(model=MODEL)
async def test_acp_combined_registration_limit_and_input_drift(probe: Probe) -> None:
    await _configure(probe)
    healthy = alias(SERVER_NAME, NAME, server_id="healthy")
    original = alias(SERVER_NAME, NAME)
    other = alias(SERVER_NAME, "other")
    refs = [f"{HOST}.{name}" for name in (healthy, original, other)]
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall(healthy, ARGS, id="first")]),
        Turn.of(text="healthy"),
        Turn.of(tool_calls=[ToolCall(other, ARGS, id="second")]),
        Turn.of(text="unchanged"),
        Turn.of(tool_calls=[ToolCall(original, ARGS, id="third")]),
        Turn.of(text="restored"),
    )
    async with acp(probe, 2) as client:
        first = await activate_proxy(client, server_id="healthy", connection="one")
        second = await activate_proxy(
            client, request_id=3, pages=[{"tools": [spec(), spec("other")]}]
        )
        consumer = await probe.session(model=MODEL, tools=refs)
        large = spec("extra") | {"description": "x" * (9 << 20)}
        await changed(client, "one")
        await answer_card(
            client,
            await wait_tools_list(client, "one"),
            result={"tools": [spec(), large]},
        )
        await wait_tool_listed(probe, alias(SERVER_NAME, "extra", server_id="healthy"))

        changed_input = spec() | {
            "inputSchema": {"type": "object", "required": ["new"]}
        }
        await changed(client)
        await answer_card(
            client,
            await wait_tools_list(client, CONNECTION),
            result={"tools": [changed_input, spec("other"), large]},
        )
        retry = await wait_tools_list(client, CONNECTION)
        listed = (await probe.driver_required.http.list_tools())["tools"]
        assert {tool["name"] for tool in listed if tool["namespace"] == HOST} == {
            healthy,
            alias(SERVER_NAME, "extra", server_id="healthy"),
            other,
        }

        async def invoke(connection: str, step: str, expected: str) -> None:
            async with asyncio.TaskGroup() as group:
                task = group.create_task(consumer.chat(step, within=15))
                call = await wait_tool_call(client, connection, prompt_id=None)
                assert call["params"]["params"] == {"name": expected, "arguments": ARGS}
                await answer_card(
                    client, call, result={"content": [{"type": "text", "text": step}]}
                )
            assert task.result().data["subtype"] == "success"
            assert results_of(consumer)[step]["tool_result"] == step

        await invoke("one", "first", NAME)
        await invoke(CONNECTION, "second", "other")
        await answer_card(
            client, retry, result={"tools": [changed_input, spec("other"), spec("new")]}
        )
        await wait_tool_listed(probe, alias(SERVER_NAME, "new"))
        await wait_tool_listed(probe, original, present=False)
        await changed(client)
        await answer_card(
            client,
            await wait_tools_list(client, CONNECTION),
            result={"tools": [spec() | {"description": "updated"}, spec("other")]},
        )
        await wait_tool_listed(probe, original)
        await invoke(CONNECTION, "third", NAME)
        assert set((await consumer.info())["tool_refs"]) == set(refs)
        await close_session(client, 4, first)
        await close_session(client, 5, second)


@pytest.mark.probe_env(model=MODEL)
async def test_acp_input_order_on_refresh(probe: Probe) -> None:
    await _configure(probe)
    name = alias(SERVER_NAME, NAME)
    schema = {
        "type": "object",
        "properties": {
            "x": {"type": "array", "examples": [9007199254740993, 2]},
            "y": {"type": "string"},
        },
    }

    def reordered(examples: list[int]) -> dict[str, Any]:
        return {
            "properties": {
                "y": {"type": "string"},
                "x": {"examples": examples, "type": "array"},
            },
            "type": "object",
        }

    equivalent = reordered([9007199254740993, 2])
    probe.register(MODEL, Turn.of(text="original"), Turn.of(text="reordered"))
    async with acp(probe, 2) as client:
        sid = await activate_proxy(
            client, pages=[{"tools": [spec() | {"inputSchema": schema}]}]
        )
        await send_prompt(client, sid)
        assert (await wait_idle(client, sid))["stopReason"] == "end_turn"
        for i, (candidate, present) in enumerate(
            [
                (equivalent, True),
                (reordered([2, 9007199254740993]), False),
                (schema, True),
                (reordered([9007199254740992, 2]), False),
            ]
        ):
            await changed(client)
            await answer_card(
                client,
                await wait_tools_list(client, CONNECTION),
                result={
                    "tools": [spec() | {"inputSchema": candidate}, spec(f"step{i}")]
                },
            )
            await wait_tool_listed(probe, alias(SERVER_NAME, f"step{i}"))
            listed = (await probe.driver_required.http.list_tools())["tools"]
            assert any(tool["name"] == name for tool in listed) is present
            if i == 0:
                new = await probe.session(model=MODEL, tools=[f"{HOST}.{name}"])
                assert (await new.chat("new")).data["subtype"] == "success"
                for index, expected in enumerate([schema, equivalent]):
                    actual = next(
                        t["function"]["parameters"]
                        for t in probe.request(MODEL, index).body["tools"]
                        if t["function"]["name"] == name
                    )
                    assert json.dumps(actual) == json.dumps(expected)
