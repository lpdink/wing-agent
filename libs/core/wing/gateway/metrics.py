"""Prometheus readouts and HTTP instrumentation for the gateway."""

from __future__ import annotations

import asyncio
from collections.abc import Callable, Iterable
from contextvars import ContextVar
from dataclasses import dataclass, field
from math import floor
from stat import S_ISREG
from time import monotonic
from typing import TYPE_CHECKING, cast

from starlette.types import ASGIApp, Message, Receive, Scope, Send

from wing.build_info import get_commit, get_version
from wing.config import get_wing_home
from wing.db import (
    DIAGNOSTIC_BUSY_TIMEOUT_MS,
    database_path,
    database_ready,
    get_database,
)
from wing.provider import pool
from wing.telemetry import process
from wing.telemetry.registry import registry

if TYPE_CHECKING:
    from wing.gateway.server import GatewayServer
    from wing.gateway.terminal.service import TerminalService

METRICS_PATH = "/metrics"
_HEALTH_PATH = "/api/health"
_HTTP_METHODS = frozenset(
    {"GET", "HEAD", "POST", "PUT", "DELETE", "CONNECT", "OPTIONS", "TRACE", "PATCH"}
)


class HttpMetricsMiddleware:
    def __init__(self, app: ASGIApp) -> None:
        self.app = app

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        if scope["type"] != "http":
            await self.app(scope, receive, send)
            return

        path = scope["path"]
        root_path = scope.get("root_path", "")
        if root_path and path.startswith(f"{root_path}/"):
            path = path[len(root_path) :]
        if path == METRICS_PATH:
            await self.app(scope, receive, send)
            return

        started = monotonic()
        status = 500

        async def send_with_status(message: Message) -> None:
            nonlocal status
            if message["type"] == "http.response.start":
                status = message["status"]
            await send(message)

        try:
            await self.app(scope, receive, send_with_status)
        except Exception:
            status = 500
            raise
        finally:
            route = getattr(scope.get("route"), "path", "unmatched")
            method = scope["method"]
            _http_requests.inc(
                method=method if method in _HTTP_METHODS else "other",
                route=route,
                status=str(status),
            )
            if path != _HEALTH_PATH and route != _HEALTH_PATH:
                _http_duration.observe(monotonic() - started, route=route)


class LoopLagSampler:
    def __init__(self) -> None:
        self._task: asyncio.Task[None] | None = None
        self.last = 0.0
        self._max = 0.0

    def start(self) -> None:
        if self._task is None:
            self.last = self._max = 0.0
            self._task = asyncio.create_task(self._run())

    async def stop(self) -> None:
        task = self._task
        if task is not None:
            self._task = None
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)

    def take_max(self) -> float:
        value, self._max = self._max, 0.0
        return value

    async def _run(self) -> None:
        loop = asyncio.get_running_loop()
        deadline = loop.time() + 1.0
        while True:
            await asyncio.sleep(deadline - loop.time())
            self.last = max(0.0, loop.time() - deadline)
            self._max = max(self._max, self.last)
            # Keep the original cadence without replaying missed ticks.
            deadline += floor(self.last) + 1.0


@dataclass
class _Scrape:
    server: GatewayServer
    terminals: TerminalService
    sampler: LoopLagSampler
    reads: dict[Callable[[], object], object] = field(default_factory=dict)


_scrape: ContextVar[_Scrape | None] = ContextVar("metrics_scrape", default=None)


def install() -> None:
    _build_info.set(1, version=get_version() or "dev", commit=get_commit() or "unknown")


def render(
    server: GatewayServer, terminals: TerminalService, sampler: LoopLagSampler
) -> str:
    started = monotonic()
    token = _scrape.set(_Scrape(server, terminals, sampler))
    try:
        body = registry.render()
    finally:
        _scrape.reset(token)
    _scrape_duration.set(monotonic() - started)
    return body


def _active_server() -> GatewayServer | None:
    scrape = _scrape.get()
    return None if scrape is None else scrape.server


def _terminal_count() -> int | None:
    scrape = _scrape.get()
    return None if scrape is None else len(scrape.terminals.terminals)


def _scrape_only[T](reader: Callable[[], T]) -> Callable[[], T | None]:
    def read() -> T | None:
        return None if _scrape.get() is None else reader()

    return read


def _read_once[T](scrape: _Scrape, reader: Callable[[], T]) -> T:
    if reader not in scrape.reads:
        try:
            scrape.reads[reader] = reader()
        except Exception as exc:
            scrape.reads[reader] = exc
    value = scrape.reads[reader]
    if isinstance(value, Exception):
        # Each family using this shared read reports its own collector failure.
        raise value
    return cast(T, value)


def _backlog_stats() -> tuple[int, int] | None:
    server = _active_server()
    return None if server is None else server.backlog_stats()


def _sessions_live() -> Iterable[tuple[tuple[str, ...], int]] | None:
    server = _active_server()
    if server is None or server.in_setup_mode:
        return None
    counts = {"idle": 0, "working": 0, "waiting": 0}
    for session in server.runtime.sm.iter_sessions():
        status = session.status
        if status in counts:
            counts[status] += 1
    return (((status,), count) for status, count in counts.items())


def _asks_open() -> int | None:
    server = _active_server()
    if server is None or server.in_setup_mode:
        return None
    return sum(
        len(session.agent.pending_ask_ids())
        for session in server.runtime.sm.iter_sessions()
    )


def _db_size() -> int | None:
    path = database_path()
    try:
        main = path.stat()
    except FileNotFoundError:
        return None
    if not S_ISREG(main.st_mode):
        return None
    try:
        wal = path.with_name(path.name + "-wal").stat()
    except FileNotFoundError:
        return main.st_size
    return main.st_size + (wal.st_size if S_ISREG(wal.st_mode) else 0)


def _db_free_bytes() -> int | None:
    """``wing.db`` 里挂在 freelist 上的字节数（``freelist_count × page_size``）。

    这块是「已经空掉、但还是占着文件」的页——``VACUUM`` 之后归零。与
    ``wing_db_size_bytes`` 并排看才知道文件是「装着东西」还是「只剩空洞」。
    库没打开就返回 ``None``（不为一次 scrape 去开库，与 ``_db_size`` 的纪律一致）。
    两条 PRAGMA 合成一条语句（表值 PRAGMA 函数）：一次加锁、一个快照。
    """
    if not database_ready():
        return None
    rows = get_database().query(
        "SELECT (SELECT freelist_count FROM pragma_freelist_count)"
        " * (SELECT page_size FROM pragma_page_size)",
        busy_timeout_ms=DIAGNOSTIC_BUSY_TIMEOUT_MS,
    )
    if not rows or rows[0][0] is None:
        return None
    return int(rows[0][0])


def _provider_inflight() -> Iterable[tuple[tuple[str, ...], int]]:
    return (((name,), count) for name, count in pool.inflight().items())


def _host_loadavg() -> Iterable[tuple[tuple[str, ...], float]] | None:
    values = process.loadavg()
    if values is None:
        return None
    return (((period,), value) for period, value in zip(("1m", "5m", "15m"), values))


def _host_bytes(reader: Callable[[], dict[str, int] | None], key: str) -> int | None:
    scrape = _scrape.get()
    if scrape is None:
        return None
    values = _read_once(scrape, reader)
    return None if values is None else values.get(key)


def _home_disk_usage() -> tuple[int, int] | None:
    return process.disk_usage(get_wing_home())


def _pair_value(reader: Callable[[], tuple[int, int] | None], index: int) -> int | None:
    scrape = _scrape.get()
    if scrape is None:
        return None
    values = _read_once(scrape, reader)
    return None if values is None else values[index]


_build_info = registry.gauge(
    "wing_build_info", "Gateway build information", ("version", "commit")
)
registry.gauge(
    "wing_gateway_uptime_seconds",
    "Gateway uptime in seconds",
    read=lambda: None if (server := _active_server()) is None else server.uptime,
)
registry.gauge(
    "wing_gateway_setup_mode",
    "Whether the gateway is in setup mode",
    read=lambda: (
        None if (server := _active_server()) is None else int(server.in_setup_mode)
    ),
)
registry.gauge(
    "wing_gateway_ws_clients",
    "Connected event WebSocket clients",
    read=lambda: (
        None if (server := _active_server()) is None else len(server.ws_to_clients)
    ),
)
registry.gauge(
    "wing_ws_send_backlog_bytes",
    "Total bytes pending on event WebSockets",
    read=lambda: _pair_value(_backlog_stats, 0),
)
registry.gauge(
    "wing_ws_send_backlog_max_bytes",
    "Largest per-client event WebSocket backlog in bytes",
    read=lambda: _pair_value(_backlog_stats, 1),
)
registry.gauge(
    "wing_remote_tool_hosts",
    "Connected remote tool hosts",
    read=lambda: (
        None if (server := _active_server()) is None else server.remote_tools.host_count
    ),
)
registry.gauge(
    "wing_terminals",
    "Registered terminals",
    read=_terminal_count,
)
registry.gauge(
    "wing_db_ready",
    "Whether the process database is ready",
    read=_scrape_only(database_ready),
)
registry.gauge(
    "wing_db_size_bytes",
    "Database file and WAL size in bytes",
    read=_scrape_only(_db_size),
)
registry.gauge(
    "wing_db_free_bytes",
    "Free pages held inside the SQLite file, in bytes",
    read=_scrape_only(_db_free_bytes),
)
registry.gauge(
    "wing_sessions_live",
    "In-memory sessions by status",
    ("status",),
    collect=_sessions_live,
)
registry.gauge("wing_asks_open", "Pending asks in live sessions", read=_asks_open)
registry.gauge(
    "wing_provider_inflight",
    "In-flight LLM calls including retries",
    ("provider",),
    collect=_scrape_only(_provider_inflight),
)
registry.gauge(
    "wing_process_start_time_seconds",
    "Gateway start time in Unix seconds",
    read=lambda: (
        None if (server := _active_server()) is None else server.started_at.timestamp()
    ),
)
registry.counter(
    "wing_process_cpu_seconds_total",
    "Process CPU time in seconds",
    read=_scrape_only(process.cpu_seconds),
)
registry.gauge(
    "wing_process_resident_memory_peak_bytes",
    "Peak process resident memory in bytes",
    read=_scrape_only(process.peak_rss_bytes),
)
registry.gauge(
    "wing_process_open_fds",
    "Open process file descriptors",
    read=_scrape_only(process.open_fds),
)
registry.gauge(
    "wing_process_max_fds",
    "Process file descriptor soft limit",
    read=_scrape_only(process.max_fds),
)
registry.gauge(
    "wing_process_threads", "Active Python threads", read=_scrape_only(process.threads)
)
registry.gauge(
    "wing_host_loadavg",
    "Host load average",
    ("period",),
    collect=_scrape_only(_host_loadavg),
)
registry.gauge(
    "wing_host_memory_total_bytes",
    "Total host memory in bytes",
    read=lambda: _host_bytes(process.host_memory, "total"),
)
registry.gauge(
    "wing_host_memory_available_bytes",
    "Available host memory in bytes",
    read=lambda: _host_bytes(process.host_memory, "available"),
)
registry.gauge(
    "wing_host_swap_total_bytes",
    "Total host swap in bytes",
    read=lambda: _host_bytes(process.host_swap, "total"),
)
registry.gauge(
    "wing_host_swap_used_bytes",
    "Used host swap in bytes",
    read=lambda: _host_bytes(process.host_swap, "used"),
)
registry.gauge(
    "wing_home_disk_total_bytes",
    "Total capacity of the Wing home filesystem in bytes",
    read=lambda: _pair_value(_home_disk_usage, 0),
)
registry.gauge(
    "wing_home_disk_free_bytes",
    "Bytes available to Wing on its home filesystem",
    read=lambda: _pair_value(_home_disk_usage, 1),
)
registry.gauge(
    "wing_event_loop_lag_seconds",
    "Latest event loop heartbeat delay in seconds",
    read=lambda: None if (scrape := _scrape.get()) is None else scrape.sampler.last,
)
registry.gauge(
    "wing_event_loop_lag_max_seconds",
    "Maximum event loop heartbeat delay since the last scrape",
    read=lambda: (
        None if (scrape := _scrape.get()) is None else scrape.sampler.take_max()
    ),
)
_scrape_duration = registry.gauge(
    "wing_metrics_scrape_duration_seconds",
    "Time to render the previous scrape in seconds",
)
_http_requests = registry.counter(
    "wing_http_requests_total",
    "HTTP requests by method, route and status",
    ("method", "route", "status"),
)
_http_duration = registry.histogram(
    "wing_http_request_duration_seconds",
    "HTTP request duration in seconds by route",
    ("route",),
    buckets=(0.005, 0.025, 0.1, 0.5, 2, 10, 60),
)
