"""Reconcile and supervise independent SSH host connections."""

from __future__ import annotations

import asyncio
import time
from dataclasses import dataclass, field
from pathlib import Path

import httpx

from wing.common.logger import log
from wing.config import FleetConfig

from .protocol import FleetHealth, FleetHost, HostStatus
from .ssh_config import HostSpec, discover_hosts
from .transport import LOOPBACK, Tunnel, TunnelFactory, open_ssh_tunnel

_INITIAL_BACKOFF = 1.0
#: 跨越「长期不可达」阈值之前的退避上限（秒）。它不是整体上界——之后的
#: 上限由 ``_MAX_STREAK_BACKOFF`` 定。
_MAX_BACKOFF = 60.0
#: 连续失败到这个数之后，主机被当作「长期不可达」：上限从 ``min(_MAX_BACKOFF,
#: interval)`` 抬到 ``min(interval * _FAILURE_BACKOFF_MULTIPLE,
#: _MAX_STREAK_BACKOFF)``。6 = ``log2(_MAX_BACKOFF / _INITIAL_BACKOFF)`` 向上取整，
#: 也就是 ``_INITIAL_BACKOFF * 2**failures`` 首次越过 ``_MAX_BACKOFF`` 的那一步
#: （``interval < _MAX_BACKOFF`` 的主机更早被自己的 interval 截住）；改这两个常量
#: 时要同步此值。
_FAILURE_STREAK = 6
_FAILURE_BACKOFF_MULTIPLE = 30
#: 长期不可达时的退避绝对上限（秒，30 分钟）。恢复探测延迟不跟着
#: ``probe_interval_seconds`` 一起放大：那是「在线主机健康检查间隔」，调大它
#: （慢链路）不该把一台死主机的重新发现推到几小时之后。
_MAX_STREAK_BACKOFF = 1800.0
#: ``failures`` 计数的上界：再失败也不再加长等待（此时已经顶到退避上限）。
_MAX_FAILURES = 16
_PROXY_LIMITS = httpx.Limits(max_connections=100, max_keepalive_connections=20)


@dataclass(eq=False)
class FleetConnection:
    tunnel: Tunnel
    api_key: str | None = field(repr=False)
    timeout: float
    client: httpx.AsyncClient
    lost: asyncio.Event = field(default_factory=asyncio.Event)

    @property
    def port(self) -> int:
        return self.tunnel.port


@dataclass
class _Host:
    spec: HostSpec
    interval: float
    timeout: float
    status: HostStatus = "unknown"
    health: FleetHealth | None = None
    last_probe: float | None = None
    error: str | None = None
    connection: FleetConnection | None = None
    worker: asyncio.Task[None] | None = None
    probe_requested: asyncio.Event = field(default_factory=asyncio.Event)
    probe_complete: asyncio.Future[None] | None = None
    failures: int = 0
    #: 上一次已经写进日志的失败原因（同一原因不重复刷屏）。不能复用 ``error``：
    #: 每次尝试开始时它会被清空（见 ``_watch``）。
    reported: str | None = None

    def snapshot(self) -> FleetHost:
        return FleetHost(
            alias=self.spec.alias,
            hostname=self.spec.hostname,
            user=self.spec.user,
            status=self.status,
            health=self.health,
            last_probe=self.last_probe,
            error=self.error,
        )

    def offline(self, error: str) -> None:
        self.status = "offline"
        self.health = None
        self.error = error
        self.last_probe = time.time()

    def finish_probe(self) -> None:
        if self.probe_complete is not None:
            self.probe_complete.set_result(None)
            self.probe_complete = None


def _backoff_cap(failures: int, interval: float) -> float:
    """连续 ``failures`` 次失败之后的退避上限（秒）。"""
    cap = min(_MAX_BACKOFF, interval)
    if failures >= _FAILURE_STREAK:
        cap = max(cap, min(interval * _FAILURE_BACKOFF_MULTIPLE, _MAX_STREAK_BACKOFF))
    return cap


def _backoff_delay(failures: int, interval: float) -> float:
    """连续 ``failures`` 次失败之后，下一次探测前等多少秒。

    周期重探 + 失败退避：连不上的主机按失败次数指数退避，连续失败
    ``_FAILURE_STREAK`` 次之后上限从 ``min(_MAX_BACKOFF, interval)`` 抬到
    ``interval * _FAILURE_BACKOFF_MULTIPLE``，但不超过 ``_MAX_STREAK_BACKOFF``。
    退避只约束自动重试：``POST /api/fleet/refresh``，以及换掉 ``_Host`` 或改
    ``interval`` 的配置变更，仍然立刻重探。
    """
    return min(_INITIAL_BACKOFF * 2**failures, _backoff_cap(failures, interval))


class FleetSupervisor:
    def __init__(
        self,
        *,
        tunnel_factory: TunnelFactory = open_ssh_tunnel,
        ssh_config: Path | None = None,
    ) -> None:
        self._open_tunnel = tunnel_factory
        self._ssh_config = ssh_config
        self._hosts: dict[str, _Host] = {}
        self._lock = asyncio.Lock()
        self._active = False

    async def start(self, config: FleetConfig | None) -> None:
        self._active = True
        await self.reconcile(config)

    async def stop(self) -> None:
        self._active = False
        await self.reconcile(None)

    async def reconcile(self, config: FleetConfig | None) -> None:
        """Keep unchanged tunnels, and retire removed or changed connections."""
        async with self._lock:
            wanted = {}
            if self._active and config is not None and config.enabled:
                path = self._ssh_config or Path.home() / ".ssh" / "config"
                for spec in await asyncio.to_thread(discover_hosts, path, config):
                    wanted[spec.alias] = _Host(
                        spec,
                        config.probe_interval_seconds,
                        config.connect_timeout_seconds,
                    )
            retiring = []
            for alias, host in self._hosts.items():
                new = wanted.get(alias)
                if (
                    new is not None
                    and new.spec == host.spec
                    and new.timeout == host.timeout
                ):
                    if new.interval != host.interval:
                        host.interval = new.interval
                        host.probe_requested.set()
                    wanted[alias] = host
                elif host.worker is not None:
                    host.worker.cancel()
                    host.finish_probe()
                    retiring.append(host.worker)
            self._hosts = wanted
            for host in wanted.values():
                if host.worker is None:
                    self._start_worker(host)
                elif host.worker.done():
                    self._worker_finished(host, host.worker)
            if retiring:
                await asyncio.shield(asyncio.gather(*retiring, return_exceptions=True))

    def _start_worker(self, host: _Host, *, retry: bool = False) -> None:
        worker = asyncio.create_task(
            self._watch(host, retry=retry), name=f"fleet:{host.spec.alias}"
        )
        host.worker = worker
        worker.add_done_callback(lambda finished: self._worker_finished(host, finished))

    def _worker_finished(self, host: _Host, worker: asyncio.Task[None]) -> None:
        error = None if worker.cancelled() else worker.exception()
        alias = host.spec.alias
        if (
            not self._active
            or self._hosts.get(alias) is not host
            or host.worker is not worker
        ):
            return
        detail = f"Fleet worker for {alias} stopped unexpectedly"
        if error is not None:
            detail = f"{detail}: {error or type(error).__name__}"
        log.error(detail, exc_info=error)
        host.offline(detail)
        host.finish_probe()
        self._start_worker(host, retry=True)

    def hosts(self) -> list[FleetHost]:
        return [self._hosts[alias].snapshot() for alias in sorted(self._hosts)]

    def target(self, alias: str) -> tuple[bool, FleetConnection | None]:
        host = self._hosts.get(alias)
        if host is None:
            return False, None
        return True, host.connection if host.status == "online" else None

    def lost(self, alias: str, connection: FleetConnection) -> None:
        host = self._hosts.get(alias)
        if (
            host is not None
            and host.connection is connection
            and host.status == "online"
        ):
            host.offline("Could not reach the remote Gateway through SSH")
            connection.lost.set()

    async def refresh(self, config: FleetConfig) -> None:
        await self.reconcile(config)
        pending = []
        for host in self._hosts.values():
            if host.probe_complete is None:
                host.probe_complete = asyncio.get_running_loop().create_future()
                host.probe_requested.set()
            pending.append(asyncio.shield(host.probe_complete))
        await asyncio.gather(*pending)

    async def _watch(self, host: _Host, *, retry: bool = False) -> None:
        try:
            if retry:
                await self._backoff(host)
            while True:
                tunnel = None
                try:
                    host.probe_requested.clear()
                    host.status = "connecting"
                    host.error = None
                    tunnel = await self._open_tunnel(host.spec, host.timeout)
                    host.connection = FleetConnection(
                        tunnel,
                        host.spec.api_key,
                        host.timeout,
                        httpx.AsyncClient(
                            base_url=f"http://{LOOPBACK}:{tunnel.port}",
                            trust_env=False,
                            limits=_PROXY_LIMITS,
                            timeout=httpx.Timeout(None, connect=host.timeout),
                        ),
                    )
                    await self._watch_tunnel(host, host.connection)
                except (OSError, TimeoutError, ValueError, httpx.HTTPError) as exc:
                    detail = " ".join(str(exc).split()) or (
                        "Timed out connecting to the SSH host or Gateway"
                    )
                    if detail != host.reported:
                        host.reported = detail
                        log.debug(f"Fleet host {host.spec.alias}: {detail}")
                    host.offline(detail)
                except Exception as exc:
                    host.offline(str(exc) or type(exc).__name__)
                    raise
                finally:
                    if tunnel is not None:
                        connection, host.connection = host.connection, None
                        if host.status == "online":
                            host.offline("SSH tunnel stopped")
                        cleanup = asyncio.create_task(
                            self._close(
                                host.spec.alias,
                                tunnel,
                                connection.client if connection else None,
                            )
                        )
                        try:
                            await asyncio.shield(cleanup)
                        except asyncio.CancelledError:
                            await cleanup
                            raise
                host.finish_probe()
                await self._backoff(host)
        finally:
            host.finish_probe()

    @staticmethod
    async def _backoff(host: _Host) -> None:
        delay = _backoff_delay(host.failures, host.interval)
        if host.failures == _FAILURE_STREAK:
            # 「升级为长期不可达」这个状态转移必须在默认可见的级别上留痕：此后到
            # 恢复之前同一原因只剩一行 DEBUG，而控制台默认是 WARNING。
            log.warning(
                f"Fleet host {host.spec.alias} still unreachable after "
                f"{host.failures} consecutive failures; backing off up to "
                f"{_backoff_cap(_MAX_FAILURES, host.interval):.0f}s: {host.error}"
            )
        host.failures = min(host.failures + 1, _MAX_FAILURES)
        try:
            await asyncio.wait_for(host.probe_requested.wait(), delay)
        except TimeoutError:
            pass

    @staticmethod
    async def _close(
        alias: str, tunnel: Tunnel, client: httpx.AsyncClient | None
    ) -> None:
        try:
            await tunnel.aclose()
        except Exception:
            log.exception(f"Fleet host {alias}: SSH tunnel cleanup failed")
        finally:
            if client is not None:
                try:
                    await client.aclose()
                except Exception:
                    log.exception(
                        f"Fleet host {alias}: HTTP proxy client cleanup failed"
                    )

    async def _watch_tunnel(self, host: _Host, connection: FleetConnection) -> None:
        exited = asyncio.create_task(connection.tunnel.wait())
        lost = asyncio.create_task(connection.lost.wait())
        try:
            # Keep health traffic independent of the streaming proxy pool.
            async with httpx.AsyncClient(trust_env=False) as probe:
                while True:
                    host.probe_requested.clear()
                    async with asyncio.timeout(host.timeout):
                        response = await probe.get(
                            connection.client.base_url.join("/api/health")
                        )
                    response.raise_for_status()
                    data = response.json()
                    if (
                        not isinstance(data, dict)
                        or data.get("service") != "wing-gateway"
                        or data.get("status") != "ok"
                    ):
                        raise ValueError(
                            "SSH forwarded port did not report Gateway health"
                        )
                    health = FleetHealth.model_validate(data)
                    if lost.done() or exited.done() or connection.lost.is_set():
                        raise OSError("SSH tunnel disconnected")
                    host.failures = 0
                    host.reported = None
                    host.health = health
                    host.last_probe = time.time()
                    host.error = None
                    host.status = "online"
                    host.finish_probe()
                    requested = asyncio.create_task(host.probe_requested.wait())
                    try:
                        done, _ = await asyncio.wait(
                            {exited, lost, requested},
                            timeout=host.interval,
                            return_when=asyncio.FIRST_COMPLETED,
                        )
                    finally:
                        requested.cancel()
                        await asyncio.gather(requested, return_exceptions=True)
                    if exited in done or lost in done:
                        raise OSError("SSH tunnel disconnected")
        finally:
            exited.cancel()
            lost.cancel()
            await asyncio.gather(exited, lost, return_exceptions=True)
