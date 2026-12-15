# wing/gateway/server.py — Gateway 服务器

"""
Gateway 服务器——生命周期管理器 + EventBus 事件路由。

聊天事件由 EventBus 按 client_id 路由，网关维护连接映射并在断连时清理路由。
列表订阅通过 runtime 按会话 ID 读取摘要。

FastAPI app 创建和路由注册在 app.py 中完成（App Factory 模式）。
"""

from __future__ import annotations

import asyncio
import json
import os
import socket
import sys
from collections import deque
from contextvars import Context, copy_context
from dataclasses import dataclass, field
from datetime import datetime, timezone
from functools import partial
from time import perf_counter
from typing import Any, Literal

from fastapi import WebSocket
import uvicorn

from wing.background import BackgroundScheduler
from wing.build_info import get_commit, resolve_version
from wing.common.logger import log, setup_logger
from wing.commands import register_prompt_commands
from wing.config import (
    AuthConfig,
    Config,
    ConfigProblem,
    GatewayConfig,
    ProblemKind,
    load_config,
)
from wing.config.boot import BootFailure, BootResult, boot_config
from wing.db import get_database
from wing.event import ErrorEvent, LLMCallFinishedEvent, WingEvent, wire_dump
from wing.event_bus import event_bus
from wing.request_context import get_request_context
from wing.runtime import WingRuntime, WriteEffectResult
from wing.system import ReloadResult, ReloadResultItem, record_step
from wing.telemetry.errors import record_error
from wing.telemetry.registry import registry

from .app import create_app
from .disk_watermark import SAMPLE_INTERVAL_SECONDS, DiskWatermark
from .fleet.supervisor import FleetSupervisor
from .frames import HARD_LIMIT_BYTES, Frame, build_frames
from .instance_lock import (
    EXIT_CODE_INSTANCE_LOCKED,
    GatewayInstanceLock,
    InstanceLockedError,
)
from .remote_tools import RemoteToolManager
from .setup_guard import SetupModeError
from .session_list import SessionListWatch

#: 默认监听地址 = 声明层 ``GatewayConfig.host`` / ``port`` 的默认值（不抄第二份字面量）。
#: 配置不可用时 cli 回落它——两边读同一份文件、同一个默认。
DEFAULT_HOST: str = GatewayConfig.model_fields["host"].default

DEFAULT_PORT: int = GatewayConfig.model_fields["port"].default

# 单帧写超时（秒）：向一个客户端的单次发送超过它即判为慢/死消费者并回收。
# 硬编码——对"单帧 ≤8 MiB 的内网投递"极其宽裕（正常是毫秒级），对"永远不读"
# 的客户端足够快。
WRITE_TIMEOUT_SECONDS = 60.0

# 即使 ASGI 写入立即返回，也让其它连接和 HTTP 请求得到调度机会。
EVENT_DRAIN_SLICE_SECONDS = 0.002

# 回收时关闭连接的上界（秒）：对手正是"不读的客户端"，回收路径自己不能挂住。
CLOSE_TIMEOUT_SECONDS = 5.0

# Account for escaping in chunk envelopes in addition to the 64 MiB reassembled payload.
MAX_PENDING_EVENT_BYTES = 128 * 1024 * 1024


_RecycleReason = Literal["backlog_exceeded", "write_timeout", "send_failed"]
_ws_clients_recycled = registry.counter(
    "wing_ws_clients_recycled_total", "Event WS connections recycled", ("reason",)
)
_ws_outbound_bytes = registry.counter(
    "wing_ws_outbound_bytes_total", "UTF-8 bytes sent by the event WS sender"
)
_ws_outbound_frames = registry.counter(
    "wing_ws_outbound_frames_total", "Frames sent by the event WS sender"
)
_ws_events_chunked = registry.counter(
    "wing_ws_events_chunked_total", "Event WS payloads split into multiple frames"
)
_ws_delivery = registry.histogram(
    "wing_ws_delivery_seconds",
    "Time from scheduling an event to sending all its frames",
)


def _event_frames(payload: str, of_type: str) -> list[Frame]:
    frames = build_frames(payload, of_type)
    if len(frames) > 1:
        _ws_events_chunked.inc()
    return frames


@dataclass(slots=True)
class _PendingEvent:
    frames: list[Frame]
    of_type: str
    size: int
    scheduled_at: float
    context: Context
    reply: asyncio.Future[None] | None = None


@dataclass(slots=True)
class _EventSender:
    queue: deque[_PendingEvent] = field(default_factory=deque)
    ready: asyncio.Event = field(default_factory=asyncio.Event)
    pending_replies: set[asyncio.Future[None]] = field(default_factory=set)
    task: asyncio.Task[None] | None = None
    active_context: Context | None = None
    pending_bytes: int = 0
    yield_at: float = 0.0
    recycling: bool = False


# 用量目录回填的周期（秒）：首轮在启动后第一个 tick，之后每天一次（差集语义，幂等）。
CATALOG_BACKFILL_INTERVAL_SECONDS = 86400.0

#: wing.db 空间回收的巡检周期与首轮延迟（秒）。
#: 每天一轮：门控（``RECLAIM_MIN_FREE_*``）只在真的攒出一大批空页时才命中，平时这
#: 个 job 的载荷只是三条只读 PRAGMA。首轮排在启动后 15 s——避开开机第一波（会话
#: 加载 / 列表订阅），那时 VACUUM 的秒级持锁最容易撞上正事。
DB_RECLAIM_INTERVAL_SECONDS = 86400.0
DB_RECLAIM_STARTUP_DELAY_SECONDS = 15.0


async def _reclaim_db() -> None:
    """``db-reclaim`` job 的载荷：整条回收路径（含懒打开）都在工作线程里跑。

    取库与 VACUUM 都放进 ``to_thread``：``BackgroundScheduler`` 是**单 asyncio task
    顺序驱动**，直接在循环线程上调它，连「库还没打开时的迁移重试」（最长 2 s 的
    ``time.sleep``）都会冻在循环上。首跑会懒打开库并按需建出 schema——一个从没写过
    一行数据的安装也会因此多出 ``core/wing.db``。

    **注意这不能免除持锁**：``reclaim_free_pages`` 全程在门面锁内（连接跨线程共享），
    VACUUM 持锁那几秒里事件循环线程上的 DB 访问（审计写入等）仍会等锁——见
    ``Database.reclaim_free_pages`` 的边界说明。这里是「别让循环陪着 VACUUM 干等」，
    不是「VACUUM 期间循环一定不卡」。
    """
    await asyncio.to_thread(lambda: get_database().reclaim_free_pages())


def _check_port_available(host: str, port: int) -> bool:
    """检查端口是否可用，不可用时返回 False。

    使用 connect 而非 bind 来检测——避免 TIME_WAIT 误报。
    """
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        try:
            s.settimeout(1)
            s.connect((host, port))
            return False
        except (OSError, socket.timeout):
            return True


#: setup mode 替身（``_SetupRuntime``）唯一放行的公开入口：保存事务本身。
#: 其余一切公开属性（含继承自 ``WingRuntime`` 的方法）都抛 ``SetupModeError``。
_SETUP_RUNTIME_ALLOWED: frozenset[str] = frozenset(
    {"apply_settings", "post_write_effect"}
)


class _SetupRuntime(WingRuntime):
    """setup mode 的 runtime 替身：**只服务保存事务**（见 :attr:`GatewayServer.runtime`）。

    为什么需要它：真 ``WingRuntime`` 在 setup mode 下构造不出来（``__init__`` 第一个动作
    就是 ``get_config()``），而 ``POST /api/settings/set`` **必须**能用——它是唯一的修复
    路径，且它的实现体是 ``WingRuntime.apply_settings``（唯一写盘路径）。这个替身因此
    不是「第二份事务」，而是**同一个事务 + 不同的第 ⑦ 步效应**
    （:meth:`WingRuntime.post_write_effect`）：正常模式热重载，这里转入正常模式。

    其余一切访问与「runtime 在 setup mode 不可用」同义：守门中间件是业务面的一道闸
    （白名单之外一律 503 ``setup_mode``），替身把**所有**非事务入口（含继承来的方法，
    如 ``list_models`` / ``list_sessions``）都翻成 :class:`SetupModeError`——两道闸
    覆盖同一批路径。
    """

    def __init__(self, server: GatewayServer) -> None:
        # 不调 super().__init__()：它读 config、建 SessionManager / reaper，setup mode 做不到。
        self._server = server

    async def post_write_effect(self) -> WriteEffectResult:
        """⑦：转入正常模式（而不是热重载）——``setup_mode_exited`` 因此为真。"""
        reload_result = self._server._enter_operational()
        if reload_result.ok:
            reload_result.add_config_warning(
                await self._server._apply_fleet_config(load_config())
            )
        return WriteEffectResult(
            reload=reload_result,
            setup_mode_exited=not self._server.in_setup_mode,
        )

    def __getattribute__(self, name: str) -> Any:
        """setup mode 下 **只有保存事务可达**（``__getattr__`` 只拦"基类没有"
        的属性，`list_models` 这类真实方法会绕过去、以 ``ValueError`` 露出）。

        这里用 ``__getattribute__`` 拦**所有**公开属性：白名单只有
        ``apply_settings`` / ``post_write_effect`` 两个入口，其余（含继承来的方法）
        一律 :class:`SetupModeError`。下划线开头的名字（``_server`` / 内省的 dunder）
        放行——它们不是业务入口，拦掉只会让 ``isinstance`` / ``repr`` / 调试工具出怪。
        """
        if not name.startswith("_") and name not in _SETUP_RUNTIME_ALLOWED:
            raise SetupModeError(
                object.__getattribute__(self, "_server").setup_problems
            )
        return object.__getattribute__(self, name)


class GatewayServer:
    """Gateway 服务器——生命周期管理器。

    持有 runtime、client 映射、FastAPI app。
    负责 start/stop 和 EventBus 事件路由。

    **setup mode**：配置不可用时降级启动——``runtime`` 是只服务保存事务的替身，
    守门中间件（``setup_guard.py``）只放行白名单（含设置端点与 ``/metrics``），
    其余 HTTP 请求返回 503 ``setup_mode``；
    保存出合法配置后由 ``_enter_operational()`` **就地**转入正常模式（不重启进程）。
    """

    def __init__(
        self,
        host: str = DEFAULT_HOST,
        port: int = DEFAULT_PORT,
        *,
        boot: BootResult | None = None,
        fleet: FleetSupervisor | None = None,
    ) -> None:
        """
        Args:
            boot: 已经做过的启动读取（``cli.py`` 传进来避免二次读盘，且
                ``boot_reason`` 与横幅口径一致）。``None`` ⇒ 自己 ``boot_config()``。
        """
        self.fleet = fleet if fleet is not None else FleetSupervisor()
        self.host = host
        self.port = port
        self._boot = boot if boot is not None else boot_config()
        # setup mode 的替身：``runtime`` 因此恒非 Optional——配置不可用不是
        # 「有时没有 runtime」，而是「除修复路径外一律 503」（守门 + 替身共同保证）。
        self._runtime: WingRuntime = _SetupRuntime(self)
        self._in_setup_mode = True
        self._client_to_ws: dict[str, WebSocket] = {}
        self._ws_to_client: dict[WebSocket, str] = {}
        self._event_senders: dict[WebSocket, _EventSender] = {}
        self._remote_tools = RemoteToolManager()
        self.session_list = SessionListWatch(
            lambda session_id: self.runtime.read_list_session(session_id),
            self._send_session_list_frame,
        )
        # 后台周期任务宿主（job：空闲会话逐出 + 过期会话自动归档）。interval 在
        # **进入正常模式**时读取一次——config 热重载不改变已注册 job 的间隔；
        # 阈值（TTL / idle_days）每个 sweep 都从当前 config 读，热重载即时生效。
        # setup mode 下没有 reaper 可 attach，job 也不注册。
        self._background = BackgroundScheduler()
        self._background_requested = False
        self._started_at = datetime.now(timezone.utc)
        # 磁盘水位状态机：挂在进程上（**不**随 `_enter_operational` / 配置热重载重建），
        # 否则一次 `wing reload` 会把 warn 状态清成 ok，一分钟后重复发一遍。
        self._disk_watermark = DiskWatermark()
        if self._boot.ok:
            result = self._enter_operational(config=self._boot.config)
            if not result.ok:
                # 启动路径**必须消费**这个结果——否则「文件合法但运行时装不上」
                # 会静默降级：boot_reason=None、problems 为空、503 说「共 0 条问题」，
                # 而 status.valid=true（预检把用户送进正常启动链再吃一串 503）。
                self._record_startup_failure(result)
        self._app = create_app(self)

    # ============================================================
    # 运行模式
    # ============================================================

    @property
    def runtime(self) -> WingRuntime:
        """当前 runtime（**非 Optional**：配置不可用不是「有时没有 runtime」）。

        正常模式：真 ``WingRuntime``。setup mode：:class:`_SetupRuntime` 替身——
        只有保存事务（``apply_settings``）可达，其余一切访问抛 ``SetupModeError``
        （守门中间件保证那些路径不可达，类型检查也看不到 Optional）。
        """
        return self._runtime

    @runtime.setter
    def runtime(self, value: WingRuntime) -> None:
        """注入接缝：既有测试用 ``server.runtime = mock`` 换掉真实例（行为不变）。

        不翻转模式标志——替身与 :attr:`in_setup_mode` 的一致性由
        :meth:`_enter_operational` 的尾部原子翻转保证。
        """
        self._runtime = value

    @property
    def in_setup_mode(self) -> bool:
        """是否处于 setup mode：HTTP 仅放行 ``setup_guard.py`` 的白名单（含 ``/metrics``）。"""
        return self._in_setup_mode

    @property
    def setup_problems(self) -> list[ConfigProblem]:
        """启动时配置失败的原因（``boot_config()`` 的产物；setup mode 下即 503 的文案素材）。

        是**启动时的快照**，不每次读盘：「现在文件里还有什么问题」由
        ``GET /api/settings/status`` 现读现报——两者职责不同。
        """
        return list(self._boot.problems)

    @property
    def boot_reason(self) -> BootFailure | None:
        """``boot_config()`` 的结局分类（``ok=True`` 时为 ``None``）。"""
        return self._boot.reason

    def _enter_operational(self, config: Config | None = None) -> ReloadResult:
        """把网关推进正常模式（六步，**幂等**）：① 配置 ② 日志级别 ③ prompt commands
        ④ 建 runtime ⑤ 逐出 job + 后台任务 ⑥ auth 锁死警告。

        任一步失败 ⇒ **停在 setup mode**（``_runtime`` 与 ``_in_setup_mode`` 都不翻转），
        返回 ``ReloadResult(ok=False, items=[…])`` 如实报明细；文件**不回滚**——它是
        合法配置（保存事务已校验过），下次保存或重启再试。

        Args:
            config: 已校验的配置。``None`` ⇒ ``load_config(reload=True)`` 现读磁盘
                （保存事务刚写完盘，此处必然成功）。
        """
        if not self._in_setup_mode:
            return ReloadResult(ok=True, items=[])  # 幂等：已在正常模式

        items: list[ReloadResultItem] = []

        # ① 配置（boot 成功时由调用方给，避免重复读盘）。
        try:
            if config is None:
                config = load_config(reload=True)
        except Exception as e:
            items.append(ReloadResultItem(name="config.yaml", ok=False, detail=str(e)))
            log.error(f"setup mode: cannot enter operational mode — {e}")
            return ReloadResult(ok=False, items=items)
        items.append(ReloadResultItem(name="config.yaml", ok=True))

        # ② 日志级别（config 已进单例；此后所有日志按新级别走）。
        # context= 必须重传：setup_logger 会 handlers.clear() 后重挂，不传就等于
        # 把 #179 的 session / request 关联段抹掉（cli.py 的正常启动路径同样传它）。
        def _apply_log_level() -> None:
            setup_logger(level=config.log.level, context=get_request_context)

        if not record_step(items, "log level", _apply_log_level):
            return ReloadResult(ok=False, items=items)

        # ③ prompt 命令（配置里的 commands.paths）。
        def _apply_prompt_commands() -> None:
            register_prompt_commands(config.commands.paths)

        if not record_step(items, "prompt commands", _apply_prompt_commands):
            return ReloadResult(ok=False, items=items)

        # ④ runtime（hooks 随之加载；providers 池按需懒建）。
        try:
            runtime = WingRuntime(
                list_observer=self.session_list,
                on_config_reload=self._apply_fleet_config,
            )
        except Exception as e:
            items.append(ReloadResultItem(name="runtime", ok=False, detail=str(e)))
            log.error(f"setup mode: cannot enter operational mode — {e}")
            return ReloadResult(ok=False, items=items)
        items.append(ReloadResultItem(name="runtime", ok=True))

        # ⑤ 逐出 job + 归档 job + 后台任务（lifespan 的 startup 已跑过时补启；幂等）。
        # 这里必须直调 runtime.wake.start()，不能写 self._start_wake()：后者在
        # setup mode 下**早返回**，而模式标志要到本函数尾部才翻转。
        def _start_background_jobs() -> None:
            self._install_eviction_job(config, runtime)
            self._install_archive_job(config, runtime)
            self._install_catalog_job(runtime)
            self._install_db_reclaim_job()
            self._install_disk_job()
            if self._background_requested:
                runtime.reaper.attach()
                self._background.start()
                runtime.wake.start()

        if not record_step(items, "background jobs", _start_background_jobs):
            return ReloadResult(ok=False, items=items)

        # ⑥ auth 锁死警告（读**新**配置——auth_config 在 setup mode 下是安全默认值）。
        detail = self._warn_auth_lockout(config.gateway.auth)
        items.append(ReloadResultItem(name="auth", ok=True, detail=detail))

        # 全部成功：同一个同步块里原子翻转（请求处理之间看不到中间态）。
        self._runtime = runtime
        self._in_setup_mode = False
        log.info(
            "setup mode exited: gateway is operational (config reloaded from disk)"
        )
        return ReloadResult(ok=True, items=items)

    def _record_startup_failure(self, result: ReloadResult) -> None:
        """启动路径转入正常模式失败：**不静默降级**。

        做两件事：① ERROR 日志（含逐项明细）；② 把失败写成一条 ``path=None`` 的
        boot 级 problem——于是 ``boot_reason`` 非 None、``setup_problems`` 非空、
        503 detail 不再说「共 0 条问题」，而 ``status.valid`` 因
        ``valid == (not in_setup_mode and 无 problem)`` 一致地为 ``false``。
        """
        detail = "; ".join(
            f"{item.name}: {item.detail or 'failed'}"
            for item in result.items
            if not item.ok
        )
        log.error(f"setup mode: cannot enter operational mode at startup — {detail}")
        self._boot = BootResult(
            ok=False,
            config=None,
            problems=[
                ConfigProblem(
                    path=None,
                    kind=ProblemKind.INVALID_VALUE,
                    message=f"配置合法但运行时装配失败：{detail}",
                    hint="检查运行环境（日志目录写权限 / hooks / store 路径）后重启；"
                    "配置文件本身没有内容问题",
                )
            ],
            reason=BootFailure.INVALID,
            path=self._boot.path,
            endpoint=self._boot.endpoint,
        )

    def _install_eviction_job(self, config: Config, runtime: WingRuntime) -> None:
        """注册空闲会话逐出 job（幂等：重复调用不会留下两个 job）。

        先摘除同名 job 再注册：转入失败后的重试会拿到一个**新的** runtime
        （同一份配置、新的 SessionManager），旧 job 若留着会把逐出器绑在旧
        manager 上——remove + add 是这里的 replace 语义（名字相同，
        ``jobs`` 里始终只有一个）。
        """
        self._background.remove_job("session-eviction")
        self._background.add_job(
            "session-eviction",
            config.sessions.eviction.sweep_interval_seconds,
            runtime.reap_idle_sessions,
        )

    def _install_archive_job(self, config: Config, runtime: WingRuntime) -> None:
        """注册自动归档 job（幂等：同上，remove + add 即 replace）。

        首轮扫描延迟 ``sessions.archive.startup_delay_seconds``（"启动过一会先
        扫一轮"），之后按 ``sweep_interval_seconds`` 周期运行；阈值每个 sweep
        现读配置（热重载即时生效）。
        """
        self._background.remove_job("session-archive")
        self._background.add_job(
            "session-archive",
            config.sessions.archive.sweep_interval_seconds,
            runtime.archive_stale_sessions,
            initial_delay_seconds=config.sessions.archive.startup_delay_seconds,
        )

    def _install_catalog_job(self, runtime: WingRuntime) -> None:
        """注册用量目录的回填 job（幂等：remove + add 即 replace）。

        首轮在启动后第一个 tick 跑（``initial_delay_seconds=0``，不阻塞启动），此后
        每天一轮：回填是差集语义（只补「磁盘上有、目录里没有」的会话），周期跑等同
        一次自愈——运行期被拷进来的会话目录也能进目录。文件 I/O 在 ``to_thread``
        里做，不占事件循环。
        """
        self._background.remove_job("session-catalog")
        self._background.add_job(
            "session-catalog",
            CATALOG_BACKFILL_INTERVAL_SECONDS,
            runtime.backfill_session_catalog,
            initial_delay_seconds=0,
        )

    def _install_db_reclaim_job(self) -> None:
        """注册 wing.db 空间回收 job（幂等：remove + add 即 replace）。

        每天一轮、启动后 15 s 首跑；命中门控才真的 VACUUM（平时只是三条只读 PRAGMA）。
        载荷是 :func:`_reclaim_db`——回收同步阻塞，必须在 ``to_thread`` 里跑（见那里的
        说明：它保证的不是「循环不卡」，而是「循环不必陪着 VACUUM 干等」）。
        """
        self._background.remove_job("db-reclaim")
        self._background.add_job(
            "db-reclaim",
            DB_RECLAIM_INTERVAL_SECONDS,
            _reclaim_db,
            initial_delay_seconds=DB_RECLAIM_STARTUP_DELAY_SECONDS,
        )

    def _install_disk_job(self) -> None:
        """注册磁盘水位心跳（幂等：remove + add 即 replace，状态留在 ``self._disk_watermark`` 上）。

        每分钟一轮、启动后第一个 tick 就跑（``initial_delay_seconds=0``）：开机时
        盘已经满了也要说；之后只在**状态翻转**时发一条 notice（滞回挡住抖动）。

        载荷是**事件循环线程上**的一次 ``statvfs``（本机实测 0.64 µs）加一次比例比较
        ——与 ``/metrics`` 的 ``wing_home_disk_free_bytes`` 同一口径、同一线程
        （``metrics.render()`` 也是同步读它；Prometheus 15 s 一采，比这里密 4 倍）。
        所以这里不套 ``asyncio.to_thread``：多一次线程跳的成本高于 statvfs 本身。
        """
        self._background.remove_job("disk-watermark")
        self._background.add_job(
            "disk-watermark",
            SAMPLE_INTERVAL_SECONDS,
            self._disk_watermark.sample_and_announce,
            initial_delay_seconds=0,
        )

    @property
    def started_at(self) -> datetime:
        return self._started_at

    def backlog_stats(self) -> tuple[int, int]:
        """Return total and largest per-client pending event bytes."""
        total = largest = 0
        for sender in self._event_senders.values():
            pending = sender.pending_bytes
            total += pending
            largest = max(largest, pending)
        return total, largest

    @property
    def uptime(self) -> int:
        """Gateway 运行时长（秒）。"""
        return int((datetime.now(timezone.utc) - self._started_at).total_seconds())

    @property
    def auth_config(self) -> AuthConfig:
        """当前鉴权配置（每次读取最新单例，热重载后立即生效）。

        setup mode：配置读不出来 ⇒ 返回安全默认值（auth 关闭、无 key）。真正的
        来源策略不在这里——守门中间件与 ``AuthMiddleware`` 的 loopback-only 才是
        （见 ``auth.py`` 的 loopback-only 判定）；这里只保证「任何时序下读 auth 配置都不炸」。
        """
        if self._in_setup_mode:
            return AuthConfig()
        return load_config().gateway.auth

    @property
    def cors_origins(self) -> list[str]:
        """CORS 额外允许的 origins（``gateway.cors.origins``）。

        **app 装配时读一次**（CORS 中间件在进程启动时装配）——改配置要重启网关；
        setup mode 下配置不可信，返回空列表（只保留 loopback 默认放通）。
        """
        if self._in_setup_mode:
            return []
        return list(load_config().gateway.cors.origins)

    def _warn_auth_lockout(self, auth: AuthConfig | None = None) -> str | None:
        """检查 auth 配置，空 keys 锁死时发出警告；返回告警文案（未锁死 = ``None``）。

        ``auth`` 给定时用它——``_enter_operational()`` 的 ⑥ 要读**新**配置，而
        ``auth_config`` 在 setup mode 下返回的是安全默认值。
        """
        auth = auth if auth is not None else self.auth_config
        if auth.enabled and not auth.keys:
            message = (
                "gateway.auth.enabled=true but keys list is empty — "
                "ALL requests (including /api/system/reload) will be "
                "rejected with 401. Edit config.yaml and restart to fix."
            )
            log.warning(message)
            return message
        return None

    @property
    def clients(self) -> dict[str, WebSocket]:
        """client_id → WebSocket 映射，供 routes 访问。"""
        return self._client_to_ws

    @property
    def ws_to_clients(self) -> dict[WebSocket, str]:
        """WebSocket → client_id 映射，供 routes 访问。"""
        return self._ws_to_client

    @property
    def remote_tools(self) -> RemoteToolManager:
        """远程工具管理器，供 routes（ws / tools）访问。"""
        return self._remote_tools

    async def start_fleet(self) -> None:
        await self.fleet.start(None if self.in_setup_mode else load_config().fleet)

    async def _apply_fleet_config(self, config: Config) -> str | None:
        try:
            await self.fleet.reconcile(config.fleet)
        except Exception as exc:
            warning = f"Fleet reconciliation failed: {exc or type(exc).__name__}"
            log.exception(warning)
            return warning
        return None

    async def refresh_fleet(self) -> None:
        if not self.in_setup_mode:
            await self.fleet.refresh(load_config().fleet)

    def start_background(self) -> None:
        """启动后台周期任务（gateway lifespan startup 调用）。

        setup mode：此刻没有 reaper 可 attach —— 记下「lifespan 已跑过」的意图，
        转入正常模式时在 ``_enter_operational()`` 的 ⑤ 补上（幂等）。
        """
        self._background_requested = True
        if self._in_setup_mode:
            return
        self.runtime.reaper.attach()
        self._background.start()
        self._start_wake()

    async def stop_background(self) -> None:
        """停止后台周期任务（gateway lifespan shutdown 调用）；setup mode 下无 reaper 可 detach。"""
        await self._stop_wake()
        await self._background.stop()
        if not self._in_setup_mode:
            self.runtime.reaper.detach()

    def _start_wake(self) -> None:
        """启动唤醒调度循环（幂等；生命周期与 ``BackgroundScheduler`` 同层）。

        设置项在 ``WingRuntime.__init__`` 里已 ``install()``（订阅 EventBus），这里只起
        调度 task（构造期没有运行中的事件循环）。
        """
        if self._in_setup_mode:
            return
        self.runtime.wake.start()

    async def _stop_wake(self) -> None:
        if self._in_setup_mode:
            return
        await self.runtime.wake.stop()

    def start(self) -> None:
        """启动服务器（阻塞）。

        起服务前先取 ``<wing_home>/gateway.lock`` 的排他锁：**一个 WING_HOME 一个
        网关**。端口探针管不住这件事——uvicorn 优雅关闭先关监听套接字、再等回合
        收尾，那段时间端口自由而进程还活着；第二个实例此刻起来就是同一个
        ``history.jsonl`` 两个 writer（见 ``instance_lock.py``）。
        """
        lock = GatewayInstanceLock()
        try:
            lock.acquire(self._lock_holder_meta())
        except InstanceLockedError as exc:
            print(f"❌ {exc}")
            sys.exit(EXIT_CODE_INSTANCE_LOCKED)

        try:
            if not _check_port_available(self.host, self.port):
                print(f"❌ 端口 {self.port} 已被占用，请指定其他端口或释放占用。")
                sys.exit(1)

            self._warn_auth_lockout()

            event_bus.subscribe(self._on_event)

            print(
                f"🚀 Gateway 启动于 {self.host}:{self.port} "
                f"(commit {get_commit() or 'unknown'})"
            )
            uvicorn.run(
                self._app,
                host=self.host,
                port=self.port,
                log_config=None,
            )
        finally:
            lock.release()

    def _lock_holder_meta(self) -> dict[str, object]:
        """写进锁文件的占位者身份（被锁拦住的人读的就是它）。

        ``version`` 与 ``/api/health`` 同一份口径（``build_info.resolve_version``）。
        """
        return {
            "pid": os.getpid(),
            "host": self.host,
            "port": self.port,
            "version": resolve_version(),
            "commit": get_commit(),
            "started_at": datetime.now(timezone.utc).isoformat(),
        }

    def _on_event(self, event: WingEvent) -> None:
        """EventBus subscriber callback：根据 EventTarget 路由事件到 ws。

        tool_runtime（纯工具执行远端）不接收广播或定向事件。
        每个事件经 `wire_dump` 序列化一次，切分后按发射顺序放入各连接的队列。
        """
        if isinstance(event, LLMCallFinishedEvent):
            return
        target = event.target
        if target is None or (target.scope == "client" and not target.client_ids):
            return

        payload = json.dumps(wire_dump(event))
        frames = _event_frames(payload, event.type)

        if target.scope == "global":
            for cid, ws in list(self._client_to_ws.items()):
                if not self._receives_events(cid):
                    continue
                self._schedule_send(ws, frames, event.type)

        elif target.scope == "client":
            for cid in target.client_ids:
                ws = self._client_to_ws.get(cid)
                if ws is not None and self._receives_events(cid):
                    self._schedule_send(ws, frames, event.type)

    def _send_session_list_frame(self, ws: WebSocket, kind: str, payload: str) -> bool:
        return self._schedule_send(ws, _event_frames(payload, kind), kind)

    async def send_ws_error(self, ws: WebSocket, event: ErrorEvent) -> None:
        """Serialize a request error with events already queued on the connection."""
        reply = asyncio.get_running_loop().create_future()
        frames = _event_frames(json.dumps(wire_dump(event)), event.type)
        if self._schedule_send(ws, frames, event.type, reply=reply):
            await reply
        else:
            log.debug(
                f"Request error could not be queued for {self._ws_to_client.get(ws)}"
            )

    def _schedule_send(
        self,
        ws: WebSocket,
        frames: list[Frame],
        of_type: str,
        *,
        reply: asyncio.Future[None] | None = None,
    ) -> bool:
        """入队一个已序列化的事件，分片共享同一个队列条目。"""
        try:
            loop = asyncio.get_running_loop()
        except RuntimeError:
            return False
        if ws not in self._ws_to_client:
            return False
        sender = self._event_senders.get(ws)
        if sender is None:
            sender = self._event_senders[ws] = _EventSender()
        if sender.recycling or (sender.task is not None and sender.task.done()):
            return False
        size = frames[0].size if len(frames) == 1 else sum(f.size for f in frames)
        if sender.pending_bytes + size > MAX_PENDING_EVENT_BYTES:
            sender.recycling = True
            loop.create_task(
                self._recycle_client(
                    ws, "backlog_exceeded", detail="event backlog exceeds byte limit"
                )
            )
            return False
        sender.pending_bytes += size
        if reply is not None:
            sender.pending_replies.add(reply)
        sender.queue.append(
            _PendingEvent(frames, of_type, size, perf_counter(), copy_context(), reply)
        )
        if len(sender.queue) == 1:
            sender.ready.set()
        if sender.task is None:
            # A writer serves multiple requests over the lifetime of the connection.
            task = loop.create_task(self._drain_events(ws, sender), context=Context())
            sender.task = task
            task.add_done_callback(
                partial(self._event_writer_done, ws, sender), context=Context()
            )
        return True

    async def _drain_events(self, ws: WebSocket, sender: _EventSender) -> None:
        while not sender.recycling:
            if not sender.queue:
                sender.ready.clear()
                await sender.ready.wait()
            sender.yield_at = perf_counter() + EVENT_DRAIN_SLICE_SECONDS
            while sender.queue and not sender.recycling:
                item = sender.queue.popleft()
                sender.active_context = item.context
                try:
                    complete = await self._send_frames(ws, sender, item)
                    finished_at = perf_counter()
                    if complete:
                        _ws_delivery.observe(finished_at - item.scheduled_at)
                finally:
                    if not sender.recycling:
                        sender.pending_bytes -= item.size
                    if item.reply is not None:
                        sender.pending_replies.discard(item.reply)
                        if not item.reply.done():
                            item.reply.set_result(None)
                    # Release the last event's frames before waiting for work.
                    del item
                sender.active_context = None
                if sender.queue and finished_at >= sender.yield_at:
                    await asyncio.sleep(0)
                    sender.yield_at = perf_counter() + EVENT_DRAIN_SLICE_SECONDS

    def _event_writer_done(
        self, ws: WebSocket, sender: _EventSender, task: asyncio.Task[None]
    ) -> None:
        error = None if task.cancelled() else task.exception()
        if (
            sender.recycling
            or self._event_senders.get(ws) is not sender
            or sender.task is not task
        ):
            return
        # The callback runs even when cancellation precedes the coroutine's first turn.
        sender.recycling = True
        detail = (
            "event writer cancelled" if task.cancelled() else "event writer stopped"
        )
        if error is not None:
            detail = f"{detail}: {error}"
        (sender.active_context or Context()).run(
            log.error, f"Client {self._ws_to_client.get(ws)}: {detail}", exc_info=error
        )
        asyncio.create_task(self._recycle_client(ws, "send_failed", detail=detail))

    def _receives_events(self, client_id: str) -> bool:
        """client 是否接收事件。tool_runtime（attached 且 receives_events=False）
        被跳过；纯前端（未 attach）默认接收。"""
        return not (
            self._remote_tools.is_attached(client_id)
            and not self._remote_tools.receives_events(client_id)
        )

    async def drop_client(self, ws: WebSocket, *, reason: str) -> str | None:
        """回收一个客户端连接——**唯一的清理入口**，幂等。

        两条路径共用：`handle_ws` 的正常断连收尾（客户端已经走了，不需要
        再关连接）与慢消费者回收（写超时/写失败，调用方随后主动关连接）。
        两份平行实现必然漂移——`fail_client` 的 KV cache 保护、路由表清理
        这些不变量只能有一个家。

        `ws_to_clients.pop` 只返回一次身份，关连接、注销工具和日志因此只执行一次。

        返回 client_id（首次回收）；已被回收 / 从未登记返回 None。
        """
        client_id = self._ws_to_client.pop(ws, None)
        if client_id is None:
            return None
        self._client_to_ws.pop(client_id, None)
        sender = self._event_senders.pop(ws, None)
        if sender is not None:
            sender.recycling = True
            sender.queue.clear()
            for reply in sender.pending_replies:
                if not reply.done():
                    reply.set_result(None)
            sender.pending_replies.clear()
            sender.active_context = None
            sender.pending_bytes = 0
            task, sender.task = sender.task, None
            if task is not None and task is not asyncio.current_task():
                task.cancel()
        self.session_list.detach(ws)
        event_bus.route_detach_client(client_id)
        if self._remote_tools.is_attached(client_id):
            # 在途调用立即失败 + 注销远程工具（敏锐检测断连）
            self._remote_tools.fail_client(client_id, reason)
        log.info(f"Client disconnected: {client_id} ({reason})")
        return client_id

    async def _recycle_client(
        self, ws: WebSocket, reason: _RecycleReason, *, detail: str
    ) -> None:
        """回收慢/死消费者：先注销（投递立即停止），再尽力关闭连接。"""
        client_id = await self.drop_client(ws, reason=detail)
        if client_id is None:
            return
        _ws_clients_recycled.inc(reason=reason)
        try:
            await asyncio.wait_for(
                ws.close(code=1013, reason="slow consumer"),
                timeout=CLOSE_TIMEOUT_SECONDS,
            )
        except Exception as e:
            # 关闭失败无需补救：路由与投递列表已经清干净，连接由 ASGI 层收尸。
            # 回收路径绝不能因为对端不读而挂住。
            log.debug(f"Failed to close recycled client {client_id}: {e}")

    async def _send_frames(
        self, ws: WebSocket, sender: _EventSender, item: _PendingEvent
    ) -> bool:
        """同一个 task 按序发送事件的全部帧，返回是否完整写出。

        硬上限（16 MiB，= 客户端单帧上限）是最终契约：异常超限帧在这里丢弃，
        每帧计一次 ``wing_errors_total{component="ws",kind="frame_oversized"}``。
        同一事件的剩余帧照常发送。切分正常时每帧 ≤ 软上限。

        客户端被回收后（写超时 / 写失败）立即停止剩余帧——不产生二次回收、
        不产生重复失败日志。
        """
        complete = True
        for index, frame in enumerate(item.frames):
            if index and perf_counter() >= sender.yield_at:
                await asyncio.sleep(0)
                sender.yield_at = perf_counter() + EVENT_DRAIN_SLICE_SECONDS
            if sender.recycling:
                return False
            if frame.size > HARD_LIMIT_BYTES:
                client_id = self._ws_to_client.get(ws, "unknown")
                complete = False
                record_error("ws", "frame_oversized")
                item.context.run(
                    log.warning,
                    f"Dropping oversized frame for client {client_id}: "
                    f"type={item.of_type} size={frame.size} > {HARD_LIMIT_BYTES}",
                )
                continue
            if not await self._send_text(ws, frame, item.context):
                return False
        return complete

    async def _send_text(
        self, ws: WebSocket, frame: Frame, context: Context | None = None
    ) -> bool:
        """写出单帧并统计 UTF-8 字节。写超时或失败时回收连接。"""
        try:
            async with asyncio.timeout(WRITE_TIMEOUT_SECONDS):
                await ws.send_text(frame.text)
        except TimeoutError:
            (context or copy_context()).run(
                log.error,
                f"Dropping slow client {self._ws_to_client.get(ws)}: "
                f"send blocked for >{WRITE_TIMEOUT_SECONDS:.0f}s",
            )
            await self._recycle_client(
                ws,
                "write_timeout",
                detail=f"write timeout after {WRITE_TIMEOUT_SECONDS:.0f}s",
            )
            return False
        except Exception as e:
            (context or copy_context()).run(
                log.error, f"Failed to send to client {self._ws_to_client.get(ws)}: {e}"
            )
            await self._recycle_client(ws, "send_failed", detail=f"send failed: {e}")
            return False
        _ws_outbound_bytes.inc(frame.size)
        _ws_outbound_frames.inc()
        return True
