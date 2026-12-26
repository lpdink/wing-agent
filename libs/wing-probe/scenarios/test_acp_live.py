"""Drive the real ACP process and a separate gateway client on the same sessions."""

from __future__ import annotations

import asyncio
import json
import os
from pathlib import Path
from typing import Any

import pytest

from wing_probe import Probe, Session, ToolCall, Turn


@pytest.mark.asyncio
@pytest.mark.skipif("WING_BIN" not in os.environ, reason="requires the built Rust CLI")
async def test_acp_live_session_updates(probe: Probe) -> None:
    model = probe.env.model
    probe.register(
        model,
        Turn.of(text="first"),
        Turn.of(text="second"),
        Turn.of(text="prior reply"),
        Turn.of(tool_calls=[ToolCall("Bash", {"command": "echo ok"})]),
        Turn.of(text="tool reply"),
        Turn.of(text="after close"),
        Turn.of(
            tool_calls=[
                ToolCall(
                    "AskUserQuestion",
                    {
                        "questions": [
                            {
                                "id": "choice",
                                "header": "Choice",
                                "question": "Which option?",
                                "options": [{"label": "one"}, {"label": "two"}],
                            }
                        ]
                    },
                )
            ]
        ),
        Turn.of(text="local reply"),
    )
    gateway = probe.env.process
    assert gateway is not None and gateway.poll() is None
    env = probe.env.env_vars()
    # A failed health check must not let the CLI start a replacement gateway.
    env["WING_GATEWAY_CMD"] = str(probe.env.root / "no-autostart")
    env.pop("WING_SESSION_ID", None)
    process = await asyncio.create_subprocess_exec(
        str(Path(os.environ["WING_BIN"]).resolve(strict=True)),
        "acp",
        cwd=probe.workspace,
        env=env,
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
    )
    writer, reader = process.stdin, process.stdout
    assert writer and reader
    external: Session | None = None
    permissions = 0
    transcript: list[tuple[str, str, str]] = []
    tools: list[tuple[str, str | None]] = []

    async def receive() -> dict[str, Any]:
        async with asyncio.timeout(10):
            frame = json.loads(await reader.readline())
        if frame.get("method") == "session/update":
            params = frame["params"]
            sid, update = params["sessionId"], params["update"]
            kind = update["sessionUpdate"]
            if kind in ("user_message_chunk", "agent_message_chunk"):
                transcript.append((sid, kind, update["content"]["text"]))
            elif kind in ("tool_call", "tool_call_update"):
                tools.append((sid, update.get("status")))
        return frame

    async def request(i: int, method: str, **params: Any) -> dict[str, Any]:
        nonlocal permissions
        frame = {"jsonrpc": "2.0", "method": method, "id": i, "params": params}
        writer.write(json.dumps(frame).encode() + b"\n")
        await writer.drain()
        while True:
            reply = await receive()
            if reply.get("method") == "session/request_permission":
                # Leave the ACP permission card open while another client answers.
                permissions += 1
                assert external is not None, reply
                ask = await external.watch.expect("ask", within=10)
                await external.answer(ask, "Choice: one")
            elif reply.get("id") == i:
                break
        assert "result" in reply, reply
        return reply["result"]

    user, agent = "user_message_chunk", "agent_message_chunk"
    cwd = str(probe.workspace)
    try:
        await request(1, "initialize", protocolVersion=1, clientCapabilities={})
        new = await request(2, "session/new", cwd=cwd, mcpServers=[])
        sid = new["sessionId"]
        driver = probe.driver_required
        external = await driver.attach(sid)
        with probe.provider.hold_first_content(model) as reached:
            await external.send("same")
            await asyncio.wait_for(reached.wait(), timeout=10)
            while not transcript:
                await receive()
            assert transcript == [(sid, user, "same")]
        await external.watch.expect("turn_result")
        await driver.http.send_message(sid, "same")
        await external.watch.expect("turn_result")
        while len(transcript) < 4:
            await receive()
        assert transcript == [
            (sid, user, "same"),
            (sid, agent, "first"),
            (sid, user, "same"),
            (sid, agent, "second"),
        ]

        previous = await probe.session(model=model, yolo=True)
        other = previous.session_id
        await previous.chat("prior")
        await request(3, "session/load", sessionId=other, cwd=cwd, mcpServers=[])
        assert transcript[4:] == [(other, user, "prior"), (other, agent, "prior reply")]
        await previous.chat("use a tool")
        while len(transcript) < 8:
            await receive()
        assert (other, "completed") in tools
        await request(4, "session/close", sessionId=other)
        await previous.chat("unseen")
        result = await request(
            5,
            "session/prompt",
            sessionId=sid,
            prompt=[{"type": "text", "text": "same"}],
        )
        assert permissions == 1
        assert result["stopReason"] == "end_turn"
        assert (sid, "completed") in tools
        assert transcript[6:] == [
            (other, user, "use a tool"),
            (other, agent, "tool reply"),
            (sid, agent, "local reply"),
        ]
        writer.close()
        assert await asyncio.wait_for(process.wait(), timeout=10) == 0
        assert probe.env.process is gateway and gateway.poll() is None
    finally:
        if process.returncode is None:
            process.kill()
            await process.wait()
