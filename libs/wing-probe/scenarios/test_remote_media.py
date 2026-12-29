"""Remote tool replies over a real host socket and public session APIs."""

from __future__ import annotations

import asyncio
import base64
import hashlib
import json
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager

import httpx
import pytest
from _probe_media_images import png
from websockets.asyncio.client import ClientConnection, connect

from wing_probe import Probe, ToolCall, Turn
from wing_probe.driver import ws_url

MODEL = "probe/remote-media"
VISION = {"name": MODEL, "capabilities": {"vision": True}}
TOOL = "Capture"
pytestmark = [pytest.mark.asyncio, pytest.mark.timeout(60)]


@asynccontextmanager
async def host(probe: Probe, owner: str = "camera") -> AsyncIterator[ClientConnection]:
    url = probe.env.gateway_url
    async with connect(f"{ws_url(url)}?client_id={owner}", proxy=None) as ws:
        assert json.loads(await ws.recv())["type"] == "connected"
        async with httpx.AsyncClient(trust_env=False) as http:
            response = await http.post(
                f"{url}/api/tools/register",
                headers={"X-Client-Id": owner},
                json={
                    "tools": [
                        {"name": TOOL, "description": "take screenshot", "params": []}
                    ]
                },
            )
            assert response.json()["registered"] == [f"{owner}.{TOOL}"]
        yield ws


async def receive_call(ws: ClientConnection) -> str:
    async with asyncio.timeout(10):
        while True:
            frame = json.loads(await ws.recv())
            if frame["type"] == "tool_call_request":
                assert frame["name"] == TOOL
                return frame["call_id"]


def image(data: bytes) -> dict[str, str]:
    return {"mime": "image/png", "data": base64.b64encode(data).decode("ascii")}


def reply(call_id: str, **fields: object) -> str:
    return json.dumps({"type": "tool_call_result", "call_id": call_id, **fields})


@pytest.mark.probe_env(models=[VISION])
@pytest.mark.parametrize("failed", [False, True])
async def test_remote_image_reply(probe: Probe, failed: bool) -> None:
    raw = png()
    payload = image(raw)
    digest = hashlib.sha256(raw).hexdigest()
    probe.register(
        MODEL, Turn.of(tool_calls=[ToolCall(TOOL, {})]), Turn.of(text="done")
    )
    async with host(probe) as ws:
        session = await probe.session(model=MODEL, tools=["camera.Capture"])
        chat = asyncio.create_task(session.chat("capture"))
        call_id = await receive_call(ws)
        await ws.send(reply(call_id, result="screen", is_error=failed, media=[payload]))
        assert (await chat).data["subtype"] == "success"
        (event,) = session.watch.events(type="tool_call_result")
        assert event.data["tool_success"] is not failed
        assert event.data["tool_result"] == "screen"
        (ref,) = event.data["tool_media"]
        assert ref["id"] == digest
        assert (ref["width"], ref["height"], ref["bytes"], ref["mime"]) == (
            2,
            2,
            len(raw),
            "image/png",
        )
        assert (
            probe.env.session_dir(session.session_id) / "media" / digest
        ).read_bytes() == raw
        (message,) = [m for m in session.history.messages() if m["role"] == "tool"]
        assert message["media"][0]["id"] == digest
        assert message["tool_success"] is not failed
        assert payload["data"] not in session.history.path.read_text()
        messages = probe.request(MODEL, 1).body["messages"]
        assert messages[-2]["role"] == "tool" and messages[-2]["content"] == "screen"
        assert (
            messages[-1]["content"][-1]["image_url"]["url"]
            == "data:image/png;base64," + payload["data"]
        )
