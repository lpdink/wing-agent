"""The real gateway rejects foreign Origins and drops PTYs on restart."""

import asyncio
import json
import os
import signal
from urllib.parse import urlencode

import pytest
from websockets.asyncio.client import connect
from websockets.exceptions import InvalidStatus
from websockets.typing import Origin

from wing_probe import Probe


@pytest.mark.asyncio
@pytest.mark.timeout(30)
async def test_terminal_websocket_and_gateway_restart(probe: Probe) -> None:
    http = probe.driver_required.http
    terminal = (
        await http.request(
            "POST",
            "/api/terminal/create",
            body={
                "cols": 80,
                "rows": 24,
                "shell": "/bin/sh",
                "cwd": str(probe.workspace),
            },
        )
    )["terminal"]
    query = urlencode({"id": terminal["id"], "cols": 80, "rows": 24})
    url = probe.env.gateway_url.replace("http:", "ws:") + "/ws/term?" + query
    try:
        with pytest.raises(InvalidStatus) as rejection:
            async with connect(
                url, origin=Origin("https://foreign.example"), proxy=None
            ):
                pytest.fail("a foreign Origin must be rejected before upgrade")
        assert rejection.value.response.status_code == 403

        async with connect(
            url, origin=Origin("http://127.0.0.1:5199"), proxy=None
        ) as ws:
            async with asyncio.timeout(5):
                attached = await ws.recv()
                assert json.loads(attached)["type"] == "attached"
                replay = await ws.recv()
                assert isinstance(replay, bytes) and replay.startswith(
                    b"\x1b[0m\x1b[2J\x1b[H"
                )
                await ws.send(json.dumps({"type": "resize", "cols": 98, "rows": 33}))
                await ws.send(b"trap '' HUP TERM; stty size\r")
                output = bytearray()
                while b"33 98\r\n" not in output:
                    data = await ws.recv()
                    assert isinstance(data, bytes)
                    output.extend(data)
            await probe.restart_gateway()
        with pytest.raises(ProcessLookupError):
            os.killpg(terminal["pid"], signal.SIGCONT)
        assert await probe.driver_required.http.request(
            "GET", "/api/terminal/list"
        ) == {"terminals": []}
    finally:
        await probe.driver_required.http.request(
            "POST", "/api/terminal/close", body={"id": terminal["id"]}
        )
