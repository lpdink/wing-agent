"""The real gateway rejects foreign Origins and drops PTYs on restart."""

import asyncio
import hashlib
import json
import os
import shlex
import signal
import sys
from contextlib import suppress
from pathlib import Path
from urllib.parse import urlencode

import httpx
import pytest
from websockets.asyncio.client import connect
from websockets.exceptions import ConnectionClosedError, InvalidStatus
from websockets.typing import Origin

from wing_probe import DriverHttpError, Probe


@pytest.mark.asyncio
@pytest.mark.timeout(30)
@pytest.mark.parametrize("action", ["restart", "close"])
async def test_terminal_cleanup_of_background_job_groups(
    probe: Probe, action: str
) -> None:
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
            if action == "restart":
                await probe.restart_gateway()
            else:
                assert await http.request(
                    "POST", "/api/terminal/close", body={"id": terminal["id"]}
                ) == {"ok": True, "closed": True}
                await ws.wait_closed()
                assert (ws.close_code, ws.close_reason) == (1000, "terminal closed")
        if action == "restart":
            assert await _process_is_live(background)
        else:
            async with asyncio.timeout(5):
                while await _process_is_live(background):
                    await asyncio.sleep(0.05)
        with pytest.raises(ProcessLookupError):
            os.killpg(terminal["pid"], signal.SIGCONT)
        assert await probe.driver_required.http.request(
            "GET", "/api/terminal/list"
        ) == {"terminals": []}
    finally:
        if background is not None:
            with suppress(ProcessLookupError):
                if os.getsid(background) == terminal["pid"]:
                    os.kill(background, signal.SIGKILL)
        await probe.driver_required.http.request(
            "POST", "/api/terminal/close", body={"id": terminal["id"]}
        )


async def _process_is_live(pid: int) -> bool:
    ps = await asyncio.create_subprocess_exec(
        "/bin/ps", "-p", str(pid), "-o", "stat=", stdout=asyncio.subprocess.PIPE
    )
    status, _ = await ps.communicate()
    return bool(status.strip()) and not status.strip().startswith(b"Z")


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


def _terminal_url(probe: Probe, terminal_id: str, **size: int | str) -> str:
    query = urlencode({"id": terminal_id, **size})
    return probe.env.gateway_url.replace("http:", "ws:") + "/ws/term?" + query


@pytest.mark.probe_env(env_overrides={"SHELL": "/bin/sh"})
@pytest.mark.asyncio
async def test_terminal_replays_to_replacement_viewer_and_reports_exit(
    probe: Probe,
) -> None:
    session = await probe.session()
    http = probe.driver_required.http
    terminal = (
        await http.request(
            "POST",
            "/api/terminal/create",
            body={"session_id": session.session_id, "cols": 80, "rows": 24},
        )
    )["terminal"]
    terminal_id = terminal["id"]
    assert Path(terminal["cwd"]).samefile(probe.workspace)
    assert terminal["shell"] == "/bin/sh"
    assert (terminal["alive"], terminal["exit"]) == (True, None)
    (probe.workspace / "emit.sh").write_text(
        "printf 'old-history\\n'\n"
        "i=0\n"
        'while [ "$i" -lt 5100 ]; do\n'
        "    printf 'history-line-%04d\\n' \"$i\"\n"
        "    i=$((i + 1))\n"
        "done\n"
        "printf 'session=%s\\n' \"$WING_SESSION_ID\"\n",
        encoding="utf-8",
    )
    try:
        first_url = _terminal_url(probe, terminal_id, cols=80, rows=24)
        async with connect(first_url, proxy=None) as first, asyncio.timeout(15):
            assert json.loads(await first.recv())["replayed"] is False
            assert isinstance(await first.recv(), bytes)
            await first.send(b"sh ./emit.sh\r")
            seen = bytearray()
            session_line = f"session={session.session_id}\r\n".encode()
            while session_line not in seen:
                frame = await first.recv()
                assert isinstance(frame, bytes)
                seen.extend(frame)
            assert b"old-history\r\n" in seen
            assert b"history-line-5099\r\n" in seen

            second_url = _terminal_url(probe, terminal_id, cols=101, rows=37)
            async with connect(second_url, proxy=None) as second:
                assert json.loads(await second.recv()) == {
                    "type": "attached",
                    "id": terminal_id,
                    "cols": 101,
                    "rows": 37,
                    "pid": terminal["pid"],
                    "replayed": True,
                }
                replay = await second.recv()
                assert isinstance(replay, bytes)
                assert b"old-history\r\n" not in replay
                assert b"history-line-5099\r\n" in replay
                assert session_line in replay
                await first.wait_closed()
                assert (first.close_code, first.close_reason) == (4009, "superseded")

                await second.send("not JSON")
                await second.send('{"type":"unrecognized"}')
                await second.send(b"exit 7\r")
                async for frame in second:
                    if isinstance(frame, str):
                        assert json.loads(frame) == {
                            "type": "exit",
                            "code": 7,
                            "signal": None,
                        }
                        break
                else:
                    pytest.fail("terminal disconnected without reporting its exit")
    finally:
        listed = await http.request("GET", "/api/terminal/list")
        result = await http.request(
            "POST", "/api/terminal/close", body={"id": terminal_id}
        )
    [exited] = listed["terminals"]
    assert (exited["id"], exited["cols"], exited["rows"]) == (terminal_id, 101, 37)
    assert (exited["alive"], exited["exit"]) == (False, {"code": 7, "signal": None})
    assert result == {"ok": True, "closed": True}
    assert await http.request(
        "POST", "/api/terminal/close", body={"id": terminal_id}
    ) == {"ok": True, "closed": False}


@pytest.mark.asyncio
async def test_terminal_rejects_invalid_lifecycle_requests(probe: Probe) -> None:
    http = probe.driver_required.http
    valid = {"cols": 80, "rows": 24, "shell": "/bin/sh"}
    for body, status, detail in (
        ({}, 400, "cols and rows"),
        ({**valid, "cols": True}, 400, "cols and rows"),
        ({**valid, "rows": 501}, 400, "cols and rows"),
        ({**valid, "cwd": ""}, 400, "cwd must be a directory"),
        ({**valid, "cwd": str(probe.workspace / "missing")}, 400, "not a directory"),
        ({**valid, "session_id": "missing-session"}, 404, "session not found"),
        (
            {**valid, "shell": str(probe.workspace / "missing-shell")},
            400,
            "No such file or directory",
        ),
    ):
        with pytest.raises(DriverHttpError) as failure:
            await http.request("POST", "/api/terminal/create", body=body)
        assert failure.value.status == status
        assert detail in failure.value.call.response["detail"]

    with pytest.raises(DriverHttpError) as invalid_id:
        await http.request("POST", "/api/terminal/close", body={"id": "missing"})
    assert invalid_id.value.status == 400
    assert invalid_id.value.call.response["detail"] == "invalid terminal id"
    async with connect(
        _terminal_url(probe, "t-00000000", cols=80, rows=24), proxy=None
    ) as missing:
        with pytest.raises(ConnectionClosedError):
            await missing.recv()
        assert (missing.close_code, missing.close_reason) == (
            4004,
            "terminal not found",
        )
    assert await http.request("GET", "/api/terminal/list") == {"terminals": []}


@pytest.mark.probe_env(
    auth={
        "enabled": True,
        "keys": [
            {"key": "terminal-admin"},
            {"key": "terminal-tool", "role": "tool_runtime"},
        ],
    },
    api_key="terminal-admin",
)
@pytest.mark.asyncio
async def test_terminal_ws_auth_and_size_errors_leave_terminal_alive(
    probe: Probe,
) -> None:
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
    terminal_id = terminal["id"]
    url = _terminal_url(probe, terminal_id, cols=80, rows=24)
    try:
        for headers in (None, {"Authorization": "Bearer terminal-tool"}):
            with pytest.raises(InvalidStatus) as rejected:
                async with connect(url, additional_headers=headers, proxy=None):
                    pytest.fail(
                        "terminal WebSocket accepted a client without admin access"
                    )
            assert rejected.value.response.status_code == 403

        admin = {"Authorization": "Bearer terminal-admin"}
        for cols in ("abc", 0):
            invalid_url = _terminal_url(probe, terminal_id, cols=cols, rows=24)
            async with connect(invalid_url, additional_headers=admin, proxy=None) as ws:
                with pytest.raises(ConnectionClosedError):
                    await ws.recv()
                assert (ws.close_code, ws.close_reason) == (
                    4008,
                    "invalid terminal size",
                )

        async with connect(url, additional_headers=admin, proxy=None) as ws:
            assert json.loads(await ws.recv())["id"] == terminal_id
            assert isinstance(await ws.recv(), bytes)
            await ws.send('{"type":"resize","cols":true,"rows":24}')
            await ws.wait_closed()
            assert (ws.close_code, ws.close_reason) == (4008, "invalid terminal size")
        assert await http.request("GET", "/api/terminal/list") == {
            "terminals": [terminal]
        }
    finally:
        await http.request("POST", "/api/terminal/close", body={"id": terminal_id})


@pytest.mark.asyncio
async def test_terminal_preserves_large_binary_input(probe: Probe) -> None:
    data = bytes(range(256)) * 512
    (probe.workspace / "digest.py").write_text(
        f"""\
import hashlib
import os
import termios
import tty

original = termios.tcgetattr(0)
try:
    tty.setraw(0)
    os.write(1, b"ready for input\\n")
    received = bytearray()
    while len(received) < {len(data)}:
        received.extend(os.read(0, {len(data)} - len(received)))
finally:
    termios.tcsetattr(0, termios.TCSADRAIN, original)
print(hashlib.sha256(received).hexdigest(), flush=True)
""",
        encoding="utf-8",
    )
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
    terminal_id = terminal["id"]
    url = _terminal_url(probe, terminal_id, cols=80, rows=24)
    try:
        async with connect(url, proxy=None) as ws, asyncio.timeout(10):
            assert json.loads(await ws.recv())["type"] == "attached"
            await ws.send(f"{shlex.quote(sys.executable)} ./digest.py\r".encode())
            output = bytearray()
            while b"ready for input\n" not in output:
                frame = await ws.recv()
                assert isinstance(frame, bytes)
                output.extend(frame)
            await ws.send(data)
            expected = hashlib.sha256(data).hexdigest().encode() + b"\r\n"
            output.clear()
            while expected not in output:
                frame = await ws.recv()
                assert isinstance(frame, bytes)
                output.extend(frame)
    finally:
        await http.request("POST", "/api/terminal/close", body={"id": terminal_id})
