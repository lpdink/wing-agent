"""Instance ownership follows the external session store in setup mode too."""

from __future__ import annotations

import asyncio
import json
from pathlib import Path

import pytest

from wing_probe import Probe, reserve_port
from wing_probe.env import DEFAULT_HOST


@pytest.mark.asyncio
async def test_shared_session_root_blocks_setup_gateway(
    probe: Probe, tmp_path: Path
) -> None:
    primary = probe.env
    holder = primary.process
    binary = primary.gateway_bin
    assert holder is not None and binary is not None and primary.port is not None
    lock = primary.sessions_path / ".gateway.lock"
    metadata = json.loads(lock.read_bytes())
    assert metadata["pid"] == holder.pid
    assert (metadata["host"], metadata["port"]) == (DEFAULT_HOST, primary.port)
    health = await probe.driver_required.http.health()
    assert (metadata["version"], metadata["commit"]) == (
        health["version"],
        health["commit"],
    )

    second_home = tmp_path / "setup-wing"
    alias = tmp_path / "aliased-sessions"
    alias.symlink_to(primary.sessions_path, target_is_directory=True)
    child_env = primary.env_vars()
    child_env.update(
        HOME=str(tmp_path), WING_HOME=str(second_home), WING_SESSIONS_PATH=str(alias)
    )
    child = await asyncio.create_subprocess_exec(
        str(binary),
        "-p",
        str(reserve_port()),
        cwd=str(tmp_path),
        env=child_env,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.STDOUT,
    )
    try:
        async with asyncio.timeout(30):
            output, _ = await child.communicate()
    finally:
        if child.returncode is None:
            child.kill()
            await child.wait()
    text = output.decode("utf-8", "replace")
    assert child.returncode == 75, text
    assert "WING_SESSIONS_PATH" in text, text
    assert f"pid {holder.pid}" in text, text
    assert f"{DEFAULT_HOST}:{primary.port}" in text, text
    assert json.loads(lock.read_bytes()) == metadata
    assert holder.poll() is None
    assert (await probe.driver_required.http.health())["status"] == "ok"
