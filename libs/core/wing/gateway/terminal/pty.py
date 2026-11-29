"""Unix PTY I/O, job control, and process cleanup."""

from __future__ import annotations

import asyncio
import errno
import fcntl
import os
import pty
import signal
import struct
import termios
from contextlib import suppress
from functools import partial

INPUT_BUFFER_BYTES = 64 * 1024
HANGUP_GRACE_SECONDS = 1


class Pty:
    def __init__(self, master: int, process: asyncio.subprocess.Process) -> None:
        self.master: int | None = master
        self.process = process
        self.exited = asyncio.create_task(process.wait())
        self._input_lock = asyncio.Lock()
        self._input_done: asyncio.Future[OSError | None] | None = None

    @classmethod
    async def spawn(
        cls, shell: str, cwd: str, env: dict[str, str], cols: int, rows: int
    ) -> Pty:
        master, slave = pty.openpty()
        try:
            os.set_blocking(master, False)
            _set_size(slave, cols, rows)
            process = await asyncio.create_subprocess_exec(
                shell,
                "-l",
                "-i",
                stdin=slave,
                stdout=slave,
                stderr=slave,
                cwd=cwd,
                env=env,
                preexec_fn=partial(_claim_terminal, slave),
            )
        except BaseException:
            os.close(master)
            raise
        finally:
            os.close(slave)
        return cls(master, process)

    async def read(self) -> bytes:
        master = self.master
        if master is None:
            return b""
        loop = asyncio.get_running_loop()
        while True:
            try:
                return os.read(master, 64 * 1024)
            except BlockingIOError:
                if self.exited.done():
                    return b""
            except OSError as exc:
                if exc.errno == errno.EIO:  # PTY EOF on macOS and Linux.
                    return b""
                raise
            ready = loop.create_future()

            def wake(_exited: asyncio.Task[int] | None = None) -> None:
                if not ready.done():
                    ready.set_result(None)

            loop.add_reader(master, wake)
            self.exited.add_done_callback(wake)
            try:
                await ready
            finally:
                self.exited.remove_done_callback(wake)
                loop.remove_reader(master)

    async def write(self, data: bytes) -> None:
        async with self._input_lock:
            # A staged chunk drains even if its viewer disconnects. Finish it
            # before accepting bytes from a replacement viewer.
            if self._input_done is not None:
                await asyncio.shield(self._input_done)
            for offset in range(0, len(data), INPUT_BUFFER_BYTES):
                master = self.master
                if master is None or self.exited.done():
                    return
                chunk = data[offset : offset + INPUT_BUFFER_BYTES]
                error = await asyncio.shield(self._stage_input(master, chunk))
                if error is not None:
                    if error.errno == errno.EIO:
                        return
                    raise error

    def _stage_input(self, master: int, chunk: bytes) -> asyncio.Future[OSError | None]:
        loop = asyncio.get_running_loop()
        done = loop.create_future()
        pending = memoryview(chunk)

        def flush() -> None:
            nonlocal pending
            error = None
            try:
                pending = pending[os.write(master, pending) :]
            except BlockingIOError:
                return
            except OSError as exc:
                error = exc
            if not pending or error is not None:
                if self._input_done is not None:
                    loop.remove_writer(master)
                    self._input_done = None
                done.set_result(error)

        flush()
        if not done.done():
            loop.add_writer(master, flush)
            self._input_done = done
        return done

    def resize(self, cols: int, rows: int, *, redraw: bool = False) -> None:
        if self.master is None or self.exited.done():
            return
        _set_size(self.master, cols, rows)
        if redraw:
            # TIOCSWINSZ only signals on a size change. Replay also needs a
            # redraw at the same size, and the foreground job owns that redraw.
            with suppress(OSError):
                foreground = os.tcgetpgrp(self.master)
                if foreground > 0:
                    os.killpg(foreground, signal.SIGWINCH)

    def close_master(self) -> None:
        if self.master is None:
            return
        if self._input_done is not None:
            asyncio.get_running_loop().remove_writer(self.master)
            self._input_done.set_result(None)
            self._input_done = None
        os.close(self.master)
        self.master = None

    async def kill(self, *, shutdown: bool) -> None:
        self.close_master()
        if shutdown:
            # Hang up like a physical terminal. Independent job groups keep
            # their own HUP semantics, including the CLI restarting us.
            if not await self._shell_exited_after_grace():
                groups = {self.process.pid}
                _signal_groups(groups, signal.SIGTERM)
                if not await self._shell_exited_after_grace():
                    _signal_groups(groups, signal.SIGKILL)
        elif await self._process_groups():
            await asyncio.sleep(HANGUP_GRACE_SECONDS)
            groups = await self._process_groups()
            if groups:
                _signal_groups(groups, signal.SIGTERM)
                await asyncio.sleep(HANGUP_GRACE_SECONDS)
                _signal_groups(await self._process_groups(), signal.SIGKILL)
        await self.exited

    async def _shell_exited_after_grace(self) -> bool:
        done, _ = await asyncio.wait((self.exited,), timeout=HANGUP_GRACE_SECONDS)
        return bool(done)

    async def _process_groups(self) -> set[int]:
        # Interactive job control can create several process groups in the
        # shell's session, including background jobs that never get PTY SIGHUP.
        ps = await asyncio.create_subprocess_exec(
            "/bin/ps", "-ax", "-o", "pid=", stdout=asyncio.subprocess.PIPE
        )
        stdout, _ = await ps.communicate()
        groups = set()
        if self.process.returncode is None:
            groups.add(self.process.pid)
        for raw_pid in stdout.split():
            pid = int(raw_pid)
            with suppress(ProcessLookupError, PermissionError):
                if os.getsid(pid) == self.process.pid:
                    groups.add(os.getpgid(pid))
        return groups


def _claim_terminal(slave: int) -> None:
    # uvloop invokes preexec_fn before its setsid and stdio redirection.
    os.setsid()
    fcntl.ioctl(slave, termios.TIOCSCTTY, 0)


def _set_size(fd: int, cols: int, rows: int) -> None:
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))


def _signal_groups(groups: set[int], sig: signal.Signals) -> None:
    for group in groups:
        with suppress(ProcessLookupError):
            os.killpg(group, sig)
