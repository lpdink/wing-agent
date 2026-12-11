"""OpenSSH loopback tunnel transport."""

from __future__ import annotations

import asyncio
import math
import os
import signal
import socket
from collections.abc import Awaitable, Callable
from contextlib import suppress
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Protocol

from .ssh_config import HostSpec

LOOPBACK = "127.0.0.1"
_PORT_ATTEMPTS = 3
_CONTROL_POLL = 0.05


class Tunnel(Protocol):
    port: int

    async def wait(self) -> None: ...

    async def aclose(self) -> None: ...


TunnelFactory = Callable[[HostSpec, float], Awaitable[Tunnel]]


def _reserve_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
        listener.bind((LOOPBACK, 0))
        return int(listener.getsockname()[1])


async def _terminate(process: asyncio.subprocess.Process) -> None:
    with suppress(ProcessLookupError):
        os.killpg(process.pid, signal.SIGTERM)
    try:
        await asyncio.wait_for(process.wait(), 1)
    except TimeoutError:
        with suppress(ProcessLookupError):
            os.killpg(process.pid, signal.SIGKILL)
        await process.wait()


async def _spawn(*args: str) -> asyncio.subprocess.Process:
    # Reap a child even when shutdown races with subprocess creation.
    spawn = asyncio.create_task(
        asyncio.create_subprocess_exec(
            "ssh",
            *args,
            stdin=asyncio.subprocess.DEVNULL,
            stdout=asyncio.subprocess.DEVNULL,
            stderr=asyncio.subprocess.PIPE,
            start_new_session=True,
            env={**os.environ, "LC_ALL": "C", "SSH_ASKPASS_REQUIRE": "never"},
        )
    )
    try:
        return await asyncio.shield(spawn)
    except asyncio.CancelledError:
        process = await spawn
        await _terminate(process)
        raise


async def _forward(control: Path, host: HostSpec) -> int:
    for _ in range(_PORT_ATTEMPTS):
        port = _reserve_port()
        spec = f"{LOOPBACK}:{port}:{LOOPBACK}:{host.port}"
        process = await _spawn(
            "-F",
            "/dev/null",
            "-S",
            str(control),
            "-O",
            "forward",
            "-L",
            spec,
            "--",
            host.alias,
        )
        try:
            _, stderr = await process.communicate()
        except asyncio.CancelledError:
            await _terminate(process)
            raise
        if process.returncode == 0:
            return port
        # The control command reports a generic failure. The master owns the bind,
        # so retry with a fresh port while the master is still reachable.
        if not control.exists():
            raise OSError(
                stderr.decode(errors="replace").strip() or "SSH control connection lost"
            )
    raise OSError("SSH could not bind a loopback forwarding port")


class SSHTunnel:
    def __init__(
        self,
        port: int,
        process: asyncio.subprocess.Process,
        directory: TemporaryDirectory[str],
        diagnostics: asyncio.Task[bytes],
    ) -> None:
        self.port = port
        self._process = process
        self._directory = directory
        self._diagnostics = diagnostics

    async def wait(self) -> None:
        await self._process.wait()

    async def aclose(self) -> None:
        try:
            await _terminate(self._process)
            await self._diagnostics
        finally:
            self._directory.cleanup()


async def open_ssh_tunnel(host: HostSpec, timeout: float) -> Tunnel:
    # macOS sockaddr_un paths are short even when TMPDIR is long.
    directory = TemporaryDirectory(prefix="wing-fleet-", dir="/tmp")
    control = Path(directory.name) / "ssh"
    process = None
    diagnostics = None
    try:
        async with asyncio.timeout(timeout):
            args = [
                "-N",
                "-T",
                "-M",
                "-S",
                str(control),
                "-o",
                "BatchMode=yes",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "ControlPersist=no",
                "-o",
                "ForkAfterAuthentication=no",
                "-o",
                "PermitLocalCommand=no",
                "-o",
                "RemoteCommand=none",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "-o",
                f"ConnectTimeout={math.ceil(timeout)}",
            ]
            if host.hostname_override is not None:
                args.extend(("-o", f"HostName={host.hostname_override}"))
            if host.user_override is not None:
                args.extend(("-l", host.user_override))
            process = await _spawn(*args, "--", host.alias)
            assert process.stderr is not None
            diagnostics = asyncio.create_task(process.stderr.read())
            while not control.exists():
                if process.returncode is not None:
                    detail = (await diagnostics).decode(errors="replace").strip()
                    raise OSError(
                        detail or f"SSH exited with code {process.returncode}"
                    )
                await asyncio.sleep(_CONTROL_POLL)
            port = await _forward(control, host)
        return SSHTunnel(port, process, directory, diagnostics)
    except BaseException:
        try:
            if process is not None:
                await _terminate(process)
            if diagnostics is not None:
                await diagnostics
        finally:
            directory.cleanup()
        raise
