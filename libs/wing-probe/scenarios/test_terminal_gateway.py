"""The real gateway rejects foreign Origins and drops PTYs on restart."""

import asyncio
import json
import os
import shlex
import signal
from contextlib import suppress
from pathlib import Path
from urllib.parse import urlencode

import httpx
import pytest
from websockets.asyncio.client import connect
from websockets.exceptions import ConnectionClosedError, InvalidStatus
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
    background = None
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
                await ws.send(
                    b"trap '' HUP TERM; nohup sh -c 'echo \"$$\" > background.pid; "
                    b"exec sleep 30' </dev/null >/dev/null 2>&1 & stty size\r"
                )
                output = bytearray()
                while b"33 98\r\n" not in output:
                    try:
                        data = await asyncio.wait_for(ws.recv(), 3)
                    except TimeoutError:
                        pytest.fail(f"missing stty output: {output!r}")
                    assert isinstance(data, bytes)
                    output.extend(data)
                pid_file = probe.workspace / "background.pid"
                while not pid_file.exists() or not pid_file.read_text():
                    await asyncio.sleep(0.05)
                background = int(pid_file.read_text())
                assert os.getpgid(background) != terminal["pid"]
            await probe.restart_gateway()
        ps = await asyncio.create_subprocess_exec(
            "/bin/ps",
            "-p",
            str(background),
            "-o",
            "stat=",
            stdout=asyncio.subprocess.PIPE,
        )
        status, _ = await ps.communicate()
        assert status.strip() and not status.strip().startswith(b"Z")
        with pytest.raises(ProcessLookupError):
            os.killpg(terminal["pid"], signal.SIGCONT)
        assert await probe.driver_required.http.request(
            "GET", "/api/terminal/list"
        ) == {"terminals": []}
    finally:
        if background is not None:
            with suppress(ProcessLookupError):
                os.kill(background, signal.SIGTERM)
        await probe.driver_required.http.request(
            "POST", "/api/terminal/close", body={"id": terminal["id"]}
        )


@pytest.mark.asyncio
@pytest.mark.timeout(30)
async def test_terminal_cli_restart_waits_for_slow_gateway(probe: Probe) -> None:
    wing = os.environ.get("WING_TEST_BIN")
    if wing is None:
        pytest.skip(
            "set WING_TEST_BIN to the compiled CLI for the live restart scenario"
        )
    wing = str(Path(wing).resolve(strict=True))
    old = probe.env.process
    assert old is not None
    gateway = probe.env.command()[0]
    port = probe.env.port
    assert port is not None

    workspace = probe.workspace
    pid_file = workspace / "replacement.pid"
    launcher = workspace / "slow-gateway"
    launcher.write_text(
        f"#!/bin/sh\nprintf '%s\\n' \"$$\" > {shlex.quote(str(pid_file))}\n"
        f'sleep 2\nexec {shlex.quote(gateway)} "$@"\n'
    )
    launcher.chmod(0o700)
    terminal = (
        await probe.driver_required.http.request(
            "POST",
            "/api/terminal/create",
            body={"cols": 80, "rows": 24, "shell": "/bin/sh", "cwd": str(workspace)},
        )
    )["terminal"]
    query = urlencode({"id": terminal["id"], "cols": 80, "rows": 24})
    url = probe.env.gateway_url.replace("http:", "ws:") + "/ws/term?" + query
    # The shell running the assertion is a foreground job in its own process
    # group. Its status file survives the PTY hangup and records the CLI exit.
    script = (
        f"trap '' HUP; WING_GATEWAY_CMD={shlex.quote(str(launcher))} "
        f"{shlex.quote(wing)} restart --port {port} --json > receipt.json; "
        "printf '%s' \"$?\" > restart.status"
    )
    try:
        async with connect(url, proxy=None) as ws, asyncio.timeout(12):
            assert json.loads(await ws.recv())["type"] == "attached"
            assert isinstance(await ws.recv(), bytes)
            await ws.send(f"sh -c {shlex.quote(script)}\r".encode())
            with suppress(ConnectionClosedError):
                async for _ in ws:
                    pass
            assert ws.close_code in (1000, 1012)
            status = workspace / "restart.status"
            while not status.exists() or not status.read_text():
                await asyncio.sleep(0.05)
            assert status.read_text() == "0"
            assert json.loads((workspace / "receipt.json").read_text()) == {
                "ok": True,
                "host": "127.0.0.1",
                "port": port,
                "stop": "stopped",
            }
            assert await asyncio.to_thread(old.wait, 2) in (0, -signal.SIGTERM)
            async with httpx.AsyncClient(
                base_url=probe.env.gateway_url, trust_env=False
            ) as http:
                health = await http.get("/api/health")
                assert (
                    health.status_code == 200
                    and health.json()["service"] == "wing-gateway"
                )
                assert (await http.get("/api/terminal/list")).json() == {
                    "terminals": []
                }
    finally:
        if pid_file.exists():
            with suppress(ProcessLookupError):
                os.kill(int(pid_file.read_text()), signal.SIGTERM)
