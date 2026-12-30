"""Restore a real session after its tool host disappears and check client output."""

from __future__ import annotations

import asyncio
import json
import os
from typing import Any

import pytest

from wing_probe import Driver, Probe, ToolCall, ToolHost, Turn

pytestmark = [
    pytest.mark.asyncio,
    pytest.mark.skipif(
        "WING_BIN" not in os.environ, reason="requires the built Rust CLI"
    ),
]


async def _resume_target(probe: Probe) -> str:
    (probe.workspace / "note.txt").write_text("kept tool output", encoding="utf-8")
    host = ToolHost("archive", probe.env.gateway_url)
    host.add_tool("lookup", lambda: "record")
    try:
        await host.start()
        session = await probe.session(tools=["Read", "archive.lookup"])
    finally:
        await host.close()
    sid = session.session_id
    await probe.restart_gateway()
    return sid


def _register_read_and_denied_lookup(probe: Probe) -> None:
    probe.register(
        probe.env.model,
        Turn.of(tool_calls=[ToolCall("Read", {"path": "note.txt"}, id="read-note")]),
        Turn.of(tool_calls=[ToolCall("archive.lookup", {}, id="gone-tool")]),
        Turn.of(text="continued"),
    )


def _assert_valid_subset_and_denied_lookup(probe: Probe, sid: str) -> None:
    assert probe.context(probe.env.model, 0).tool_names == ["Read"]
    tool_contents = [
        str(message["content"])
        for message in probe.history(sid).messages()
        if message["role"] == "tool"
    ]
    assert any("kept tool output" in content for content in tool_contents), (
        tool_contents
    )
    denied = [
        content
        for content in tool_contents
        if "unknown tool: archive.lookup" in content
    ]
    assert len(denied) == 1, tool_contents
    probe.history(sid).assert_tool_pairing()


async def test_reconnect_does_not_replay_restore_notice(probe: Probe) -> None:
    sid = await _resume_target(probe)
    for _ in range(2):
        other = await Driver.connect(probe.env)
        try:
            attached = await other.attach(sid)
            sync = await attached.watch.expect("sync_session")
            assert sync.data["agent"]["tools"] == ["Read"]
            await attached.watch.expect_none("notice", within=0.3)
        finally:
            await other.close()


@pytest.mark.parametrize("output", ["text", "json", "stream-json"])
async def test_stdio_resumes_valid_tools_without_restore_warning(
    probe: Probe, output: str
) -> None:
    sid = await _resume_target(probe)
    _register_read_and_denied_lookup(probe)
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
    combined = stdout + stderr
    for forbidden in (
        b"wing warning",
        b"Wing warning",
        b"Unavailable saved tools",
        b"Saved tool names conflict",
        b"Tools enabled",
    ):
        assert forbidden not in combined, combined
    assert b"archive.lookup" not in stderr
    if output == "text":
        assert stdout.strip() == b"continued"
    else:
        frames = [json.loads(line) for line in stdout.splitlines()]
        assert frames[-1]["type"] == "result" and frames[-1]["result"] == "continued"
        if output == "json":
            assert b"archive.lookup" not in stdout
    _assert_valid_subset_and_denied_lookup(probe, sid)


@pytest.mark.parametrize("method", ["session/load", "session/resume"])
@pytest.mark.parametrize("version", [1, 2])
async def test_acp_resumes_valid_tools_without_restore_warning(
    probe: Probe, method: str, version: int
) -> None:
    sid = await _resume_target(probe)
    _register_read_and_denied_lookup(probe)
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

    async def receive() -> dict[str, Any]:
        reply = json.loads(await asyncio.wait_for(reader.readline(), timeout=10))
        if "id" in reply:
            return reply
        assert (
            reply["method"] == "session/update" and reply["params"]["sessionId"] == sid
        ), reply
        update = reply["params"]["update"]
        if update["sessionUpdate"] == "agent_message_chunk":
            messages.append(update["content"]["text"])
        return reply

    async def request(i: int, name: str, **params: Any) -> dict[str, Any]:
        frame = {"jsonrpc": "2.0", "method": name, "id": i, "params": params}
        writer.write(json.dumps(frame).encode() + b"\n")
        await writer.drain()
        while True:
            reply = await receive()
            if "id" in reply:
                assert reply["id"] == i and "result" in reply, reply
                return reply["result"]

    try:
        init = await request(
            1,
            "initialize",
            protocolVersion=version,
            clientCapabilities={},
            **(
                {"info": {"name": "fixture", "version": "1"}, "capabilities": {}}
                if version == 2
                else {}
            ),
        )
        assert init["protocolVersion"] == version
        if version == 2 and method == "session/load":
            await request(
                2,
                "session/resume",
                sessionId=sid,
                cwd=str(probe.workspace),
                mcpServers=[],
                replayFrom={"type": "start"},
            )
        else:
            await request(
                2, method, sessionId=sid, cwd=str(probe.workspace), mcpServers=[]
            )
        result = await request(
            3,
            "session/prompt",
            sessionId=sid,
            prompt=[{"type": "text", "text": "continue"}],
        )
        if version == 2:
            assert result["messageId"]
            while True:
                update = (await receive())["params"]["update"]
                if update.get("state") == "idle":
                    result = update
                    break
        assert result["stopReason"] == "end_turn"
        assert "".join(messages) == "continued", messages
        assert not any(
            marker in "".join(messages)
            for marker in ("[Wing warning]", "Tools enabled", "Unavailable saved tools")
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
    _assert_valid_subset_and_denied_lookup(probe, sid)
