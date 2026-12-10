"""OpenSSH process lifecycle with the real transport and a fake subprocess boundary."""

import asyncio
import signal
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import cast

import pytest

from wing.gateway.fleet import transport
from wing.gateway.fleet.ssh_config import HostSpec


class SSHProcess:
    def __init__(self, pid, *, code=None, diagnostic=b""):
        self.pid = pid
        self.returncode = code
        self.stderr = asyncio.StreamReader()
        self.stderr.feed_data(diagnostic)
        self.stderr.feed_eof()
        self.exited = asyncio.Event()
        if code is not None:
            self.exited.set()

    def exit(self, code):
        self.returncode = code
        self.exited.set()

    async def wait(self):
        await self.exited.wait()
        return self.returncode

    async def communicate(self):
        await self.wait()
        return b"", await self.stderr.read()


@pytest.fixture
def ssh_processes(tmp_path, monkeypatch):
    processes = {}
    signals = []

    def process(**kwargs):
        pid = 1000 + len(processes)
        child = SSHProcess(pid, **kwargs)
        processes[pid] = child
        return child

    def killpg(pid, signum):
        signals.append((pid, signum))
        child = processes[pid]
        if child.returncode is not None:
            raise ProcessLookupError(pid)
        child.exit(-signum)

    def private_directory(*, prefix, dir):
        assert dir == "/tmp"
        return TemporaryDirectory(prefix=prefix, dir=tmp_path)

    monkeypatch.setattr(transport, "TemporaryDirectory", private_directory)
    monkeypatch.setattr(transport.os, "killpg", killpg)
    monkeypatch.setattr(transport, "_CONTROL_POLL", 0.01)
    return process, signals


@pytest.mark.asyncio
async def test_ssh_master_installs_forward_and_reaps_on_close(
    monkeypatch, ssh_processes
):
    process, signals = ssh_processes
    commands = []
    master = process()

    async def spawn(*args, **options):
        assert options["start_new_session"] is True
        assert options["stdin"] == asyncio.subprocess.DEVNULL
        assert options["stderr"] == asyncio.subprocess.PIPE
        assert options["env"]["SSH_ASKPASS_REQUIRE"] == "never"
        commands.append(args)
        control = Path(args[args.index("-S") + 1])
        if "-M" in args:
            asyncio.get_running_loop().call_later(0.002, control.touch)
            return master
        assert control.exists()
        return process(code=0)

    monkeypatch.setattr(transport.asyncio, "create_subprocess_exec", spawn)
    spec = HostSpec("dev", "dev.example", "me", 4321, "override.test", "builder")
    tunnel = await transport.open_ssh_tunnel(spec, 1.1)
    control = Path(commands[0][commands[0].index("-S") + 1])
    try:
        assert len(commands) == 2
        assert commands[0][:4] == ("ssh", "-N", "-T", "-M")
        assert {"BatchMode=yes", "ExitOnForwardFailure=yes", "ConnectTimeout=2"} <= set(
            commands[0]
        )
        assert commands[0][-6:] == (
            "-o",
            "HostName=override.test",
            "-l",
            "builder",
            "--",
            "dev",
        )
        assert commands[1] == (
            "ssh",
            "-F",
            "/dev/null",
            "-S",
            str(control),
            "-O",
            "forward",
            "-L",
            f"127.0.0.1:{tunnel.port}:127.0.0.1:4321",
            "--",
            "dev",
        )
        assert tunnel.port > 0
        assert control.is_file()
        waiting = asyncio.create_task(tunnel.wait())
        await asyncio.sleep(0)
        assert not waiting.done()
    finally:
        await tunnel.aclose()
    await waiting
    assert signals == [(master.pid, signal.SIGTERM)]
    assert not control.parent.exists()


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "diagnostic, detail",
    [(b"permission denied\n", "permission denied"), (b"", "SSH exited with code 255")],
)
async def test_ssh_reports_exit_before_control_socket(
    monkeypatch, ssh_processes, diagnostic, detail, tmp_path
):
    process, signals = ssh_processes
    master = process(code=255, diagnostic=diagnostic)

    async def spawn(*args, **options):
        return master

    monkeypatch.setattr(transport.asyncio, "create_subprocess_exec", spawn)
    with pytest.raises(OSError, match=detail):
        await transport.open_ssh_tunnel(HostSpec("dev", "dev.example", None, 4321), 1)
    assert signals == [(master.pid, signal.SIGTERM)]
    assert not list(tmp_path.iterdir())


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "socket_disappears, expected_calls, detail",
    [
        (True, 1, "SSH control connection lost"),
        (False, 3, "could not bind a loopback forwarding port"),
    ],
)
async def test_ssh_forward_errors_reap_master(
    monkeypatch, ssh_processes, tmp_path, socket_disappears, expected_calls, detail
):
    process, signals = ssh_processes
    master = process()
    forwards = []

    async def spawn(*args, **options):
        control = Path(args[args.index("-S") + 1])
        if "-M" in args:
            control.touch()
            return master
        forwards.append(args)
        if socket_disappears:
            control.unlink()
        return process(code=255)

    monkeypatch.setattr(transport.asyncio, "create_subprocess_exec", spawn)
    ports = iter(range(21000, 21003))
    monkeypatch.setattr(transport, "_reserve_port", lambda: next(ports))
    with pytest.raises(OSError, match=detail):
        await transport.open_ssh_tunnel(HostSpec("dev", "dev.example", None, 4321), 1)
    assert [args[8] for args in forwards] == [
        f"127.0.0.1:{port}:127.0.0.1:4321"
        for port in range(21000, 21000 + expected_calls)
    ]
    assert signals == [(master.pid, signal.SIGTERM)]
    assert not list(tmp_path.iterdir())


@pytest.mark.asyncio
async def test_ssh_timeout_while_forwarding_closes_both_processes(
    monkeypatch, ssh_processes, tmp_path
):
    process, signals = ssh_processes
    master, forward = process(), process()

    async def spawn(*args, **options):
        if "-M" in args:
            Path(args[args.index("-S") + 1]).touch()
            return master
        return forward

    monkeypatch.setattr(transport.asyncio, "create_subprocess_exec", spawn)
    with pytest.raises(TimeoutError):
        await transport.open_ssh_tunnel(
            HostSpec("dev", "dev.example", None, 4321), 0.05
        )
    assert signals == [(forward.pid, signal.SIGTERM), (master.pid, signal.SIGTERM)]
    assert not list(tmp_path.iterdir())


@pytest.mark.asyncio
async def test_cancelled_ssh_spawn_reaps_child_created_after_cancellation(
    monkeypatch, ssh_processes, tmp_path
):
    process, signals = ssh_processes
    master = process()
    spawning, ready = asyncio.Event(), asyncio.Event()

    async def spawn(*args, **options):
        spawning.set()
        await ready.wait()
        return master

    monkeypatch.setattr(transport.asyncio, "create_subprocess_exec", spawn)
    starting = asyncio.create_task(
        transport.open_ssh_tunnel(HostSpec("dev", "dev.example", None, 4321), 1)
    )
    await spawning.wait()
    starting.cancel()
    ready.set()
    with pytest.raises(asyncio.CancelledError):
        await starting
    assert signals == [(master.pid, signal.SIGTERM)]
    assert not list(tmp_path.iterdir())


@pytest.mark.asyncio
async def test_ssh_process_ignoring_term_is_killed(monkeypatch):
    signals = []
    master = SSHProcess(1000)

    def killpg(pid, signum):
        assert pid == master.pid
        signals.append(signum)
        if signum == signal.SIGKILL:
            master.exit(-signum)

    monkeypatch.setattr(transport.os, "killpg", killpg)
    await transport._terminate(cast(asyncio.subprocess.Process, master))
    assert signals == [signal.SIGTERM, signal.SIGKILL]
    assert master.returncode == -signal.SIGKILL
