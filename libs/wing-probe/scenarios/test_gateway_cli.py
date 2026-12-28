"""Drive the Go gateway through the real CLI, including detached replacements."""

from __future__ import annotations

import asyncio
import fcntl
import json
import os
import signal
import socket
import subprocess
import sys
from contextlib import suppress
from pathlib import Path

import httpx
import pytest

from wing_probe import Probe, Turn
from wing_probe.env import DEFAULT_HOST, config_fingerprint, coverage_enabled


def _gateway_launcher(root: Path) -> Path:
    # Keep a private lease across exec, even if the daemon never reaches HTTP or its own locks.
    launcher = root / "launch"
    launcher.write_text("""#!/bin/sh
export PATH="$PROBE_PATH"
unset PROBE_PATH WING_GATEWAY_CMD
exec "$PROBE_PYTHON" - "$PROBE_BINARY" "$@" <<'PYTHON'
import fcntl, json, os, sys
from pathlib import Path

root = Path(os.environ["TMPDIR"])
lease = (root / f"daemon-{os.getpid()}").open("x")
fcntl.flock(lease, fcntl.LOCK_EX)
if not (root / "launch").exists():
    sys.exit(1)
os.set_inheritable(lease.fileno(), True)
binary = Path(sys.argv[1])
expected = Path(os.environ["WING_GATEWAY_BIN"]).resolve(strict=True)
if not binary.is_absolute() or binary.resolve(strict=True) != expected:
    sys.exit("unexpected gateway for CLI probe")
entry = None
if directory := os.environ.get("WING_GO_PROBE_COVERAGE_DIR"):
    os.environ["GOCOVERDIR"] = str(Path(directory) / "counters")
    nodeid = os.environ["PROBE_NODE_ID"]
    entry = Path(directory) / "spawns" / f"{os.getpid()}.json"
    with entry.open("x", encoding="utf-8") as record:
        json.dump(nodeid, record)
try:
    os.execv(sys.argv[1], sys.argv[1:])
except OSError:
    if entry is not None:
        entry.unlink()
    raise
PYTHON
""")
    launcher.chmod(0o700)
    return launcher


def _locked(path: Path) -> bool:
    with path.open() as handle:
        try:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
        return False


async def _wait_unlocked(path: Path) -> None:
    async with asyncio.timeout(5):
        while _locked(path):
            await asyncio.sleep(0.05)


async def _reap_daemons(root: Path) -> None:
    # Close admission before inspecting the leases. Never send shutdown to an unverified listener.
    (root / "launch").unlink()
    for marker in root.glob("daemon-*"):
        pid = int(marker.name.removeprefix("daemon-"))
        for sig in (signal.SIGTERM, signal.SIGKILL):
            if not _locked(marker):
                break
            with suppress(ProcessLookupError):
                if hasattr(os, "pidfd_open") and hasattr(signal, "pidfd_send_signal"):
                    # Pin the process before the final check so PID reuse cannot redirect the signal.
                    fd = os.pidfd_open(pid)
                    try:
                        if _locked(marker):
                            signal.pidfd_send_signal(fd, sig)
                    finally:
                        os.close(fd)
                else:
                    os.kill(pid, sig)
            with suppress(TimeoutError):
                await _wait_unlocked(marker)
        assert not _locked(marker), f"detached gateway {pid} survived cleanup"


@pytest.mark.asyncio
@pytest.mark.probe_env(connect=False, tools=())
async def test_gateway_fast_stop(probe: Probe, request: pytest.FixtureRequest) -> None:
    env = probe.env
    process = env.process
    assert process is not None and process.poll() is None
    await env.stop()
    assert process.returncode == -signal.SIGKILL
    log = env.log_tail(max_lines=200)
    assert "--- probe: gateway exited (code=-9) ---" in log
    if directory := os.environ.get("WING_GO_PROBE_COVERAGE_DIR"):
        assert coverage_enabled()
        assert "--- probe: coverage flush ---" in log
        assert "coverage flush timed out" not in log
        root = Path(directory)
        record = root / "spawns" / f"{process.pid}.json"
        assert json.loads(record.read_bytes()) == request.node.nodeid
        (counters,) = (root / "counters").glob(f"covcounters.*.{process.pid}.*")
        assert counters.stat().st_size > 0
    else:
        assert "coverage flush" not in log


@pytest.mark.asyncio
@pytest.mark.probe_env(connect=False, tools=())
@pytest.mark.skipif("WING_BIN" not in os.environ, reason="requires the built Rust CLI")
async def test_gateway_cli_lifecycle(
    probe: Probe, request: pytest.FixtureRequest
) -> None:
    env = probe.env
    binary, original, port = env.gateway_bin, env.process, env.port
    assert binary and original and port and port != 32523
    cli = Path(os.environ["WING_BIN"]).resolve(strict=True)
    path = env.root / "bin" / "wing-gateway"
    home_bin = env.wing_home / "bin/wing-gateway"
    decoy = env.wing_home / "venv/bin/wing-gateway"
    path.parent.mkdir()
    launcher = _gateway_launcher(env.root)
    path.symlink_to(launcher)
    decoy.parent.mkdir(parents=True)
    decoy.write_text('#!/bin/sh\n: > "$WING_HOME/decoy-ran"\nexit 1\n')
    decoy.chmod(0o700)
    # Only CLI discovery uses the private PATH. Forward the probe's proxy and coverage settings.
    child_env = env.env_vars()
    child_env.pop("WING_GATEWAY_CMD", None)
    child_env.update(
        PROBE_PATH=child_env.get("PATH", os.defpath),
        PATH=str(path.parent),
        PROBE_PYTHON=sys.executable,
        PROBE_BINARY=str(binary),
        WING_GATEWAY_BIN=os.environ.get("WING_GATEWAY_BIN", str(binary)),
        TMPDIR=str(env.root),
    )
    # Rust spawns the launcher outside the coverage plugin's Python Popen hook.
    coverage_dir = os.environ.get("WING_GO_PROBE_COVERAGE_DIR")
    if coverage_dir:
        child_env.update(
            WING_GO_PROBE_COVERAGE_DIR=coverage_dir,
            PROBE_NODE_ID=request.node.nodeid,
        )
    lock = env.wing_home / "core/gateway.lock"
    fingerprint = config_fingerprint(env.config_path)
    assert fingerprint
    probe.register(env.model, Turn.of(text="persisted answer"))

    async def wing(*args: str) -> subprocess.CompletedProcess[str]:
        assert config_fingerprint(env.config_path) == fingerprint
        try:
            return await asyncio.to_thread(
                lambda: subprocess.run(
                    [cli, *args],
                    env=child_env,
                    cwd=probe.workspace,
                    stdin=subprocess.DEVNULL,
                    capture_output=True,
                    text=True,
                    check=True,
                    timeout=20,
                )
            )
        except subprocess.CalledProcessError as error:
            error.add_note(error.stderr)
            raise

    async with httpx.AsyncClient(base_url=env.gateway_url, trust_env=False) as http:

        async def owned_pid() -> int:
            settings = (await http.get("/api/settings/get")).raise_for_status().json()
            assert settings["config_path"] == str(env.config_path)
            assert settings["fingerprint"] == fingerprint
            holder = json.loads(lock.read_bytes())
            assert holder["port"] == port
            pid = holder["pid"]
            if pid != original.pid:
                assert _locked(env.root / f"daemon-{pid}")
            return pid

        assert await owned_pid() == original.pid
        health = (await http.get("/api/health")).raise_for_status().json()
        assert (await wing("stop")).stdout.strip() == "Gateway stopped"
        await asyncio.to_thread(original.wait, timeout=10)
        try:
            assert "not running" in (await wing("status")).stdout
            started = await wing("start")
            first = await owned_pid()
            assert f"PID {first}," in started.stderr
            status = await wing("status")
            assert f"ws://{DEFAULT_HOST}:{port}/ws" in status.stdout
            assert f"Version:  {health['version']}" in status.stdout
            assert f"Commit:   {health['commit'] or 'unknown'}" in status.stdout
            commit = (await wing("--version")).stdout.split("(")[1].split(")")[0]
            skew = (
                health["commit"] not in (None, "", "unknown", commit)
                and commit != "unknown"
            )
            assert ("Warning: CLI build" in status.stderr) == skew

            # A running endpoint wins even over an invalid executable override.
            child_env["WING_GATEWAY_CMD"] = str(env.root / "missing")
            reused = await wing("start")
            assert "already running" in reused.stderr
            assert f", {health['version']}, commit " in reused.stderr
            assert await owned_pid() == first
            del child_env["WING_GATEWAY_CMD"]
            reply = await wing("-p", "synthetic input", "--session-id", "cli-history")
            assert "persisted answer" in reply.stdout

            assert await owned_pid() == first
            restart = await wing("restart", "--json")
            assert json.loads(restart.stdout) == {
                "ok": True,
                "host": DEFAULT_HOST,
                "port": port,
                "stop": "stopped",
            }
            second = await owned_pid()
            assert first != second and f"PID {second}," in restart.stderr
            history = json.loads((await wing("tail", "cli-history", "--json")).stdout)
            assert [(row["role"], row["content"]) for row in history] == [
                ("user", "synthetic input"),
                ("assistant", "persisted answer"),
            ]
            assert await owned_pid() == second
            assert (await wing("stop")).stdout.strip() == "Gateway stopped"
            await _wait_unlocked(env.root / f"daemon-{second}")
            # Keep the stopped endpoint bound but not listening throughout the second stop.
            with socket.socket() as guard:
                guard.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                guard.bind((DEFAULT_HOST, port))
                guard.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 0)
                assert "not running" in (await wing("stop")).stdout

                child_env["WING_GATEWAY_CMD"] = str(env.root / "missing")
                commands = [("start",), ("tools", "--json"), ("restart",)]
                for args in commands:
                    with pytest.raises(subprocess.CalledProcessError) as failed:
                        await wing(*args)
                    assert "WING_GATEWAY_CMD" in failed.value.stderr
                del child_env["WING_GATEWAY_CMD"]
                path.unlink()
                for args in commands:
                    with pytest.raises(subprocess.CalledProcessError) as failed:
                        await wing(*args)
                    error = failed.value.stderr
                    assert "wing-gateway not found" in error
                    assert str(home_bin) in error and str(path) in error
                    assert str(decoy) not in error
                assert not (env.wing_home / "decoy-ran").exists()

            path.symlink_to(launcher)
            auto = await wing("tools", "--json")
            auto_pid = await owned_pid()
            assert f"PID {auto_pid}," in auto.stderr
            assert (await wing("stop")).stdout.strip() == "Gateway stopped"
            await _wait_unlocked(env.root / f"daemon-{auto_pid}")

            # A home installation must win over an executable but unusable PATH entry.
            path.unlink()
            path.symlink_to("/bin/false")
            home_bin.parent.mkdir(parents=True)
            home_bin.symlink_to(launcher)
            home_start = await wing("start")
            home_pid = await owned_pid()
            assert f"PID {home_pid}," in home_start.stderr
            assert (await wing("stop")).stdout.strip() == "Gateway stopped"
            await _wait_unlocked(env.root / f"daemon-{home_pid}")
            home_bin.unlink()
            home_bin.symlink_to("/bin/false")
            child_env["WING_GATEWAY_CMD"] = str(launcher)
            # Cold start without listing sessions until the new endpoint has proved ownership.
            tools = await wing("tools", "--json")
            final = await owned_pid()
            assert f"PID {final}," in tools.stderr
            assert "tools" in json.loads(tools.stdout)
            listing = await wing("ps", "--all", "--json")
            assert "already running" not in listing.stderr
            assert "cli-history" in [row["id"] for row in json.loads(listing.stdout)]
            assert await owned_pid() == final
            assert not (env.wing_home / "decoy-ran").exists()
            # Leave the last replacement live to exercise the same cleanup used on assertion failure.
        finally:
            await _reap_daemons(env.root)
            await _wait_unlocked(lock)
            await _wait_unlocked(env.sessions_path / ".gateway.lock")
            # Include Rust's detached replacements in failed reports too.
            markers = list(env.root.glob("daemon-*"))
            request.node.user_properties.extend(
                ("gateway", str(binary)) for _ in markers
            )
        if coverage_dir:
            for marker in markers:
                pid = marker.name.removeprefix("daemon-")
                entry = Path(coverage_dir) / "spawns" / f"{pid}.json"
                assert json.loads(entry.read_bytes()) == request.node.nodeid
