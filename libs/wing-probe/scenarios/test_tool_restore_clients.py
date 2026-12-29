"""Restore a real session after its tool host disappears and check the client output."""

from __future__ import annotations

import asyncio
import json
import os
from typing import Any

import pytest

from wing_probe import Probe, ToolHost, Turn

pytestmark = [
    pytest.mark.asyncio,
    pytest.mark.skipif(
        "WING_BIN" not in os.environ, reason="requires the built Rust CLI"
    ),
]


async def _resume_target(probe: Probe) -> str:
    host = ToolHost("archive", probe.env.gateway_url)
    host.add_tool("lookup", lambda: "record")
    try:
        await host.start()
        session = await probe.session(tools=["archive.lookup"])
    finally:
        await host.close()
    await probe.restart_gateway()
    probe.register(probe.env.model, Turn.of(text="continued"))
    return session.session_id


@pytest.mark.parametrize("output", ["text", "json", "stream-json"])
async def test_stdio_reports_reduced_tools_on_stderr(probe: Probe, output: str) -> None:
    sid = await _resume_target(probe)
    process = await asyncio.create_subprocess_exec(
        os.environ["WING_BIN"],
        "-p",
        "continue",
        "-r",
        sid,
        "--output-format",
        output,
        cwd=probe.workspace,
        env=probe.env.env_vars(),
        stdin=asyncio.subprocess.DEVNULL,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )
    try:
        stdout, stderr = await asyncio.wait_for(process.communicate(), timeout=15)
    finally:
        if process.returncode is None:
            process.kill()
            await process.wait()
    assert process.returncode == 0, stderr
    assert stderr.count(b"archive.lookup") == 1 and b"Tools enabled: 0" in stderr, (
        stderr
    )
    assert b"archive.lookup" not in stdout
    if output == "text":
        assert stdout.strip() == b"continued"
    else:
        frames = [json.loads(line) for line in stdout.splitlines()]
        assert frames[-1]["type"] == "result" and frames[-1]["result"] == "continued"
    assert not probe.context(probe.env.model, 0).tool_names


@pytest.mark.parametrize("method", ["session/load", "session/resume"])
async def test_acp_reports_reduced_tools_on_attach(probe: Probe, method: str) -> None:
    sid = await _resume_target(probe)
    process = await asyncio.create_subprocess_exec(
        os.environ["WING_BIN"],
        "acp",
        cwd=probe.workspace,
        env=probe.env.env_vars(),
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
    )
    writer, reader = process.stdin, process.stdout
    assert writer and reader
    messages: list[str] = []

    async def request(i: int, name: str, **params: Any) -> dict[str, Any]:
        frame = {"jsonrpc": "2.0", "method": name, "id": i, "params": params}
        writer.write(json.dumps(frame).encode() + b"\n")
        await writer.drain()
        while True:
            reply = json.loads(await asyncio.wait_for(reader.readline(), timeout=10))
            if reply.get("id") == i:
                assert "result" in reply, reply
                return reply["result"]
            assert (
                reply["method"] == "session/update"
                and reply["params"]["sessionId"] == sid
            ), reply
            update = reply["params"]["update"]
            if update["sessionUpdate"] == "agent_message_chunk":
                messages.append(update["content"]["text"])

    try:
        await request(1, "initialize", protocolVersion=1, clientCapabilities={})
        await request(2, method, sessionId=sid, cwd=str(probe.workspace), mcpServers=[])
        result = await request(
            3,
            "session/prompt",
            sessionId=sid,
            prompt=[{"type": "text", "text": "continue"}],
        )
        assert result["stopReason"] == "end_turn"
        assert (
            messages[0].startswith("[Wing warning]") and "archive.lookup" in messages[0]
        ), messages
        assert (
            "Tools enabled: 0" in messages[0] and "".join(messages[1:]) == "continued"
        )
        writer.close()
        assert await asyncio.wait_for(process.wait(), timeout=10) == 0
        assert "archive.lookup" not in json.dumps(
            probe.request(probe.env.model, 0).body["messages"]
        )
    finally:
        if process.returncode is None:
            process.kill()
            await process.wait()
