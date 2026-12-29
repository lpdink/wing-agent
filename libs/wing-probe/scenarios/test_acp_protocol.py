"""Real CLI and Go gateway, using the wire contract of T3 Code 84a68cf2 effect-acp."""

from __future__ import annotations

import asyncio
import json
import os
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Any

import pytest

from wing_probe import Probe, Turn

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

    async def send(self, method: str, i: int | None = None, **params: Any) -> None:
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
async def acp(probe: Probe, version: int, *args: str) -> AsyncIterator[Acp]:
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
    )
    try:
        client = Acp(process, probe.workspace)
        await client.initialize(version)
        yield client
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
