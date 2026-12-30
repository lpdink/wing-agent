"""Real CLI and Go gateway, using the wire contract of T3 Code 84a68cf2 effect-acp."""

from __future__ import annotations

import asyncio
import base64
import json
import os
from collections.abc import AsyncGenerator
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Any

import pytest

from wing_probe import Probe, ScriptedHTTPError, ToolCall, Turn, Usage

pytestmark = [
    pytest.mark.asyncio,
    pytest.mark.skipif(
        "WING_BIN" not in os.environ, reason="requires the built Rust CLI"
    ),
]


class Acp:
    def __init__(self, process: asyncio.subprocess.Process, cwd: Path) -> None:
        self.process = process
        self.cwd = str(cwd)
        self.updates: list[dict[str, Any]] = []
        self.permission_requests: list[dict[str, Any]] = []

    async def send(self, method: str, i: int | None = None, /, **params: Any) -> None:
        frame = {"jsonrpc": "2.0", "method": method, "params": params}
        if i is not None:
            frame["id"] = i
        writer = self.process.stdin
        assert writer
        writer.write(json.dumps(frame).encode() + b"\n")
        await writer.drain()

    async def read(self) -> dict[str, Any]:
        reader = self.process.stdout
        assert reader
        async with asyncio.timeout(10):
            line = await reader.readline()
        assert line, "unexpected ACP EOF"
        frame = json.loads(line)
        if frame.get("method") == "session/update":
            self.updates.append(frame["params"])
        elif frame.get("method") == "session/request_permission":
            self.permission_requests.append(frame)
        return frame

    async def reply(self, i: int) -> dict[str, Any]:
        while True:
            frame = await self.read()
            if frame.get("method") == "session/update":
                continue
            assert frame.get("id") == i, frame
            return frame

    async def request(self, i: int, method: str, **params: Any) -> dict[str, Any]:
        await self.send(method, i, **params)
        reply = await self.reply(i)
        assert "result" in reply, reply
        return reply["result"]

    def events(self, sid: str, kind: str) -> list[dict[str, Any]]:
        return [
            p["update"]
            for p in self.updates
            if p["sessionId"] == sid and p["update"]["sessionUpdate"] == kind
        ]

    async def idle(self, sid: str) -> dict[str, Any]:
        while True:
            states = self.events(sid, "state_update")
            if states and states[-1]["state"] == "idle":
                return states[-1]
            assert (await self.read()).get("method") == "session/update"

    async def initialize(self, version: int) -> None:
        info = {"name": "t3-code", "version": "unknown"}
        caps = {"elicitation": {"form": {}}}
        result = await self.request(
            1,
            "initialize",
            protocolVersion=version,
            clientInfo=info,
            clientCapabilities={
                **caps,
                "terminal": False,
                "fs": {"readTextFile": False, "writeTextFile": False},
                "session": {"notices": {}, "compaction": {}},
            },
            **({"info": info, "capabilities": caps} if version == 2 else {}),
        )
        assert result["protocolVersion"] == version, result
        if version == 2:
            assert result["info"]["name"] == "wing" and "agentInfo" not in result
            assert "session" in result["capabilities"]
        else:
            assert result["agentInfo"]["name"] == "wing" and "info" not in result
            assert result["agentCapabilities"]["loadSession"] is True


@asynccontextmanager
async def acp(
    probe: Probe, version: int, *args: str, crash: bool = False
) -> AsyncGenerator[Acp]:
    env = probe.env.env_vars()
    env["WING_GATEWAY_CMD"] = str(probe.env.root / "no-autostart")
    env.pop("WING_SESSION_ID", None)
    process = await asyncio.create_subprocess_exec(
        str(Path(os.environ["WING_BIN"]).resolve(strict=True)),
        "acp",
        *args,
        cwd=probe.workspace,
        env=env,
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        limit=2 * 1024 * 1024,
    )
    try:
        client = Acp(process, probe.workspace)
        await client.initialize(version)
        yield client
        if crash:
            return
        assert process.stdin
        process.stdin.close()
        assert await asyncio.wait_for(process.wait(), timeout=10) == 0
    finally:
        if process.returncode is None:
            process.kill()
            await process.wait()


@pytest.mark.parametrize("version", [1, 2])
async def test_acp_t3_round_trip(probe: Probe, version: int) -> None:
    probe.register(probe.env.model, Turn.of(text="reply"))
    async with acp(probe, version) as client:
        new = await client.request(2, "session/new", cwd=client.cwd, mcpServers=[])
        sid = new["sessionId"]
        prompt = [{"type": "text", "text": "hello"}]
        await client.send("session/prompt", 3, sessionId=sid, prompt=prompt)
        response = await client.reply(3)
        assert "result" in response, response
        result = response["result"]
        if version == 2:
            assert result["messageId"] and "stopReason" not in result
            assert (await client.idle(sid))["stopReason"] == "end_turn"
            assert [s["state"] for s in client.events(sid, "state_update")] == [
                "running",
                "idle",
            ]
            (echo,) = client.events(sid, "user_message")
            assert echo["messageId"] == result["messageId"]
            assert echo["content"] == prompt
        else:
            assert result["stopReason"] == "end_turn"
            assert not client.events(sid, "state_update")
        chunks = client.events(sid, "agent_message_chunk")
        assert "".join(c["content"]["text"] for c in chunks) == "reply"
        if version == 2:
            assert all(c["messageId"] for c in chunks)
        await client.request(4, "session/close", sessionId=sid)


async def prompt_card(
    client: Acp, sid: str, version: int, method: str
) -> dict[str, Any]:
    prior_echoes = len(client.events(sid, "user_message"))
    await client.send(
        "session/prompt", 3, sessionId=sid, prompt=[{"type": "text", "text": "run"}]
    )
    ack = False
    while True:
        frame = await client.read()
        if frame.get("method") == "session/update":
            continue
        if "method" not in frame:
            assert not ack, frame
            assert version == 2 and frame["id"] == 3 and frame["result"]["messageId"]
            (echo,) = client.events(sid, "user_message")[prior_echoes:]
            assert echo["messageId"] == frame["result"]["messageId"]
            assert echo["content"] == [{"type": "text", "text": "run"}]
            ack = True
            continue
        assert ack == (version == 2), (method, frame.get("method"), sid)
        assert frame["method"] == method, frame
        assert frame["params"]["sessionId"] == sid
        return frame


async def answer_card(client: Acp, card: dict[str, Any], **payload: Any) -> None:
    writer = client.process.stdin
    assert writer
    writer.write(
        json.dumps({"jsonrpc": "2.0", "id": card["id"], **payload}).encode() + b"\n"
    )
    await writer.drain()


async def completed_tool(client: Acp, sid: str, version: int) -> dict[str, Any]:
    result = (
        await client.idle(sid) if version == 2 else (await client.reply(3))["result"]
    )
    assert result["stopReason"] == "end_turn"
    return next(
        event
        for event in client.events(sid, "tool_call_update")
        if event.get("status") in {"completed", "failed"}
    )


@pytest.mark.parametrize("version", [1, 2])
@pytest.mark.parametrize(
    "choice", ["allow_once", "reject_once", "cancel", "unsupported", "unknown"]
)
async def test_acp_command_permission(probe: Probe, version: int, choice: str) -> None:
    command = "printf ok > once.txt"
    probe.register(
        probe.env.model,
        Turn.of(tool_calls=[ToolCall("Bash", {"command": command}, id="shell")]),
        Turn.of(text="done"),
    )
    async with acp(probe, version) as client:
        sid = (await client.request(2, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        card = await prompt_card(client, sid, version, "session/request_permission")
        params = card["params"]
        if version == 2:
            assert (
                params["subject"]["type"] == "tool_call" and command in params["title"]
            )
            call = params["subject"]["toolCall"]
        else:
            call = params["toolCall"]
        assert call["toolCallId"] == "shell" and call["kind"] == "execute"
        assert command in call["title"]
        assert [o["kind"] for o in params["options"]] == ["allow_once", "reject_once"]
        marker = probe.workspace / "once.txt"
        assert not marker.exists()
        if choice == "unsupported":
            await answer_card(
                client, card, error={"code": -32601, "message": "unsupported"}
            )
        elif choice == "cancel":
            await answer_card(
                client, card, result={"outcome": {"outcome": "cancelled"}}
            )
        else:
            option_id = next(
                (o["optionId"] for o in params["options"] if o["kind"] == choice),
                "yolo",
            )
            await answer_card(
                client,
                card,
                result={"outcome": {"outcome": "selected", "optionId": option_id}},
            )
        finished = await completed_tool(client, sid, version)
        if choice == "allow_once":
            assert finished["status"] == "completed" and marker.read_text() == "ok"
        else:
            assert finished["status"] == "failed" and not marker.exists()
        assert not (await (await probe.driver_required.attach(sid)).info())["yolo"]


@pytest.mark.parametrize("version", [1, 2])
async def test_acp_form(probe: Probe, version: int) -> None:
    questions = [
        {"id": "name", "header": "Name", "question": "What name?"},
        {
            "id": "tags",
            "header": "Tags",
            "question": "Choose tags",
            "options": ["one", "two"],
            "multiSelect": True,
        },
    ]
    probe.register(
        probe.env.model,
        Turn.of(
            tool_calls=[
                ToolCall("AskUserQuestion", {"questions": questions}, id="form")
            ]
        ),
        Turn.of(text="done"),
    )
    async with acp(probe, version) as client:
        sid = (await client.request(2, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        card = await prompt_card(client, sid, version, "elicitation/create")
        assert card["params"]["mode"] == "form"
        assert set(card["params"]["requestedSchema"]["properties"]) == {"name", "tags"}
        await answer_card(
            client,
            card,
            result={
                "action": "accept",
                "content": {"name": "alice\r\nTags: wrong", "tags": ["two", "one"]},
            },
        )
        result = await completed_tool(client, sid, version)
        assert result["rawOutput"] == "alice Tags: wrong\ntwo, one"


@pytest.mark.parametrize("version", [1, 2])
async def test_acp_usage_and_replay(probe: Probe, version: int) -> None:
    probe.register(
        probe.env.model,
        Turn.of(
            tool_calls=[ToolCall("Read", {"path": "note.txt"}, id="read")],
            usage=Usage(51, 4, 3),
        ),
        Turn.of(text="read it", chunk=2, usage=Usage(80, 9, 11)),
    )
    (probe.workspace / "note.txt").write_text("real text")
    async with acp(probe, version) as client:
        sid = (await client.request(2, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        response = await client.request(
            3,
            "session/prompt",
            sessionId=sid,
            prompt=[{"type": "text", "text": "read"}],
        )
        end = await client.idle(sid) if version == 2 else response
        assert end["stopReason"] == "end_turn"
        assert end["usage"] == {
            "inputTokens": 131,
            "outputTokens": 13,
            "totalTokens": 144,
            "cachedReadTokens": 14,
        }
        usage = client.events(sid, "usage_update")
        assert usage and usage[-1]["used"] > 0 and usage[-1]["size"] > 0
        assert all("cost" not in u for u in usage)
        if version == 2:
            assert (
                len({u["messageId"] for u in client.events(sid, "agent_message_chunk")})
                == 1
            )
            assert not client.events(sid, "tool_call")
        listed = await client.request(4, "session/list", cwd=client.cwd)
        assert any(s["sessionId"] == sid for s in listed["sessions"])
        await client.request(5, "session/close", sessionId=sid)
        client.updates.clear()
        setup = {"sessionId": sid, "cwd": client.cwd, "mcpServers": []}
        if version == 2:
            await client.request(
                6, "session/resume", **setup, replayFrom={"type": "start"}
            )
        else:
            await client.request(6, "session/load", **setup)
        (user,) = client.events(sid, "user_message_chunk")
        if version == 2:
            assert user["messageId"] == response["messageId"]
        assert user["content"]["text"] == "read"
        assert (
            client.events(sid, "agent_message_chunk")[0]["content"]["text"] == "read it"
        )
        assert any(
            e.get("status") == "completed" and "real text" in e["rawOutput"]
            for e in client.events(sid, "tool_call_update")
        )
        await client.request(7, "session/close", sessionId=sid)
        client.updates.clear()
        await client.request(8, "session/resume", **setup)
        assert not client.events(sid, "user_message_chunk") and not client.events(
            sid, "agent_message_chunk"
        )


@pytest.mark.parametrize("version", [1, 2])
async def test_acp_parallel_cancel_discards_late_permission(
    probe: Probe, version: int
) -> None:
    probe.register(
        probe.env.model,
        Turn.of(tool_calls=[ToolCall("Bash", {"command": "touch late"}, id="shell")]),
        Turn.of(text="unrelated"),
        Turn.of(text="recovered"),
    )
    async with acp(probe, version) as client:
        sid = (await client.request(2, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        card = await prompt_card(client, sid, version, "session/request_permission")
        other = (await client.request(4, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        prompt = [{"type": "text", "text": "hi"}]
        response = await client.request(
            5, "session/prompt", sessionId=other, prompt=prompt
        )
        end = await client.idle(other) if version == 2 else response
        assert end["stopReason"] == "end_turn"
        assert (
            client.events(other, "agent_message_chunk")[0]["content"]["text"]
            == "unrelated"
        )
        await client.send("session/cancel", sessionId=sid)
        while True:
            frame = await client.read()
            if frame.get("method") == "$/cancel_request":
                continue
            if frame.get("method") == "session/update":
                if frame["params"]["update"].get("state") == "idle":
                    assert version == 2 and frame["params"]["sessionId"] == sid
                    end = frame["params"]["update"]
                    break
            else:
                assert version == 1 and frame["id"] == 3
                end = frame["result"]
                break
        assert end["stopReason"] == "cancelled"
        await answer_card(
            client,
            card,
            result={"outcome": {"outcome": "selected", "optionId": "allow"}},
        )
        client.updates.clear()
        await client.request(6, "session/prompt", sessionId=sid, prompt=prompt)
        if version == 2:
            assert (await client.idle(sid))["stopReason"] == "end_turn"
        assert not (probe.workspace / "late").exists()
        assert (
            client.events(sid, "agent_message_chunk")[0]["content"]["text"]
            == "recovered"
        )
        assert len(probe.requests_for(probe.env.model)) == 3


@pytest.mark.parametrize("version", [1, 2])
async def test_acp_error_and_turn_limit(probe: Probe, version: int) -> None:
    probe.register(
        probe.env.model,
        Turn.of(tool_calls=[ToolCall("Read", {"path": "missing"})]),
        Turn.of(http_error=ScriptedHTTPError(400, "provider-rejected")),
    )
    session = await probe.session(model=probe.env.model, max_turns=1, yolo=False)
    sid = session.session_id
    async with acp(probe, version) as client:
        await client.request(
            2, "session/resume", sessionId=sid, cwd=client.cwd, mcpServers=[]
        )
        prompt = [{"type": "text", "text": "run"}]
        result = await client.request(3, "session/prompt", sessionId=sid, prompt=prompt)
        end = await client.idle(sid) if version == 2 else result
        assert end["stopReason"] == "max_turn_requests"
        client.updates.clear()
        await client.send("session/prompt", 4, sessionId=sid, prompt=prompt)
        failed = await client.reply(4)
        if version == 2:
            assert failed["result"]["messageId"]
            failed = await client.idle(sid)
            assert failed["stopReason"] == "error"
        assert (
            failed["error"]["code"] == -32603
            and "provider-rejected" in failed["error"]["data"]
        )


@pytest.mark.probe_env(models=["first", "second"])
@pytest.mark.parametrize("version", [1, 2])
async def test_acp_defaults_and_config(probe: Probe, version: int) -> None:
    probe.register("second", Turn.of(text="selected"))
    key = "configId" if version == 2 else "id"

    def options(response: dict[str, Any]) -> dict[str, Any]:
        return {o[key]: o for o in response["configOptions"]}

    async with acp(
        probe,
        version,
        "-m",
        "first",
        "--effort",
        "medium",
        "--tools",
        "Read",
        "--max-turns",
        "2",
    ) as client:
        created = await client.request(2, "session/new", cwd=client.cwd, mcpServers=[])
        sid = created["sessionId"]
        initial = options(created)
        assert initial["model"]["currentValue"] == "first"
        assert initial["effort"]["category"] == "thought_level"
        assert initial["effort"]["currentValue"] == "medium"
        assert "high" in [v["value"] for v in initial["effort"]["options"]]
        extra = {"type": "id"} if version == 2 else {}
        for i, (config, value) in enumerate(
            [("model", "second"), ("effort", "high")], 3
        ):
            changed = await client.request(
                i,
                "session/set_config_option",
                sessionId=sid,
                configId=config,
                value=value,
                **extra,
            )
            assert options(changed)[config]["currentValue"] == value
        await client.send(
            "session/set_config_option",
            5,
            sessionId=sid,
            configId="effort",
            value="not-a-level",
            **extra,
        )
        assert (await client.reply(5))["error"]["code"] == -32602
        await client.request(6, "session/close", sessionId=sid)
        loaded = await client.request(
            7, "session/resume", sessionId=sid, cwd=client.cwd, mcpServers=[]
        )
        assert options(loaded)["model"]["currentValue"] == "second"
        assert options(loaded)["effort"]["currentValue"] == "high"
        result = await client.request(
            8,
            "session/prompt",
            sessionId=sid,
            prompt=[{"type": "text", "text": "confirm"}],
        )
        end = await client.idle(sid) if version == 2 else result
        assert end["stopReason"] == "end_turn"
        assert probe.last_request("second").body["reasoning_effort"] == "high"
        session = await probe.driver_required.attach(sid)
        info = await session.info()
        assert info["tools"] == ["Read"]
        assert info["reasoning_effort"] == "high"


@pytest.mark.parametrize(
    "args",
    [
        ("--model", "first", "acp"),
        ("--tools", "Read", "acp"),
        ("--effort", "low", "acp"),
        ("--yolo", "acp"),
        ("acp", "--effort", "unknown"),
        ("acp", "--permission-mode", "default"),
        ("acp", "--max-turns", "0"),
        ("acp", "--mcp-config", "private"),
        ("acp", "--input-format", "stream-json"),
    ],
)
async def test_acp_unsupported_flags(probe: Probe, args: tuple[str, ...]) -> None:
    env = probe.env.env_vars()
    env["WING_GATEWAY_CMD"] = str(probe.env.root / "no-autostart")
    child = await asyncio.create_subprocess_exec(
        str(Path(os.environ["WING_BIN"]).resolve(strict=True)),
        *args,
        cwd=probe.workspace,
        env=env,
        stdin=asyncio.subprocess.DEVNULL,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )
    stdout, stderr = await asyncio.wait_for(child.communicate(), 10)
    assert child.returncode != 0 and not stdout and b"error" in stderr, (
        args,
        child.returncode,
        stdout,
        stderr,
    )


@pytest.mark.parametrize("version", [1, 2])
async def test_acp_unsupported_requests(probe: Probe, version: int) -> None:
    probe.register(probe.env.model, Turn.of(text="should not run"))
    async with acp(probe, version) as client:
        unsupported = [
            {
                "mcpServers": [
                    {"type": "http", "name": "remote", "url": "https://not-for-errors"}
                ]
            },
            {
                "mcpServers": [
                    {"type": "sse", "name": "remote", "url": "https://not-for-errors"}
                ]
            },
            {"mcpServers": [{"type": "unknown", "token": "not-for-errors"}]},
            {"additionalDirectories": [client.cwd]},
            {"additionalDirectories": [42]},
            {"systemPrompt": {"text": "not-for-errors"}},
        ]
        if version == 1:
            unsupported.append(
                {"mcpServers": [{"type": "acp", "name": "peer", "serverId": "custom"}]}
            )
        for extra in unsupported:
            await client.send(
                "session/new", 2, **({"cwd": client.cwd, "mcpServers": []} | extra)
            )
            error = (await client.reply(2))["error"]
            assert error["code"] == -32602 and "not-for-errors" not in str(error)
        sid = (
            await client.request(
                3,
                "session/new",
                cwd=client.cwd,
                mcpServers=[],
                _meta={"client": "test"},
            )
        )["sessionId"]
        for method in [
            "session/delete",
            "session/fork",
            "session/set_mode",
            "session/set_model",
            "providers/list",
        ]:
            await client.send(method, 4, sessionId=sid)
            assert (await client.reply(4))["error"]["code"] == -32601
        await client.send(
            "session/resume",
            5,
            sessionId=sid,
            cwd=client.cwd,
            replayFrom={"type": "unknown"},
        )
        assert (await client.reply(5))["error"]["code"] == -32602
        if version == 2:
            await client.send(
                "session/load", 6, sessionId=sid, cwd=client.cwd, mcpServers=[]
            )
            assert (await client.reply(6))["error"]["code"] == -32601
        for kind in ["image", "audio", "resource", "future"]:
            await client.send(
                "session/prompt",
                7,
                sessionId=sid,
                prompt=[
                    {"type": "text", "text": "never send partial prompt"},
                    {
                        "type": kind,
                        "data": "YQ==",
                        "mimeType": "image/png",
                        "resource": {"uri": "file:///a", "text": "abc"},
                    },
                ],
            )
            assert (await client.reply(7))["error"]["code"] == -32602
        assert not probe.requests_for(probe.env.model)


@pytest.mark.parametrize("version", [1, 2])
async def test_acp_restore_workspace(probe: Probe, version: int) -> None:
    async with acp(probe, version) as client:
        sid = (await client.request(2, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        await client.request(3, "session/close", sessionId=sid)
        for cwd in [".", str(probe.workspace.parent)]:
            await client.send(
                "session/resume", 4, sessionId=sid, cwd=cwd, mcpServers=[]
            )
            assert (await client.reply(4))["error"]["code"] == -32602
        alias = probe.workspace.parent / "alias"
        alias.symlink_to(probe.workspace, target_is_directory=True)
        await client.request(
            5, "session/resume", sessionId=sid, cwd=str(alias), mcpServers=[]
        )


async def test_acp_v2_diff(probe: Probe) -> None:
    probe.register(
        probe.env.model,
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Write", {"path": "sample.txt", "content": "created\n"}, id="create"
                )
            ]
        ),
        Turn.of(text="done"),
    )
    async with acp(probe, 2) as client:
        sid = (await client.request(2, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        await client.request(
            3,
            "session/prompt",
            sessionId=sid,
            prompt=[{"type": "text", "text": "write"}],
        )
        assert (await client.idle(sid))["stopReason"] == "end_turn"
        for phase in ["live", "replay"]:
            if phase == "replay":
                await client.request(4, "session/close", sessionId=sid)
                client.updates.clear()
                await client.request(
                    5,
                    "session/resume",
                    sessionId=sid,
                    cwd=client.cwd,
                    replayFrom={"type": "start"},
                )
            patches = [
                block
                for update in client.events(sid, "tool_call_update")
                for block in update.get("content", [])
                if block["type"] == "diff"
            ]
            assert patches, client.updates
            assert patches[-1]["changes"][0]["operation"] == "add"
            assert (
                Path(patches[-1]["changes"][0]["path"])
                == probe.workspace / "sample.txt"
            )
            assert "+created" in patches[-1]["patch"]["text"]


@pytest.mark.parametrize("version", [1, 2])
async def test_acp_immediate_cancel(probe: Probe, version: int) -> None:
    probe.register(probe.env.model, Turn.of(text="unwanted", first_delay=0.4))
    async with acp(probe, version) as client:
        sid = (await client.request(2, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        await client.send(
            "session/prompt",
            3,
            sessionId=sid,
            prompt=[{"type": "text", "text": "stop"}],
        )
        await client.send("session/cancel", sessionId=sid)
        response = await client.reply(3)
        if version == 2 and "error" in response:
            assert "cancel" in str(response["error"]).lower()
        else:
            end = await client.idle(sid) if version == 2 else response["result"]
            assert end["stopReason"] == "cancelled"
        assert not client.events(sid, "agent_message_chunk")


async def test_acp_existing_yolo_session_stays_read_only(probe: Probe) -> None:
    session = await probe.session(model=probe.env.model, yolo=True)
    probe.register(probe.env.model, Turn.of(text="unwanted"))
    async with acp(probe, 2) as client:
        sid = session.session_id
        await client.request(
            2, "session/resume", sessionId=sid, cwd=client.cwd, mcpServers=[]
        )
        await client.send(
            "session/prompt",
            3,
            sessionId=sid,
            prompt=[{"type": "text", "text": "unsafe"}],
        )
        reply = await client.reply(3)
        assert (
            reply["error"]["code"] == -32602
            and "yolo" in reply["error"]["message"].lower()
        )
        assert not probe.requests_for(probe.env.model)
        assert (await session.info())["yolo"] is True


@pytest.mark.parametrize("version", [1, 2])
@pytest.mark.parametrize("missing", [False, True])
async def test_acp_invalid_batch_has_no_side_effects(
    probe: Probe, version: int, missing: bool
) -> None:
    first = ToolCall("Write", {"path": "first", "content": "should not run"}, id="same")
    invalid = ToolCall(
        "Bash",
        {"command": "touch second"},
        id=None if missing else "same",
        omit_id=missing,
    )
    valid = ToolCall("Read", {"path": "missing"}, id="same")
    probe.register(
        probe.env.model,
        Turn.of(tool_calls=[first, invalid]),
        Turn.of(tool_calls=[valid]),
        Turn.of(tool_calls=[valid]),
        Turn.of(text="recovered"),
    )
    async with acp(probe, version) as client:
        sid = (await client.request(2, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        prompt = [{"type": "text", "text": "test"}]
        await client.send("session/prompt", 3, sessionId=sid, prompt=prompt)
        async with asyncio.timeout(4):
            failed = await client.reply(3)
            if version == 2:
                assert failed["result"]["messageId"]
                failed = await client.idle(sid)
                assert failed["stopReason"] == "error"
        assert "tool call ID" in failed["error"]["data"]
        assert not (probe.workspace / "first").exists()
        assert not (probe.workspace / "second").exists()
        assert not any(
            u.get("status") in {"completed", "in_progress"}
            for u in client.events(sid, "tool_call_update")
        )
        client.updates.clear()
        result = await client.request(4, "session/prompt", sessionId=sid, prompt=prompt)
        end = await client.idle(sid) if version == 2 else result
        assert end["stopReason"] == "end_turn"
        assert len(probe.requests_for(probe.env.model)) == 4


@pytest.mark.parametrize("version", [1, 2])
async def test_acp_rejected_feedback_is_terminal(probe: Probe, version: int) -> None:
    probe.register(
        probe.env.model,
        Turn.of(
            tool_calls=[ToolCall("Bash", {"command": "touch rejected"}, id="command")]
        ),
        Turn.of(text="done"),
    )
    async with acp(probe, version) as client:
        sid = (await client.request(2, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        session = await probe.driver_required.attach(sid)
        card = await prompt_card(client, sid, version, "session/request_permission")
        metadata = session.session_dir / "metadata.json"
        saved = metadata.rename(metadata.with_suffix(".save"))
        metadata.mkdir()
        try:
            await answer_card(
                client,
                card,
                result={"outcome": {"outcome": "selected", "optionId": "reject"}},
            )
            async with asyncio.timeout(3):
                end = await client.idle(sid) if version == 2 else await client.reply(3)
            assert "answer" in end["error"]["message"].lower()
            assert "metadata.json" not in str(end)
        finally:
            metadata.rmdir()
            saved.rename(metadata)
            if (await session.info())["status"] == "waiting":
                await session.interrupt()
        assert not (probe.workspace / "rejected").exists()


@pytest.mark.parametrize("version", [1, 2])
async def test_acp_restore_does_not_claim_waiter(probe: Probe, version: int) -> None:
    probe.register(
        probe.env.model,
        Turn.of(
            tool_calls=[ToolCall("Bash", {"command": "touch blocked"}, id="command")]
        ),
    )
    async with acp(probe, version, crash=True) as client:
        sid = (await client.request(2, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        session = await probe.driver_required.attach(sid)
        await prompt_card(client, sid, version, "session/request_permission")
    assert client.process.returncode is not None
    try:
        async with acp(probe, version) as other:
            await other.request(
                2, "session/resume", sessionId=sid, cwd=other.cwd, mcpServers=[]
            )
            await other.send(
                "session/prompt",
                3,
                sessionId=sid,
                prompt=[{"type": "text", "text": "never queue"}],
            )
            async with asyncio.timeout(3):
                reply = await other.reply(3)
            assert "waiting" in reply["error"]["message"].lower()
            assert (await session.info())["status"] == "waiting"
            await other.request(4, "session/close", sessionId=sid)
        await session.interrupt()
        assert not (probe.workspace / "blocked").exists()
        assert len(probe.requests_for(probe.env.model)) == 1
    finally:
        if (await session.info())["status"] == "waiting":
            await session.interrupt()


async def test_acp_external_answer_clears_action(probe: Probe) -> None:
    probe.register(
        probe.env.model,
        Turn.of(
            tool_calls=[ToolCall("Bash", {"command": "touch elsewhere"}, id="command")]
        ),
        Turn.of(text="done"),
    )
    async with acp(probe, 2) as client:
        sid = (await client.request(2, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        session = await probe.driver_required.attach(sid)
        card = await prompt_card(client, sid, 2, "session/request_permission")
        await session.answer("command", "Dangerous command: n")
        while True:
            frame = await client.read()
            assert frame["method"] in {"$/cancel_request", "session/update"}
            if frame["params"].get("update", {}).get("state") == "idle":
                break
        states = [e["state"] for e in client.events(sid, "state_update")]
        assert states == ["running", "requires_action", "running", "idle"]
        assert "settled" in client.events(sid, "notice")[0]["title"]
        await answer_card(
            client,
            card,
            result={"outcome": {"outcome": "selected", "optionId": "allow"}},
        )
        await client.request(4, "session/close", sessionId=sid)
        assert not (probe.workspace / "elsewhere").exists()
        assert len(probe.requests_for(probe.env.model)) == 2


@pytest.mark.parametrize("version", [1, 2])
async def test_acp_repeated_replay_rebuilds_cards(probe: Probe, version: int) -> None:
    name = "new file.txt"
    probe.register(
        probe.env.model,
        Turn.of(
            tool_calls=[
                ToolCall("Write", {"path": name, "content": "first\n"}, id="add")
            ]
        ),
        Turn.of(
            tool_calls=[
                ToolCall("Write", {"path": name, "content": "next\n"}, id="modify")
            ]
        ),
        Turn.of(text="done"),
    )
    async with acp(probe, version) as client:
        sid = (await client.request(2, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        result = await client.request(
            3,
            "session/prompt",
            sessionId=sid,
            prompt=[{"type": "text", "text": "write"}],
        )
        end = await client.idle(sid) if version == 2 else result
        assert end["stopReason"] == "end_turn"
        for i in range(4):
            if i:
                client.updates.clear()
                if version == 2:
                    await client.request(
                        3 + i,
                        "session/resume",
                        sessionId=sid,
                        cwd=client.cwd,
                        replayFrom={"type": "start"},
                    )
                else:
                    await client.request(
                        3 + i,
                        "session/load",
                        sessionId=sid,
                        cwd=client.cwd,
                        mcpServers=[],
                    )
                    assert len(client.events(sid, "tool_call")) == 2
            for call in ["add", "modify"]:
                last = [
                    event
                    for event in client.events(sid, "tool_call_update")
                    if event["toolCallId"] == call and event.get("content")
                ][-1]
                (diff,) = [
                    block for block in last["content"] if block["type"] == "diff"
                ]
                if version == 2:
                    path = str(probe.workspace / name)
                    assert diff["changes"] == [{"path": path, "operation": call}]
                    patch = diff["patch"]["text"]
                    assert diff["patch"]["format"] == "git_patch"
                    assert patch.startswith(f'diff --git "{path}" "{path}"\n')
                    assert f'+++ "{path}"\n' in patch
                    if call == "add":
                        assert "--- /dev/null\n" in patch and "+first" in patch
                    else:
                        assert f'--- "{path}"\n' in patch and "-first\n+next" in patch


@pytest.mark.probe_env(models=[{"name": "vision", "capabilities": {"vision": True}}])
@pytest.mark.parametrize("version", [1, 2])
async def test_acp_mixed_batch_captions(probe: Probe, version: int) -> None:
    png = base64.b64decode(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGMQMgkDAAD4AJ3MaiF4AAAAAElFTkSuQmCC"
    )
    probe.register("vision", Turn.of(text="first"), Turn.of(text="mixed"))
    async with acp(probe, version, "--model", "vision") as client:
        sid = (await client.request(2, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        external = await probe.driver_required.attach(sid)
        media = (await external.driver.http.upload_media(sid, png))["media"]
        with probe.provider.hold_first_content("vision") as reached:
            await external.send("start")
            await asyncio.wait_for(reached.wait(), 5)
            for text in ["", "caption"]:
                req = await external.send(text, media=[media])
                await external.watch.expect(
                    "user_message_queued", where={"origin_request_id": req}
                )
            await client.send(
                "session/prompt",
                3,
                sessionId=sid,
                prompt=[{"type": "text", "text": "LOCAL"}],
            )
            await external.watch.expect(
                "user_message_queued", where={"content": "LOCAL"}
            )
        response = (await client.reply(3))["result"]
        end = await client.idle(sid) if version == 2 else response
        assert end["stopReason"] == "end_turn"
        chunks = client.events(sid, "user_message_chunk")
        rendered = "\n".join(chunk["content"]["text"] for chunk in chunks)
        if version == 2:
            (notice,) = client.events(sid, "notice")
            rendered += notice["title"]
        assert rendered.count("[Image #1 ") == rendered.count("[Image #2 ") == 1
        assert rendered.count("caption") == 1 and "LOCAL" not in rendered
        if version == 2:
            assert all(chunk["messageId"] != response["messageId"] for chunk in chunks)
            assert len(client.events(sid, "user_message")) == 1
            assert (
                client.events(sid, "agent_message_chunk")[-1]["content"]["text"]
                == "mixed"
            )
            assert (
                len(
                    [
                        s
                        for s in client.events(sid, "state_update")
                        if s["state"] == "idle"
                    ]
                )
                == 1
            )


@pytest.mark.parametrize("version", [1, 2])
@pytest.mark.parametrize("finish", ["length", "content_filter", "error"])
async def test_acp_final_stop_and_usage(
    probe: Probe, version: int, finish: str
) -> None:
    probe.register(
        probe.env.model,
        Turn.of(
            tool_calls=[ToolCall("Read", {"path": "missing"})], usage=Usage(51, 4, 3)
        ),
        Turn.of(http_error=ScriptedHTTPError(400, "failed after first call"))
        if finish == "error"
        else Turn.of(text="partial", finish=finish),
    )
    async with acp(probe, version) as client:
        sid = (await client.request(2, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        await client.send(
            "session/prompt", 3, sessionId=sid, prompt=[{"type": "text", "text": "run"}]
        )
        frame = await client.reply(3)
        end = await client.idle(sid) if version == 2 else frame.get("result", frame)
        if finish == "length":
            assert end["stopReason"] == "max_tokens"
        else:
            assert end["error"]["code"] == -32603
            if finish == "content_filter":
                assert "filter" in end["error"]["message"].lower()
            if version == 2:
                assert end["stopReason"] == "error"
        if version == 2 or finish == "length":
            assert end["usage"] == {
                "inputTokens": 51,
                "outputTokens": 4,
                "totalTokens": 55,
                "cachedReadTokens": 3,
            }


@pytest.mark.parametrize("mode", ["ok", "error", "interrupt"])
async def test_acp_external_terminal(probe: Probe, mode: str) -> None:
    model = probe.env.model
    probe.register(
        model,
        Turn.of(http_error=ScriptedHTTPError(400, "outside error"))
        if mode == "error"
        else Turn.of(text="outside", usage=Usage(18, 1, 2)),
    )
    async with acp(probe, 2) as client:
        sid = (await client.request(2, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        session = await probe.driver_required.attach(sid)
        if mode == "interrupt":
            with probe.provider.hold_first_content(model) as reached:
                await session.send("outside")
                await asyncio.wait_for(reached.wait(), 5)
                await session.interrupt()
        else:
            await session.send("outside")
        async with asyncio.timeout(4):
            end = await client.idle(sid)
        assert (
            end["stopReason"]
            == {"ok": "end_turn", "error": "error", "interrupt": "cancelled"}[mode]
        )
        if mode == "error":
            assert end["error"]["code"] == -32603
        if mode == "ok":
            assert end["usage"]["totalTokens"] == 19
        await client.request(3, "session/close", sessionId=sid)
        assert (
            len([u for u in client.events(sid, "state_update") if u["state"] == "idle"])
            == 1
        )


@pytest.mark.parametrize("version", [1, 2])
async def test_acp_public_errors_explain_without_echo(
    probe: Probe, version: int
) -> None:
    secret = "private-marker-abc"
    probe.register(
        probe.env.model,
        Turn.of(http_error=ScriptedHTTPError(400, "Authorization: Bearer " + secret)),
    )
    async with acp(probe, version) as client:
        sid = (await client.request(2, "session/new", cwd=client.cwd, mcpServers=[]))[
            "sessionId"
        ]
        for method, params, keyword in [
            ("session/list", {"cwd": secret}, "absolute"),
            ("session/new", {"cwd": secret, "mcpServers": []}, "cwd"),
            (
                "session/new",
                {"cwd": client.cwd, "mcpServers": [{"command": secret}]},
                "mcpServers",
            ),
            ("session/new", {"cwd": client.cwd, secret: secret}, "parameter"),
            (
                "session/prompt",
                {"sessionId": sid, "prompt": [{"type": "image", "data": secret}]},
                "prompt",
            ),
            (
                "session/set_config_option",
                {"sessionId": sid, "configId": "model", "value": secret, "type": "id"},
                "model",
            ),
            (
                "session/set_config_option",
                {"sessionId": sid, "configId": secret, "value": secret, "type": "id"},
                "config",
            ),
        ]:
            await client.send(method, 3, **params)
            error = (await client.reply(3))["error"]
            assert error["code"] == -32602 and keyword in error["message"]
            assert secret not in str(error)
        await client.send(
            "session/prompt", 4, sessionId=sid, prompt=[{"type": "text", "text": "run"}]
        )
        frame = await client.reply(4)
        end = await client.idle(sid) if version == 2 else frame
        assert "400" in end["error"]["message"]
        assert secret not in str(end) and "127.0.0.1" not in str(end)
