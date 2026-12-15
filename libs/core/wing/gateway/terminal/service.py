"""Terminal registry and exclusive viewer lifecycle."""

from __future__ import annotations

import asyncio
import os
import time
from dataclasses import asdict, dataclass
from datetime import UTC, datetime
from uuid import uuid4

from fastapi import WebSocket, WebSocketDisconnect

from wing.common.logger import log
from wing.telemetry.registry import registry

from .history import TerminalHistory
from .pty import Pty

MAX_TERMINALS = 8

#: 无 viewer 的终端静默多久即被回收（秒）。与 ``MAX_TERMINALS`` 一样刻意不做成
#: 配置项：槽位是「并发」预算而不是历史预算，策略写死在代码里。周期回收
#: （``terminal-reap`` job）的周期不在这里——那是后台任务的声明，见
#: ``wing.background.terminal_reap``。
TERMINAL_IDLE_TTL_SECONDS = 30 * 60

_terminals_reaped = registry.counter(
    "wing_terminals_reaped_total",
    "Unwatched terminals reaped, by reason",
    ("reason",),
)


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
        # 新建即无 viewer：空闲计时从建起算——否则「建完没人挂」的终端永远不会被回收。
        self._detached_at: float | None = time.monotonic()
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

    @property
    def has_viewer(self) -> bool:
        return self._viewer is not None

    def idle_for(self, now: float) -> float | None:
        """无 viewer 已持续多少秒；有 viewer 时是 ``None``。"""
        return None if self._detached_at is None else now - self._detached_at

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
            self._detached_at = None
            self._resize(cols, rows)
            self._output = asyncio.create_task(self._pump(viewer))
            return self._output

    async def detach(self, viewer: Viewer) -> None:
        async with self._lock:
            if self._viewer is viewer:
                self._viewer = None
                self._detached_at = time.monotonic()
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
        # 撞上限时才先回收一轮，且放在锁外：reap 会 await 关闭流程（Pty.kill 最坏
        # 要两个 HANGUP_GRACE_SECONDS），不该占着建终端的锁等。常态路径零开销。
        if len(self.terminals) + len(self._closing) >= MAX_TERMINALS:
            await self.reap(idle_seconds=TERMINAL_IDLE_TTL_SECONDS)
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

    async def reap(self, *, idle_seconds: float, now: float | None = None) -> list[str]:
        """回收「没人看」的终端：shell 已退出，或无 viewer 已静默超过 ``idle_seconds``。

        有 viewer 的一律不碰（正被人用）。``now`` 可注入，单测据此免等墙钟。
        返回**真的被这次调用回收掉**的终端 id（并发 close/reap 抢先拿走的那些
        已经在别人的关闭流程里，不算）。
        """
        now = time.monotonic() if now is None else now
        victims = [
            terminal
            for terminal in self.terminals.values()
            # 不变量：``has_viewer`` 为 False ⇔ ``_detached_at`` 非 None
            # （``__init__`` 设、``attach`` 清、``detach`` 设），所以下面的 ``or 0.0``
            # 只是兜底，不是必要条件。
            if not terminal.has_viewer
            and (not terminal.alive or (terminal.idle_for(now) or 0.0) >= idle_seconds)
        ]
        reaped: list[str] = []
        for terminal in victims:
            # 快照到真正关闭之间有 await 窗口（前面几个受害者正在 Pty.kill），而
            # attach 随时可能发生：这里必须复查一次，绝不让刚挂上 viewer 的终端连人
            # 带 shell 被收掉。复查与 close() 里的 pop / begin_close 之间没有 await，
            # 所以 attach 插不进这一格。
            if terminal.has_viewer:
                continue
            # ``reason`` 的唯一产生点：``close()`` 会杀掉 shell，判据必须在那之前取。
            reason = "exited" if not terminal.alive else "idle"
            try:
                if not await self.close(terminal.id):
                    continue
            except Exception:
                # 一个受害者关不掉不能吞掉整轮：记下来接着收下一个（create() 撞上限
                # 那条路也不该把 500/400 带进请求，本该 409 或正常建终端）。
                log.exception(f"terminal reap failed: id={terminal.id}")
                continue
            _terminals_reaped.inc(reason=reason)
            log.info(f"terminal reaped: id={terminal.id} reason={reason}")
            reaped.append(terminal.id)
        return reaped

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
