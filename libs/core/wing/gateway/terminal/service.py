"""Terminal registry and exclusive viewer lifecycle."""

from __future__ import annotations

import asyncio
import os
from dataclasses import asdict, dataclass
from datetime import UTC, datetime
from uuid import uuid4

from fastapi import WebSocket, WebSocketDisconnect

from wing.common.logger import log

from .history import TerminalHistory
from .pty import Pty

MAX_TERMINALS = 8


class TerminalLimitError(Exception):
    pass


@dataclass(frozen=True)
class ExitStatus:
    code: int | None
    signal: int | None


@dataclass
class Viewer:
    ws: WebSocket
    close: tuple[int, str] = (1000, "")


class Terminal:
    def __init__(
        self, id: str, pty: Pty, cwd: str, shell: str, cols: int, rows: int
    ) -> None:
        self.id = id
        self.pty = pty
        self.cwd = cwd
        self.shell = shell
        self.title = os.path.basename(shell)
        self.pid = pty.process.pid
        self.cols = cols
        self.rows = rows
        self.created_at = datetime.now(UTC)
        self.history = TerminalHistory()
        self._viewer: Viewer | None = None
        self._closed = False
        self._lock = asyncio.Lock()
        self._output = asyncio.create_task(self._pump())

    @property
    def exit(self) -> ExitStatus | None:
        result = self.pty.process.returncode
        if result is None:
            return None
        return ExitStatus(result, None) if result >= 0 else ExitStatus(None, -result)

    @property
    def alive(self) -> bool:
        return self.exit is None

    def begin_close(self) -> None:
        self._closed = True
        if self._viewer is not None:
            self._viewer.close = (1000, "terminal closed")

    async def stop(self, *, shutdown: bool) -> None:
        async with self._lock:
            await self._stop_output()
        await self.pty.kill(shutdown=shutdown)

    async def attach(
        self, viewer: Viewer, cols: int, rows: int
    ) -> asyncio.Task[None] | None:
        async with self._lock:
            if self._closed:
                return None
            if self._viewer is not None:
                self._viewer.close = (4009, "superseded")
            await self._stop_output()
            if self._closed:
                return None
            self._viewer = viewer
            self._resize(cols, rows)
            self._output = asyncio.create_task(self._pump(viewer))
            return self._output

    async def detach(self, viewer: Viewer) -> None:
        async with self._lock:
            if self._viewer is viewer:
                self._viewer = None
                await self._stop_output()
                if not self._closed:
                    self._output = asyncio.create_task(self._pump())

    async def input(self, viewer: Viewer, data: bytes) -> None:
        if self._owns_input(viewer):
            await self.pty.write(data)

    def resize(self, viewer: Viewer, cols: int, rows: int) -> None:
        if self._owns_input(viewer):
            self._resize(cols, rows)

    def _owns_input(self, viewer: Viewer) -> bool:
        return self._viewer is viewer and not self._closed and viewer.close[0] == 1000

    def _resize(self, cols: int, rows: int) -> None:
        self.pty.resize(cols, rows)
        self.cols, self.rows = cols, rows

    async def _stop_output(self) -> None:
        self._output.cancel()
        await asyncio.gather(self._output, return_exceptions=True)

    async def _pump(self, viewer: Viewer | None = None) -> None:
        ws = viewer.ws if viewer is not None else None
        try:
            if ws is not None:
                await ws.send_json(
                    {
                        "type": "attached",
                        "id": self.id,
                        "cols": self.cols,
                        "rows": self.rows,
                        "pid": self.pid,
                        "replayed": self.history.truncated,
                    }
                )
                await ws.send_bytes(self.history.replay())
                self.pty.resize(self.cols, self.rows, redraw=True)
            while data := await self.pty.read():
                self.history.append(data)
                if ws is not None:
                    await ws.send_bytes(data)
                await asyncio.sleep(0)
            await asyncio.shield(self.pty.exited)
            self.pty.close_master()
            status = self.exit
            if ws is not None and status is not None:
                await ws.send_json({"type": "exit", **asdict(status)})
        except WebSocketDisconnect:
            pass
        except Exception:
            log.exception("terminal %s output pump failed", self.id)


class TerminalService:
    def __init__(self) -> None:
        self.terminals: dict[str, Terminal] = {}
        self._closing: dict[str, asyncio.Task[None]] = {}
        self._create_lock = asyncio.Lock()
        self._stopping = False

    async def create(
        self,
        *,
        cwd: str,
        shell: str | None,
        session_id: str | None,
        cols: int,
        rows: int,
    ) -> Terminal:
        async with self._create_lock:
            if (
                self._stopping
                or len(self.terminals) + len(self._closing) >= MAX_TERMINALS
            ):
                raise TerminalLimitError
            id = f"t-{uuid4().hex[:8]}"
            while id in self.terminals or id in self._closing:
                id = f"t-{uuid4().hex[:8]}"
            if shell is None:
                shell = os.environ.get("SHELL") or "/bin/zsh"
            env = dict(os.environ, TERM="xterm-256color", COLORTERM="truecolor")
            env.setdefault("LANG", "en_US.UTF-8")
            env.setdefault("LC_ALL", "en_US.UTF-8")
            if session_id is None:
                env.pop("WING_SESSION_ID", None)
            else:
                env["WING_SESSION_ID"] = session_id
            pty = await Pty.spawn(shell, cwd, env, cols, rows)
            terminal = Terminal(id, pty, cwd, shell, cols, rows)
            self.terminals[id] = terminal
            return terminal

    async def close(self, id: str) -> bool:
        terminal = self.terminals.pop(id, None)
        if terminal is None:
            return False
        await asyncio.shield(self._start_close(terminal, shutdown=False))
        return True

    async def shutdown(self) -> None:
        async with self._create_lock:
            self._stopping = True
            for terminal in self.terminals.values():
                self._start_close(terminal, shutdown=True)
            self.terminals.clear()
        await asyncio.gather(*self._closing.values())

    def _start_close(self, terminal: Terminal, *, shutdown: bool) -> asyncio.Task[None]:
        terminal.begin_close()
        task = asyncio.create_task(self._finish_close(terminal, shutdown=shutdown))
        self._closing[terminal.id] = task
        return task

    async def _finish_close(self, terminal: Terminal, *, shutdown: bool) -> None:
        try:
            await terminal.stop(shutdown=shutdown)
        finally:
            del self._closing[terminal.id]
