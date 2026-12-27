"""A rejected viewer resize leaves its PTY available for a new connection."""

import asyncio
import json
from urllib.parse import urlencode

import pytest
from websockets.asyncio.client import ClientConnection, connect

from wing_probe import DriverHttpError, Probe, ws_url


@pytest.mark.asyncio
async def test_resize_rejection_then_reattach_and_close_live_terminal(
    probe: Probe,
) -> None:
    async def read_until(ws: ClientConnection, marker: bytes) -> None:
        seen = bytearray()
        while marker not in seen:
            part = await ws.recv()
            assert isinstance(part, bytes)
            seen.extend(part)

    session = await probe.session()
    http = session.driver.http
    cwd = probe.workspace / "subdir"
    cwd.mkdir()
    (cwd / "marker").write_text("original cwd\n", encoding="utf-8")
    options = {
        "session_id": session.session_id,
        "cwd": str(cwd),
        "shell": "/bin/sh",
        "cols": 80,
        "rows": 24,
    }
    with pytest.raises(DriverHttpError) as missing:
        await http.request(
            "POST",
            "/api/terminal/create",
            body=options | {"shell": "unavailable-probe-shell"},
        )
    assert (
        missing.value.status == 400
        and "[Errno 2]" in missing.value.call.response["detail"]
    )
    assert (await http.request("GET", "/api/terminal/list"))["terminals"] == []
    term = (await http.request("POST", "/api/terminal/create", body=options))[
        "terminal"
    ]
    close = {"id": term["id"]}
    url = (
        ws_url(probe.env.gateway_url)
        + "/term?"
        + urlencode(close | {"cols": 80, "rows": 24})
    )
    try:
        async with asyncio.timeout(15):
            async with connect(url, proxy=None) as first:
                assert json.loads(await first.recv())["pid"] == term["pid"]
                assert isinstance(await first.recv(), bytes)
                await first.send(b"cat marker\r")
                await read_until(first, b"original cwd\r\n")
                await first.send('{"type":"resize","cols":0,"rows":24}')
                await first.wait_closed()
                assert (first.close_code, first.close_reason) == (
                    4008,
                    "invalid terminal size",
                )
            async with connect(url, proxy=None) as replacement:
                assert json.loads(await replacement.recv())["pid"] == term["pid"]
                replay = await replacement.recv()
                assert (
                    isinstance(replay, bytes) and replay.count(b"original cwd\r\n") == 1
                )
                await replacement.send('{"type":"resize","cols":91,"rows":31}')
                await replacement.send(b"stty size\r")
                await read_until(replacement, b"31 91\r\n")
                result = await http.request("POST", "/api/terminal/close", body=close)
                assert result == {"ok": True, "closed": True}
                await replacement.wait_closed()
                assert (replacement.close_code, replacement.close_reason) == (
                    1000,
                    "terminal closed",
                )
    finally:
        again = await http.request("POST", "/api/terminal/close", body=close)
    assert again == {"ok": True, "closed": False}
    assert (await http.request("GET", "/api/terminal/list"))["terminals"] == []
