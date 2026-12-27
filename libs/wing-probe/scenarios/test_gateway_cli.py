"""Drive the selected gateway through the real CLI, including detached replacements."""

from __future__ import annotations

import asyncio
import fcntl
import json
import os
import subprocess
from pathlib import Path

import httpx
import pytest

from wing_probe import Probe, Turn
from wing_probe.env import DEFAULT_HOST, config_fingerprint


@pytest.mark.asyncio
@pytest.mark.probe_env(connect=False, tools=())
@pytest.mark.skipif("WING_BIN" not in os.environ, reason="requires the built Rust CLI")
async def test_gateway_cli_lifecycle(probe: Probe) -> None:
    env = probe.env
    binary, original, port = env.gateway_bin, env.process, env.port
    assert binary and original and port and port != 32523
    cli = Path(os.environ["WING_BIN"]).resolve(strict=True)
    path = env.root / "bin" / "wing-gateway"
    venv = env.wing_home / "venv/bin/wing-gateway"
    path.parent.mkdir()
    path.symlink_to(binary)
    venv.parent.mkdir(parents=True)
    child_env = {
        "PATH": str(path.parent),
        "HOME": str(env.user_home),
        "WING_HOME": str(env.wing_home),
        "WING_SESSIONS_PATH": str(env.sessions_path),
        "TMPDIR": str(env.root),
        "GOMAXPROCS": os.environ.get("GOMAXPROCS", "4"),
    }
    lock = env.wing_home / "core/gateway.lock"
    fingerprint = config_fingerprint(env.config_path)
    probe.register(env.model, Turn.of(text="persisted answer"))

    async def wing(*args: str) -> subprocess.CompletedProcess[str]:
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

    async with httpx.AsyncClient(base_url=env.gateway_url, trust_env=False) as http:

        async def owned_pid() -> int:
            settings = (await http.get("/api/settings/get")).raise_for_status().json()
            assert settings["config_path"] == str(env.config_path)
            assert settings["fingerprint"] == fingerprint
            holder = json.loads(lock.read_bytes())
            assert holder["port"] == port
            return holder["pid"]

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
            assert f", v{health['version'].removeprefix('v')}," in reused.stderr
            assert await owned_pid() == first
            del child_env["WING_GATEWAY_CMD"]
            reply = await wing("-p", "synthetic input", "--session-id", "cli-history")
            assert "persisted answer" in reply.stdout

            # The home venv must win over an executable but unusable PATH entry.
            path.unlink()
            path.symlink_to("/bin/false")
            venv.symlink_to(binary)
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
            assert (await wing("stop")).stdout.strip() == "Gateway stopped"
            assert "not running" in (await wing("stop")).stdout

            child_env["WING_GATEWAY_CMD"] = str(env.root / "missing")
            with pytest.raises(subprocess.CalledProcessError) as failed:
                await wing("start")
            assert "WING_GATEWAY_CMD" in failed.value.stderr

            venv.unlink()
            venv.symlink_to("/bin/false")
            child_env["WING_GATEWAY_CMD"] = str(binary)
            listing = await wing("ps", "--all", "--json")
            assert f"PID {await owned_pid()}," in listing.stderr
            assert "cli-history" in [row["id"] for row in json.loads(listing.stdout)]
            assert (await wing("stop")).stdout.strip() == "Gateway stopped"
        finally:
            # Probe only owns the original Popen. Check identity before cleaning up a replacement.
            try:
                await owned_pid()
            except httpx.ConnectError:
                pass
            else:
                (await http.post("/api/shutdown")).raise_for_status()
            async with asyncio.timeout(10):
                for file in (lock, env.sessions_path / ".gateway.lock"):
                    with file.open() as handle:
                        while True:
                            try:
                                fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
                                break
                            except BlockingIOError:
                                await asyncio.sleep(0.05)
