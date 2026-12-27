# wing/runtime.py
"""
wing/runtime.py — WingRuntime：service 层协调者

组合 SessionManager + EventBus，提供统一入站入口。**协调者，不是实现者**：把用户请求路由到正确的
组件并管理事件发射，具体业务逻辑归 Session / ContextManager 等组件自己实现。

设计约束：
  - post() 是唯一入站入口，统一管理 RequestContext
  - 订阅管理封装路由注册 + SyncSession 推送
  - 所有事件通过 _emit_session_event() 发射，保证 scope="session"
  - 异常层次：LookupError（not found）/ ValueError（bad input）/ RuntimeError（bad state），
    route 按类型映射 HTTP status；SessionArchivedError（找不到但落在归档区）**不是**
    LookupError——它是可行动的存在性结论，gateway 单独映射 404 + error="session_archived"
"""

from __future__ import annotations

from dataclasses import dataclass, field
import asyncio
import uuid

from wing.agent import SessionBusyError
from wing.agent.event_sink import emit_best_effort
from wing.aside import AsideResult, btw_spec
from wing.audit import audit_recorder
from wing.event import (
    BUSY_STATES,
    BranchTargetInfo,
    BranchTargetsEvent,
    CompactDoneEvent,
    ContextStatsEvent,
    EventTarget,
    InterruptedEvent,
    SessionInfo,
    SessionInitEvent,
    SessionStateChangedEvent,
    SettingsChangedEvent,
    StreamCursor,
    WingEvent,
)
from wing.common.fs import atomic_write_bytes, atomic_write_text
from wing.common.logger import log
from wing.common.utils import InvalidInputError, validate_request_id
from wing.context import CacheLedger, empty_report
from wing.metrics import ensure_usage_rollup as build_usage_rollup
from wing.metrics import usage_report as build_usage_report
from wing.event_bus import event_bus, normalize_event_kinds
from wing.event_stream import EventStreamRegistry
from wing.config import (
    Config,
    ConfigProblem,
    ModelGroup,
    build_catalog,
    get_config,
    get_config_path,
    get_wing_home,
)
from wing.config.document import (
    ConfigDocumentError,
    ConfigFingerprint,
    PositionalSecret,
    SparseDocument,
    changed_paths,
    prepare_settings_yaml,
    problems_of,
    read_document,
    resolve_secrets,
    restart_required_paths,
)
from wing.hooks import load_hooks
from wing.memory.service import MemoryService
from wing.memory.sqlite import SQLiteKernel
from wing.memory.trace import TraceIndexer
from wing.request_context import (
    get_request_context,
    reset_request_context,
    set_request_context,
)
from collections.abc import Callable, Collection, Iterable, Mapping, Sequence
from typing import TYPE_CHECKING, Any
from wing.schema import MediaRef, MessageSender
from wing.session import (
    Session,
    SessionArchiver,
    SessionManager,
    SessionReaper,
    TagMutation,
)
from wing.system import ConfigReloadHook, ReloadResult, reload_system as _reload_system
from wing.wake import WakeService
from wing.store import (
    ArchivedSession,
    FileRef,
    FileSessionStore,
    MemorySessionStore,
    SessionStore,
)

if TYPE_CHECKING:
    from wing.session import AgentConfiguration, AgentOverride, AgentTemplateManager
    from wing.session.manager import LiveSessionState, SessionListObserver


# ============================================================
# Setting API —— 保存事务的数据形状（L4：编排结果，不是 wire 模型）
# ============================================================


UNPARSEABLE_CONFIG_WARNING = "原配置文件无法解析，其中的密钥无法保留，请重新填写"
"""当前 ``config.yaml`` 读不出文档时的回执警告。

语法错意味着我们不知道文件里原本有什么：旧密钥无从回填（``null`` 不再等于「保留」），
未知键也无从保留。回执必须**显式**说明这一点——用户按面板提示重填密钥，而不是
在保存后静默失去一个 provider 的凭据。
"""

DROPPED_SECRET_WARNING = "无法确定 {path} 属于哪一项（列表结构变化且无法按身份配对），已移除该密钥，请重新填写"
"""密文哨兵因无法安全配对而被丢弃时的回执警告。

比错配轻、比静默重：**宁可不猜**——列表删 / 移 / 前插后配不上的密钥一律移除
（必填字段随之成为 problem，保存被拦住），并在回执里点名路径 + 要求重填；
绝不把 A 的密钥按旧下标写给 B。逐条（一条路径一条）与面板 / CLI 的逐条渲染对齐。
"""

POSITIONAL_SECRET_WARNING = (
    "{path} 按位置保留了磁盘上的值（{reason}）——若这是重命名，无需处理；"
    "若是替换成了新的项，请重新填写该密钥"
)
"""密文哨兵因 (b) 等长下标回落而被**按位置保留**时的回执警告。

consumed 守卫关掉的是「新项抢别人的槽位」那一类；**整表替换**与「全改名」在文档里
结构不可区分，守卫关不掉——既然关不掉，就**不许静默**。三要素：路径 + 两种读法
（重命名 / 替换成新的）+ 怎么办。
"""

POSITIONAL_REASON_NO_IDENTITY = "该列表没有身份字段"
"""警告的（原因）子句：列表没声明 ``identity_field``（只可能按位置配对）。"""

POSITIONAL_REASON_MISSING_IDENTITY = "该项没有 {field}"
"""警告的（原因）子句：项的身份值缺席 / 不是非空字符串。"""

POSITIONAL_REASON_MISMATCH = "该项的 {field} 与磁盘上的项不一致"
"""警告的（原因）子句：项有身份值，但在磁盘上查不到（重命名 / 替换的形态）。"""


def positional_secret_warning(secret: PositionalSecret) -> str:
    """(b) 保留的警告文案：路径 + 两种读法 + 怎么办（三样缺一不可）。

    原因子句按可用身份分三种：没有身份字段 / 该项没有身份值 / 身份值与磁盘上的项不一致。
    """
    if secret.identity_field is None:
        reason = POSITIONAL_REASON_NO_IDENTITY
    elif secret.identity_value is None:
        reason = POSITIONAL_REASON_MISSING_IDENTITY.format(field=secret.identity_field)
    else:
        reason = POSITIONAL_REASON_MISMATCH.format(field=secret.identity_field)
    return POSITIONAL_SECRET_WARNING.format(path=secret.path, reason=reason)


class SettingsConflictError(RuntimeError):
    """保存的基线指纹与磁盘现状不符（乐观并发冲突）。路由据此回 409。

    携带磁盘当前指纹：客户端拿不到它就得先 GET 一次才能重试；409 的 detail 直接带上，
    重试路径缩短一步。
    """

    def __init__(self, fingerprint: str) -> None:
        super().__init__(
            f"config.yaml changed on disk (current fingerprint: {fingerprint})"
        )
        self.fingerprint = fingerprint


@dataclass
class SettingsApplyResult:
    """``apply_settings`` 的回执（领域形状；wire 投影见 ``gateway/projection.py``）。

    ``ok=False`` 时 ``fingerprint`` 是**磁盘当前指纹**（文件一个字节都没写）；
    ``setup_mode_exited`` 为真 ⟺ 这次保存把网关从 setup mode 推进了正常模式
    （正常模式下恒 ``False``）。
    """

    ok: bool
    fingerprint: str
    problems: list[ConfigProblem] = field(default_factory=list)
    changed: list[str] = field(default_factory=list)
    restart_required: list[str] = field(default_factory=list)
    reload: ReloadResult | None = None
    setup_mode_exited: bool = False
    backup_path: str | None = None
    warnings: list[str] = field(default_factory=list)
    """非致命的告知：如「原配置文件无法解析，其中的密钥无法保留」、
    「密钥被丢弃」/「密钥按位置保留」。
    与 ``problems`` 的区别：problems 让保存失败（``ok=False``），warnings 只是提醒。"""


@dataclass
class WriteEffectResult:
    """保存事务第 ⑦ 步（「生效」）的产物。

    ``reload`` 是逐项结果：

    - 正常模式 = 热重载六项（``reload_system``：config.yaml / hooks / prompt commands /
      provider / skills & rules / log level）；
    - setup mode = 转入正常模式的六步（``GatewayServer._enter_operational``：
      config.yaml / log level / prompt commands / runtime / background jobs / auth）。

    两条路径永不混用（前者是「已经在跑，换一份配置」，后者是「从无到有」），
    回执形状相同（``ReloadResponse``）。
    """

    reload: ReloadResult
    setup_mode_exited: bool = False


# ============================================================
# Wake ports —— 唤醒服务（L3）需要的会话能力，由本层（L4）注入
# ============================================================


class _RuntimeWakePorts:
    """``wing.wake.ports.WakePorts`` 的实现体：将唤醒所需能力接到本 runtime。

    ``wake`` 是 L3、不得 import ``runtime``，所以投递能力只能由组合根注入（与远程工具的
    「注入 dispatch 闭包」同款）；这里是唯一的接线处——换投递语义只改这一个类。
    """

    def __init__(self, runtime: WingRuntime) -> None:
        self._runtime = runtime

    def session_exists(self, session_id: str) -> bool:
        return self._runtime.session_exists(session_id)

    def is_archived(self, session_id: str) -> bool:
        return self._runtime.is_archived(session_id)

    def session_will_run_again(self, session_id: str) -> bool:
        # 未加载 = 不会再动（逐出 / 从未水合，与 `GET /api/session/list` 的状态列同源）。
        # 排队输入必须单独看：消息已入队、worker 还没开始下一轮时 status 仍是 idle，
        # 而它会接着跑（`SessionManager._blocked_reason` 出于同一个理由也看它）。
        session = self._runtime.get_session(session_id)
        if session is None:
            return False
        return session.status in BUSY_STATES or session.agent.has_pending_input

    async def deliver(
        self,
        *,
        session_id: str,
        content: str,
        request_id: str,
        origin_session_id: str | None,
    ) -> None:
        await self._runtime.post(
            content=content,
            request_id=request_id,
            session_id=session_id,
            origin_session_id=origin_session_id,
            sender="wake",
        )


# ============================================================
# WingRuntime
# ============================================================


def _metrics_identity(provider: str, model: str) -> tuple[str, str]:
    for declared in get_config().providers:
        if declared.name == provider:
            if any(model in (spec.name, spec.effective_id) for spec in declared.models):
                return provider, model
            return provider, "other"
    return "other", "other"


class WingRuntime:
    """核心 service 层——协调者。

    持有 SessionManager，管理 RequestContext 和路由表。
    将请求路由到 Session/ContextManager，管理事件发射。
    """

    def __init__(
        self,
        *,
        config: Config | None = None,
        list_observer: SessionListObserver | None = None,
        on_config_reload: ConfigReloadHook | None = None,
    ) -> None:
        self._on_config_reload = on_config_reload
        self._event_stream: EventStreamRegistry | None = None
        self._enqueue_recovery: Callable[[str, str, str], bool] | None = None
        # 显式安装内置能力（顶层 wing/__init__ 不再有 import 副作用）：
        #   - import wing.tools：装饰器注册内置工具（第一次 tool_registry.resolve
        #     之前必须完成，否则 AgentTemplate.from_config 解析不到任何工具）
        import wing.tools  # noqa: F401
        from wing.audit import install as install_audit
        from wing.telemetry.events import install as install_metrics

        install_audit()
        install_metrics(identity=_metrics_identity)

        config = config if config is not None else get_config()
        load_hooks(config.hooks)
        memory_path = get_wing_home() / "memory" / "memory.db"
        self._memory_kernel = SQLiteKernel(memory_path)
        self.memory = MemoryService(
            self._memory_kernel, index_history=config.memory.index_history
        )
        # TODO(future): config 驱动的 backend 选择（sessions.backend / dsn）——
        # SQL 后端（SQLite/PG/Supabase）到来时的扩展点。
        file_store = FileSessionStore(config.sessions.resolved_path())
        stores: dict[str, SessionStore] = {
            "file": file_store,
            "memory": MemorySessionStore(),
        }
        self.sm = SessionManager(
            stores, config=config, list_observer=list_observer, memory=self.memory
        )
        self.trace = (
            TraceIndexer(
                file_store,
                self.memory,
                self._memory_kernel.trace_cursors(file_store.root),
            )
            if config.memory.index_history
            else None
        )
        self.reaper = SessionReaper(self.sm)
        """空闲会话逐出器（gateway lifespan 负责 attach/detach）。"""
        self.archiver = SessionArchiver(self.sm)
        """自动归档器（BackgroundScheduler 的 session-archive job 入口，无订阅）。"""
        self.wake = WakeService(_RuntimeWakePorts(self))
        """会话唤醒（订阅 TurnResult / Ask + 定时触发 + 内置信封投递）。

        这里只 ``install()``（订阅 EventBus；无循环依赖），调度循环由 gateway lifespan 的
        ``start()`` 起（与 ``BackgroundScheduler`` 同层）——构造期没有运行中的事件循环。
        """
        self.wake.install()

    async def close_memory(self) -> None:
        try:
            if self.trace is not None:
                await self.trace.close()
        finally:
            await self._memory_kernel.close()

    @property
    def template_manager(self) -> AgentTemplateManager:
        """Agent 模板管理器。"""
        return self.sm.template_manager

    # ============================================================
    # 入站入口
    # ============================================================

    async def post(
        self,
        content: str,
        request_id: str | None = None,
        session_id: str | None = None,
        client_id: str | None = None,
        tool_call_id: str | None = None,
        media: list[MediaRef] | None = None,
        origin_session_id: str | None = None,
        *,
        sender: MessageSender | None = None,
    ) -> None:
        """唯一入站入口。设置 RequestContext，try/finally 确保恢复。"""
        if request_id is not None:
            validate_request_id(request_id)
        token = set_request_context(
            request_id=request_id,
            session_id=session_id,
            client_id=client_id,
        )
        try:
            await self.sm._post(
                content=content,
                request_id=request_id,
                session_id=session_id,
                tool_call_id=tool_call_id,
                media=media,
                origin_session_id=origin_session_id,
                sender=sender,
            )
        finally:
            reset_request_context(token)

    # ============================================================
    # Session 生命周期
    # ============================================================

    def create_session(
        self,
        template_name: str | None = None,
        workspace: str | None = None,
        agent_override: AgentOverride | None = None,
        backend: str | None = None,
        tags: list[str] | None = None,
        session_id: str | None = None,
        parent_session_id: str | None = None,
        *,
        thinking: bool | None = None,
        title: str | None = None,
    ) -> Session:
        """创建（或按 id 收养）session。

        Args:
            backend: 存储后端（file/memory），None 使用默认后端（file）。
            tags: 创建即打标（校验语义同 :meth:`set_session_tags`）。
            session_id: 指定 id 的 **create-or-adopt**（None = 自生成；
                已存在则收养既有会话，语义同 :meth:`resume_session`）。
            parent_session_id: 创建者会话 id（血缘；None = 根会话）。只做格式
                卫生、不校验存在性；收养路径忽略它。
            thinking: 新会话的显式 thinking 覆盖（None 跟随 provider）。
            title: 创建即带名（落 ``session_name``）；不合规是请求错 400（见
                :func:`wing.common.utils.validate_session_title`），收养路径忽略它。

        Raises:
            ValueError: session_id / parent_session_id 不合规（含自指）/
                模板不存在 / backend 未知 / 标签非法 / 标题不合规
        """
        return self.sm.create_session(
            template_name=template_name,
            workspace=workspace,
            agent_override=agent_override,
            backend=backend,
            tags=tags,
            session_id=session_id,
            parent_session_id=parent_session_id,
            thinking=thinking,
            title=title,
        )

    def resume_session(
        self, session_id: str, agent_override: AgentOverride | None = None
    ) -> Session:
        """从磁盘恢复已有 session（精确匹配 + 闸门，见 SessionManager）。

        Args:
            agent_override: resume 语义的参数覆盖（只应用
                model_id/effort/tools 子集，见 `Session.apply_resume_override`）

        Raises:
            LookupError: session 不存在（含 id 不过闸门——与本处同价）
            ValueError: 覆盖里的 model_id 未命中 / 工具引用无法解析
        """
        return self.sm.resume_session(session_id, agent_override=agent_override)

    def ensure_loaded(self, session_id: str) -> Session:
        """取会话；不在内存（被逐出 / 未加载）时从磁盘水合。

        Raises:
            LookupError: 内存与磁盘都没有该会话
        """
        return self.sm.ensure_loaded(session_id)

    def fork_session(
        self,
        source_session_id: str,
        target_uuid: str,
    ) -> tuple[Session, str | None]:
        """从 source_session 的 target_uuid 处分叉出新 session。

        Raises:
            LookupError: session 或 uuid 不存在
        """
        result = self.sm.fork_session(
            session_id=source_session_id,
            target_uuid=target_uuid,
        )
        if result is None:
            raise LookupError(
                f"Fork failed: source session '{source_session_id}' not found "
                f"or target_uuid '{target_uuid}' invalid"
            )
        return result

    def set_session_tags(
        self,
        session_id: str,
        *,
        add: Iterable[str] = (),
        remove: Iterable[str] = (),
    ) -> TagMutation:
        """原子增删会话标签（add / remove 皆空 = 纯读；不水合已逐出会话）。

        Raises:
            LookupError: session 不存在
            ValueError: 标签非法 / 超过单会话上限
        """
        return self.sm.set_session_tags(session_id, add=add, remove=remove)

    def session_exists(self, session_id: str) -> bool:
        """会话是否存在（纯解析，不水合、不发事件）。

        上传端点的收包前预检：``request.body()`` 没有大小上限，幽灵会话不该先把
        整个 body 吞进内存再吃 404。判据与 :meth:`upload_media` 完全一致（同一个
        ``_resolve_with_store``）。
        """
        return self.sm.session_exists(session_id)

    def missing_session_error(self, session_id: str) -> Exception:
        """构造「会话不存在」的错误（归档命中 → ``SessionArchivedError``）。

        路由用来区分两种 404：归档是**可行动**的（提示恢复），真不存在是普通
        404。纯查询（只探归档区一次 stat）。
        """
        return self.sm.missing_session_error(session_id)

    def cache_report(self, session_id: str, *, limit: int = 20) -> dict[str, Any]:
        """会话的 KV 缓存账本报告（`GET /api/session/cache` 的数据源）。

        不水合会话：账本在进程级 `wing.db` 里按会话键存着，查询不该把会话换入内存。
        会话不存在 / 在归档区 / 从没调用过模型 → 空报告（**200，不 404**——前端与 CLI
        都按同一条路径渲染"还没数据"）。

        解析一次会话真名再读库：写路径用的是存储里的键（大小写 / Unicode 归一化之后
        的真名），读路径拿的是请求里的字符串，不归一就会读不到（`team-a` vs `Team-A`
        在大小写不敏感的文件系统上是同一个会话）。
        """
        canonical = self.sm.resolve_session_id(session_id)
        if canonical is None:
            return empty_report(session_id)
        return CacheLedger(canonical).report(limit=limit, session_id=session_id)

    def usage_report(
        self,
        *,
        since: str | None = None,
        until: str | None = None,
        group_by: str = "day",
        session_id: str | None = None,
        tree: bool = False,
        limit: int = 20,
    ) -> dict[str, Any]:
        """用量聚合报告（`GET /api/usage` 的数据源）——薄转发到 `wing.metrics`。

        不水合会话、不发事件、不改会话状态（与 :meth:`cache_report` 同一条纪律）。
        唯一的写是派生投影 ``usage_rollup``：没建好时第一次读先建一次
        （`ensure_usage_rollup`），卷建不起来就回退现算。异常按 service 层惯例：
        ``ValueError`` = 输入语义非法，``LookupError`` = 会话在库里没有任何痕迹。
        """
        # HTTP 查询已在工作线程。只等待本次读取之前的审计，不让持续写入拖住查询。
        audit_recorder.flush()
        return build_usage_report(
            since=since,
            until=until,
            group_by=group_by,
            session_id=session_id,
            tree=tree,
            limit=limit,
        )

    async def backfill_session_catalog(self) -> int:
        """把磁盘上的存量会话补进用量目录（网关启动后的后台 job 入口）。

        扫会话目录是文件 I/O，整笔在 ``to_thread`` 里跑（与逐出 / 归档 job 同一条
        纪律：job 体是 runtime 的 async 方法，不是 gateway 直接穿透到 SessionManager）。
        """
        return await asyncio.to_thread(self.sm.backfill_session_catalog)

    async def compress_archived_sessions(self) -> int:
        """把归档区里仍是纯文本的 history 压成 ``.gz``（后台 job 入口）。

        压缩 + 全量解压校验是文件 I/O（中位 8 ms/个，一轮 ≈2.5 s），整笔在
        ``to_thread`` 里跑，不占事件循环。
        """
        return await asyncio.to_thread(self.sm.compress_archived_sessions)

    async def ensure_usage_rollup(self) -> bool:
        """把用量卷（``usage_rollup``）从审计流水建好（网关启动后的后台 job 入口）。

        回填要扫三张 ``audit_*``（温 ~90 ms / 冷 ~0.55 s，700 MB 库）——放进
        ``to_thread``，**调用线程**（事件循环）不等它跑完（与目录回填同一条纪律）。
        注意：回填事务期间 ``Database`` 的门面锁整段被持有，其它共享连接的操作和独立连接的写入
        仍会等它——这是它只在 ``built=0`` 的那一次发生的
        原因（``built=1`` 时只是一条 meta 读，幂等短路）。

        Returns:
            卷可用吗（``False`` = 没建起来，读侧会自己回退到现算路径）。
        """
        return await asyncio.to_thread(build_usage_rollup)

    def is_archived(self, session_id: str) -> bool:
        """该 id 是否在归档区（归档端点的回执：操作后的真实状态）。"""
        return self.sm.is_archived(session_id)

    def require_live_session(self, session_id: str) -> None:
        """会话存在性预检（纯解析）：不存在即抛——归档命中是
        ``SessionArchivedError``（app handler 映射 404 + ``error="session_archived"``，
        可行动提示），真不存在是 ``LookupError``（路由折成普通 404）。
        ``session_exists`` 的抛错版：需要区分两种 404 的预检用这个。
        """
        if self.sm.session_exists(session_id):
            return
        raise self.sm.missing_session_error(session_id)

    def upload_media(
        self, session_id: str, data: bytes, *, name: str | None = None
    ) -> MediaRef:
        """把一份媒体字节写进会话媒体目录（上传端点 `POST /api/session/media` 的用例）。

        不水合会话；校验失败（``InvalidInputError``）时存储零副作用。语义见
        :meth:`SessionManager.upload_media`。

        Raises:
            LookupError: session 不存在
            InvalidInputError: 字节不合规（空 / 超 `images.max_bytes` / 非支持格式 /
                尺寸不可解析 / 长边超 `images.max_edge`）
        """
        return self.sm.upload_media(session_id, data, name=name)

    def read_media(self, session_id: str, media_id: str) -> bytes | None:
        """读取会话媒体对象的字节（读端点 `GET /api/session/media` 的用例）。

        不水合会话（纯解析 + 存储读）；合法 id 但对象不在返回 None。语义见
        :meth:`SessionManager.read_media`。

        Raises:
            LookupError: session 不存在（归档命中是 ``SessionArchivedError``）
            ValueError: media id 不合规（路由按"不存在"折成 404）
        """
        return self.sm.read_media(session_id, media_id)

    def upload_file(self, session_id: str, data: bytes, *, name: str) -> FileRef:
        """把一份用户文件写进会话文件目录（上传端点 `POST /api/session/files` 的用例）。

        不水合会话；校验失败（``InvalidInputError``）时存储零副作用。语义见
        :meth:`SessionManager.upload_file`。

        Raises:
            LookupError: session 不存在
            InvalidInputError: 名字不合规 / 空 body / 超 `files.max_bytes`
        """
        return self.sm.upload_file(session_id, data, name=name)

    # ============================================================
    # Session 逐出（eviction）
    # ============================================================

    def release_session(self, session_id: str) -> tuple[bool, str]:
        """显式逐出会话（忽略空闲时长，不忽略钉住条件）。

        Returns:
            (released, detail)：released=False 表示会话本就不在内存（幂等）。

        Raises:
            LookupError: 内存与磁盘都没有该会话
            RuntimeError: 被钉住（忙碌 / 有待处理输入 / 被订阅 / 非持久后端）
        """
        return self.sm.release_session(session_id)

    async def reap_idle_sessions(self) -> list[str]:
        """扫描一轮并逐出空闲会话（BackgroundScheduler 的 job 入口）。"""
        return await self.reaper.sweep()

    # ============================================================
    # Session 归档（archive）
    # ============================================================

    def archive_session(self, session_id: str) -> tuple[bool, str]:
        """把会话移入归档区（幂等；钉住条件同 release）。

        Returns:
            (archived, detail)：archived=False 是幂等 / 空动作（不是错误）——
            已在归档区（``already archived``）或内存中的空会话、从未落盘
            （``nothing to archive``）。

        Raises:
            LookupError: 两个区都没有该会话
            RuntimeError: 钉住（忙碌 / 待处理输入 / 订阅中）/ 后端不支持归档 /
                live 与归档区同时存在 / 目录移动失败
        """
        archived, detail = self.sm.archive_session(session_id)
        if archived:
            # 归档联动：source 或 target 命中该会话的唤醒触发器一并取消（归档 = 冻结，
            # 再唤醒它只会落到 failed）。联动住 L4：session_manager 不反向依赖 wake。
            self.wake.cancel_for_session(session_id)
        return archived, detail

    def unarchive_session(self, session_id: str) -> tuple[bool, str]:
        """把会话从归档区移回 live 区（幂等）。

        Returns:
            (restored, detail)：restored=False 表示不在归档区（幂等 no-op）。

        Raises:
            LookupError: 两个区都没有该会话
            RuntimeError: live 区已有同名会话（双存在异常态）
        """
        return self.sm.unarchive_session(session_id)

    def list_archived_sessions(self) -> list[ArchivedSession]:
        """列出归档区条目（读索引，不扫会话目录；展示名按当前配置现算）。"""
        return self.sm.list_archived_sessions()

    async def archive_stale_sessions(self) -> list[str]:
        """扫描一轮并归档过期会话（BackgroundScheduler 的 job 入口）。"""
        archived = await self.archiver.sweep()
        for session_id in archived:
            self.wake.cancel_for_session(session_id)
        return archived

    # ============================================================
    # 订阅管理
    # ============================================================

    def configure_event_stream(
        self,
        stream: EventStreamRegistry,
        enqueue_recovery: Callable[[str, str, str], bool],
    ) -> None:
        self._event_stream = stream
        self._enqueue_recovery = enqueue_recovery

    def subscribe(
        self,
        client_id: str,
        session_id: str,
        *,
        replay: bool = True,
        kinds: Collection[str] | None = None,
        after: StreamCursor | dict[str, object] | None = None,
    ) -> None:
        """订阅 session 事件。

        不在内存的会话按需水合（被逐出的会话重新订阅即恢复直播）。

        ``replay`` 与 ``kinds`` 各管一段、互不替代：``replay`` 决定**要不要那份
        会话快照**（``_push_sync`` 直投给这个 client，不经过路由表）；``kinds`` 是
        订阅之后**实时事件**的白名单（``None`` = 全部，空 = 一条都不收）。两只都
        不要的订阅者（``wing wait`` 只等 ``turn_result``）照样能水合。

        Raises:
            InvalidInputError: ``kinds`` 里有不是 ``EVENT_TYPES`` 的名字（在加载
                会话之前就拒掉——坏请求不该把会话换进内存）
            LookupError: session 不存在
        """
        # 先验白名单再水合：非法 kinds 是 400 的输入问题，不该顺带触发一次加载。
        route_kinds = normalize_event_kinds(kinds)
        if after is not None and route_kinds is not None:
            raise InvalidInputError("after cannot be combined with kinds")
        session = self.sm.ensure_loaded(session_id)
        event_bus.route_attach(client_id, session_id, kinds=route_kinds)
        if after is not None and not replay:
            self._push_sync(
                client_id, session, replay=False, fallback_reason="replay_disabled"
            )
            return
        if after is not None and self._event_stream is not None:
            if not isinstance(after, StreamCursor):
                try:
                    after = StreamCursor.model_validate(after)
                except (TypeError, ValueError):
                    self._push_sync(
                        client_id, session, replay=True, fallback_reason="invalid"
                    )
                    return
            try:
                recovery = self._event_stream.recovery(session_id, after)
            except Exception as error:
                log.error(f"session event recovery failed: {error}")
                recovery = None
            enqueue_recovery = self._enqueue_recovery
            if recovery is not None and recovery.fallback_reason is None:
                if enqueue_recovery is None:
                    self._push_sync(
                        client_id, session, replay=True, fallback_reason="internal"
                    )
                    return
                for entry in recovery.events:
                    if route_kinds is not None and entry.of_type not in route_kinds:
                        continue
                    if not enqueue_recovery(client_id, entry.payload, entry.of_type):
                        raise RuntimeError("event recovery sender is unavailable")
                if recovery.completion_cursor is not None:
                    client_target = EventTarget(scope="client", client_ids=[client_id])
                    agent = session.agent
                    event_bus.emit(
                        SessionInitEvent(
                            session_id=session.session_id,
                            tools=[t.effective_llm_name for t in agent.tools],
                            model=agent.model,
                            permission_mode=(
                                "bypassPermissions" if agent.yolo else "default"
                            ),
                            cwd=str(agent.cwd) if agent.cwd else "",
                            baseline_cursor=recovery.completion_cursor,
                            recovery_complete=True,
                            target=client_target,
                        )
                    )
                return
            self._push_sync(
                client_id,
                session,
                replay=True,
                fallback_reason=(
                    "internal" if recovery is None else recovery.fallback_reason
                ),
            )
            return
        if after is not None:
            self._push_sync(client_id, session, replay=True, fallback_reason="internal")
            return
        self._push_sync(client_id, session, replay=replay)

    def unsubscribe(self, client_id: str, session_id: str) -> None:
        """取消订阅 session 事件。"""
        event_bus.route_detach(client_id, session_id)

    # ============================================================
    # 查询
    # ============================================================

    def list_sessions(
        self,
        *,
        statuses: Collection[str] | None = None,
        tags: Sequence[str] = (),
        parent: str | None = None,
        config: Config | None = None,
        live: Mapping[str, LiveSessionState] | None = None,
    ) -> list[SessionInfo]:
        """列出所有 session（磁盘上的），按时间降序，携带运行时状态。

        ``statuses`` / ``tags`` / ``parent`` 是子集过滤（AND；缺省不过滤），
        口径见 :meth:`SessionManager.list_sessions`——结果是全量列表的子序列。

        ``config`` / ``live`` 是线程池调用方的注入口（缺省就地取）：整条链只读
        磁盘 + 纯函数投影，路由可把它放进 ``asyncio.to_thread`` 而不占事件循环。
        """
        return self.sm.list_sessions(
            statuses=statuses, tags=tags, parent=parent, config=config, live=live
        )

    def snapshot_live_sessions(self) -> dict[str, LiveSessionState]:
        """已加载会话的运行态快照（给 ``list_sessions`` 的线程池调用方用）。"""
        return self.sm.snapshot_live_sessions()

    def read_list_session(self, session_id: str) -> SessionInfo | None:
        return self.sm.read_list_session(session_id)

    def get_session_state(self, session_id: str) -> dict | None:
        """获取 session 完整状态。返回 dict 或 None。"""
        session = self.sm.get_session(session_id)
        if session is None:
            return None

        return {
            "session_id": session.session_id,
            "name": session.session_name,
            "template_name": session.template_name,
            "workspace": session.session_workspace,
            "status": session.status,
            "messages": session.serialize_messages(),
            "agent": session.to_agent_info(),
        }

    def get_session(self, session_id: str) -> Session | None:
        """获取 session 实例。"""
        return self.sm.get_session(session_id)

    # ============================================================
    # Session 操作（协调：委托给 Session/CM，自己只管事件）
    # ============================================================

    async def compact_session(
        self, session_id: str, instruction: str | None = None
    ) -> tuple[int, int]:
        """手动压缩 session 上下文（会话级独占操作）。

        instruction 为用户下发的压缩侧重指令（/compact <侧重>），
        透传给 Compactor 附加到压缩 prompt；None 表示使用默认压缩策略。

        委托给 `WingAgent.compact()`：准入（非 idle / 已有压缩在飞一律拒绝）、
        与 turn 的互斥（压缩期间不交付输入）、可中断（interrupt 取消在飞压缩）
        都由 agent 持有；本方法只负责取会话与发射事件。

        Returns:
            (original_tokens, compressed_tokens)

        Raises:
            LookupError: session 不存在（归档命中是 SessionArchivedError，刻意不继承
                LookupError——网关单独映射成 404 + ``error="session_archived"``）
            SessionBusyError: 会话不空闲 / 已有压缩在飞 / 压缩被中断 / 正在关闭
            RuntimeError: 未配置 compactor / 压缩失败 / 压缩期间链被改动
        """
        session = self._require_session(session_id)
        original, compressed = await session.agent.compact(instruction)

        self._emit_session_event(
            CompactDoneEvent(
                session_id=session.session_id,
                original_tokens=original,
                compressed_tokens=compressed,
                model=session.agent.model,
            ),
            session=session,
        )
        self._emit_context_stats(session)
        return original, compressed

    async def aside_session(
        self, session_id: str, question: str, request_id: str | None = None
    ) -> AsideResult:
        """发起一次旁路调用（`POST /api/session/aside` 的数据源）。

        复用该会话**当前**的请求前缀，追加 `/btw` 的尾消息，做恰好一次模型调用：
        不进链、不改会话状态、不执行工具、不写 `metadata.usage`——机制只返回一个值
        （缓存账本另记一行诊断记录）。主 turn 飞行中同样可用（旁路与 turn 正交）。

        Args:
            question: 旁路问题（纯文本）。空 / 全空白 → ``InvalidInputError``（400）。
            request_id: 客户端给的旁路 ID（缺省由路由生成）；格式非法 → 400。

        Raises:
            LookupError: session 不存在（归档命中是 SessionArchivedError，网关单独映射）
            InvalidInputError: 空问题 / 非法 request_id（400）
            AsideInterrupted: 等待期间被 interrupt / shutdown 取消（409）
            AsideError: 上游失败 / 空响应 / 流未闭合（500）
        """
        session = self._require_session(session_id)
        if request_id is not None:
            validate_request_id(request_id)
        spec = btw_spec(question)
        return await session.agent.aside(spec, request_id)

    async def interrupt_session(self, session_id: str) -> None:
        """中断 session 当前 agent 任务。

        agent.interrupt() 内部有界等待旧 worker 完成补提交（流式半截
        reasoning/text 的 partial Message 已落盘），之后 InterruptedEvent
        才落盘+广播——链序保证事件在 partial Message 之后。worker 在取消
        阶梯内始终不终止时（极端形态），interrupt 在阶梯耗尽（~18s）后
        保留旧 worker 并返回，InterruptedEvent 仍会发出；该退化路径由
        agent 侧 ERROR 日志与 notice 标注。

        事件携带打断入口放弃的积压输入 `request_id` 列表（前端据此只丢弃
        真正被放弃的 pending 消息——锁等待期间新到的消息幸存）。

        Raises:
            LookupError: session 不存在
        """
        session = self._require_session(session_id)
        dropped_request_ids = await session.agent.interrupt()
        self._emit_session_event(
            InterruptedEvent(
                session_id=session.session_id,
                dropped_request_ids=dropped_request_ids,
            ),
            session=session,
        )

    def rewind_session(self, session_id: str, target_uuid: str) -> str | None:
        """回退 session 到指定消息节点。

        委托给 ContextManager.rewind()，发射事件。

        手动压缩持有窗口快照，压缩期间禁止 rewind。实际改链也需要 worker
        空闲且收件箱没有待处理输入。准入与改链之间没有挂起点。

        Returns:
            draft 文本，或 None

        Raises:
            LookupError: session 不存在
            ValueError: target_uuid 无效
            SessionBusyError: 会话正在压缩、处理轮次或有等待处理的输入
        """
        session = self._require_session(session_id)
        agent = session.agent
        if agent.compacting:
            raise SessionBusyError(
                "session is compacting; wait for it to finish before rewinding"
            )
        if target_uuid != "current":
            if agent.preparing_input:
                raise SessionBusyError(
                    "session is preparing user input; wait or interrupt before rewinding"
                )
            if session.status in BUSY_STATES:
                raise SessionBusyError(
                    "session has a running turn; wait or interrupt before rewinding"
                )
            if agent.has_pending_input:
                raise SessionBusyError(
                    "session has queued input; wait or interrupt before rewinding"
                )
        cm = agent.context_manager

        draft = cm.rewind(target_uuid)
        if target_uuid != "current":
            agent.reset_dream()
        self._emit_context_stats(session)
        self._emit_session_event(session.sync_event(draft=draft))

        targets = cm.get_branch_targets()
        self._emit_session_event(
            BranchTargetsEvent(
                session_id=session.session_id,
                targets=[BranchTargetInfo(**t) for t in targets],
            )
        )
        return draft

    async def update_session(
        self,
        session_id: str,
        *,
        model_id: str | None = None,
        agent: str | None = None,
        title: str | None = None,
        thinking: bool | None = None,
        reasoning_effort: str | None = None,
        yolo: bool | None = None,
        workspace: str | None = None,
        tools: list[str] | None = None,
    ) -> None:
        """统一更新 session 状态。

        委托给 Session.update_state()，计算 event 字段后发射事件。

        Args:
            model_id: 切换模型（引用 providers[].models 的 id；未命中 ValueError）

        Raises:
            LookupError: session 或 template 不存在
            ValueError: model_id 未命中 id 空间 / workspace 路径不合法 /
                工具引用无法解析
        """
        session = self._require_session(session_id)

        template = None
        if agent is not None:
            template = self.template_manager.get(agent)
            if template is None:
                available = self.template_manager.all_names
                raise LookupError(
                    f"template '{agent}' not found, available: {available}"
                )

        await session.update_state(
            model_id=model_id,
            template=template,
            title=title,
            thinking=thinking,
            reasoning_effort=reasoning_effort,
            yolo=yolo,
            workspace=workspace,
            tools=tools,
        )

        # 计算 event 字段——agent 切换会重置 thinking/reasoning_effort/yolo
        agent_switched = agent is not None
        model_emitted = model_id is not None or agent_switched
        self._emit_session_event(
            SessionStateChangedEvent(
                session_id=session.session_id,
                model=session.agent.model if model_emitted else None,
                model_id=session.model_id if model_emitted else None,
                provider_name=session.agent.provider_name if model_emitted else None,
                model_display_name=session.agent.model_display_name
                if model_emitted
                else None,
                thinking=session.agent.thinking
                if thinking is not None or agent_switched
                else None,
                reasoning_effort=session.agent.reasoning_effort
                if reasoning_effort is not None or agent_switched
                else None,
                yolo=session.agent.yolo if yolo is not None or agent_switched else None,
                title=session.session_name if title is not None else None,
                agent=session.template_name if agent_switched else None,
            )
        )

    # ============================================================
    # 系统操作
    # ============================================================

    def resolve_agent(
        self,
        template: str | None,
        agent_override: AgentOverride | None,
        thinking: bool | None,
        *,
        workspace: str | None = None,
    ) -> tuple[str, AgentConfiguration]:
        """解析 agent 配置供草稿界面展示。"""
        return self.template_manager.resolve(
            get_config(), template, agent_override, thinking, workspace=workspace
        )

    def list_models(self) -> list[ModelGroup]:
        """模型目录（按 provider 分组，配置声明序）。

        目录是**配置声明的同步投影**——不查远端、不发网络请求（远端 ``/models``
        发现已退役）。gateway 路由经此获取，不感知 config。
        """
        return get_config().model_groups()

    async def reload_system(self) -> ReloadResult:
        """热重载全局配置、hooks、prompt commands、provider、skills & rules、log level。

        config 加载失败时立即中止。其余项失败时继续。

        流程本体在 ``wing/system.py``（步骤顺序与失败语义是对外契约）——
        本方法只做委托，调用点（gateway 路由）不变。
        """
        return await _reload_system(self.sm, on_config_reload=self._on_config_reload)

    # ============================================================
    # Setting API —— 保存事务（唯一写盘路径）
    # ============================================================

    async def post_write_effect(self) -> WriteEffectResult:
        """保存写盘后的「生效」步骤（``apply_settings`` 的 ⑦）。

        唯一调用点是 :meth:`apply_settings` 的第 ⑦ 步。

        - 正常模式（本类）：热重载（:meth:`reload_system` 的逐项结果）。
        - setup mode：``gateway.server._SetupRuntime`` 覆盖本方法——换成
          「转入正常模式」（``GatewayServer._enter_operational()``），并把
          ``setup_mode_exited`` 置真。

        setup mode 的替身只覆盖这个生效接点，事务本体（①–⑥、⑧–⑩）共用。
        失败**不回滚文件**：
        配置本身合法，回执按 ``ReloadResult`` 逐项如实报告。
        """
        return WriteEffectResult(reload=await self.reload_system())

    async def apply_settings(
        self, document: dict[str, Any], base: str | None = None
    ) -> SettingsApplyResult:
        """保存事务（十步）：校验 → ``.bak`` → 原子写 → 生效 → 事件 → 回执。

        ① 现读磁盘（服务端不缓存文档）→ ② 基线指纹不符 → 409（不写盘）→ ③ 密文三态回填
        （``null`` = 保留磁盘现值）→ ④ 字段级 + 跨字段校验（**全有或全无**：有 problem 时一个字节
        都不写），并验证拟写 YAML 可以无损读回 → ⑤ ``config.yaml.bak``（覆盖式，只留最近一份）
        → ⑥ 原子写 → ⑦ 生效
        （:meth:`post_write_effect`；失败不回滚文件）→ ⑧ ``changed`` /
        ``restart_required``（只读叶子的 apply）→ ⑨ 广播 ``SettingsChangedEvent``（global）→
        ⑩ 回执。

        Args:
            document: 稀疏文档（密文三态见 ``resolve_secrets``）；未知键原样保留（从磁盘文档回填，
                客户端不认识也不会吃掉它）。
            base: 客户端持有的基线指纹（``None`` = 跳过并发检查，对应 CLI 的 ``--force``）。

        Raises:
            SettingsConflictError: 指纹不匹配（乐观并发）——文件未被触碰。
        """
        catalog = build_catalog()

        # ① 现读磁盘（服务端不缓存文档：文件只有几 KB，现读就没有失效问题）。
        warnings: list[str] = []
        try:
            current_doc, current_fp = read_document(catalog=catalog)
        except ConfigDocumentError as exc:
            # 文件存在但读不出文档（YAML 语法错 / 顶层不是映射）。**事务照常继续**：这正是「配置写坏 ⇒ 开设置面板修」在
            # 语法错分支上的兑现——否则面板保存永远 ok=false。现文档视为**空**（未知键无从保留、旧密钥无从回填，回执里
            # 显式警告）；指纹仍算（文件字节的 sha256）——乐观并发不因文件坏了而失效。
            current_doc = SparseDocument(data={})
            current_fp = ConfigFingerprint(value=exc.fingerprint)
            warnings.append(UNPARSEABLE_CONFIG_WARNING)

        # ② 乐观并发：指纹不匹配 → 409（不写盘）。
        if base is not None and base != current_fp.value:
            raise SettingsConflictError(current_fp.value)

        # ③ 密文回填：null = 保留磁盘现值（真实值只在这里被读、从不回显）。列表项按**身份**配对（identity_field）；
        # 配不上且长度变化 / 槽位已被认领 → 宁可不猜：该密钥被丢弃（必填 → problem），并且**必须让用户看见**
        # （静默错配是数据损坏级的）。等长下标回落保留下来的值同样**出声**。
        resolution = resolve_secrets(
            SparseDocument(data=document), current_doc, catalog
        )
        incoming = resolution.document
        warnings.extend(
            DROPPED_SECRET_WARNING.format(path=path)
            for path in resolution.dropped_secrets
        )
        warnings.extend(
            positional_secret_warning(secret)
            for secret in resolution.positional_secrets
        )

        # ④ 校验（字段级 + 跨字段）：有 problem 就到此为止——全有或全无。
        problems = problems_of(incoming, catalog=catalog)
        if problems:
            return SettingsApplyResult(
                ok=False,
                fingerprint=current_fp.value,
                problems=problems,
                warnings=warnings,
            )

        candidate = prepare_settings_yaml(incoming.data, catalog, current_doc.extra)
        if isinstance(candidate, ConfigProblem):
            return SettingsApplyResult(
                ok=False,
                fingerprint=current_fp.value,
                problems=[candidate],
                warnings=warnings,
            )

        # ⑤ 备份（存在才备份；覆盖式：只留最近一份）。原子写（不是 copyfile）：
        # 进程在拷贝中途被杀不会留下截断的 .bak；字节级复制，
        # 连读不出文档的坏文件也逐字留证（修复现场的唯一凭据）。
        config_path = get_config_path()
        backup_path: str | None = None
        if config_path.exists():
            backup = config_path.with_name(f"{config_path.name}.bak")
            atomic_write_bytes(backup, config_path.read_bytes())
            backup_path = str(backup)

        # ⑥ 原子写入已经过校验的 YAML。
        atomic_write_text(config_path, candidate)
        _, new_fp = read_document()

        # ⑦ 生效（失败不回滚——配置本身合法，回执逐项报告）。
        effect = await self.post_write_effect()
        warnings.extend(effect.reload.warnings)

        # ⑧ 差异 → changed / restart_required（只读叶子路径的 apply）。
        changed = changed_paths(current_doc, incoming, catalog)
        restart = restart_required_paths(changed, catalog)

        # ⑨ 广播（global scope：所有客户端都该知道配置变了）。日志只写 path，不写值。
        log.info(
            f"settings changed: paths={changed} restart_required={restart} "
            f"fingerprint={current_fp.value}→{new_fp.value}"
        )
        event_bus.emit(
            SettingsChangedEvent(
                changed=changed,
                restart_required=restart,
                fingerprint=new_fp.value,
                target=EventTarget(scope="global"),
            )
        )

        # ⑩ 回执。
        return SettingsApplyResult(
            ok=True,
            fingerprint=new_fp.value,
            changed=changed,
            restart_required=restart,
            reload=effect.reload,
            setup_mode_exited=effect.setup_mode_exited,
            backup_path=backup_path,
            warnings=warnings,
        )

    # ============================================================
    # 内部辅助
    # ============================================================

    def _require_session(self, session_id: str) -> Session:
        """获取 session（必须在内存）；不在内存则 raise——归档区命中时是
        SessionArchivedError（可行动提示），否则 LookupError。"""
        session = self.sm.get_session(session_id)
        if session is None:
            raise self.sm.missing_session_error(session_id)
        return session

    def _emit_session_event(
        self, event: WingEvent, session: Session | None = None
    ) -> None:
        """发射 session 级别事件，强制 target=EventTarget(scope="session")。

        persist=true 且 session 给定时先落盘进链（与 AgentEventSink 同一
        持久化语义）；session 为 None 的事件（无会话上下文）只广播。
        request_id 在落盘前从 RequestContext 定型注入——磁盘记录与广播
        帧携带同一关联值（与 AgentEventSink.emit 一致）。

        落盘走 `emit_best_effort`（#187 同族）：这里发的都是**已生效**动作
        的报告（打断 / 回退 / 压缩 / 会话状态变更），报告动作不得反过来掀翻
        调用者——落盘失败（如 ENOSPC）降级为 ERROR 日志并继续广播，而不是
        让动作已经完成却对客户端返回 500、事件永不下发。
        """
        ctx = get_request_context()
        if ctx.request_id is not None:
            event.request_id = ctx.request_id
        event.target = EventTarget(scope="session")
        emit_best_effort(
            event,
            session.context_manager.append_event if session is not None else None,
        )

    def _emit_context_stats(self, session: Session) -> None:
        """发射 ContextStatsEvent。"""
        cm = session.agent.context_manager
        count, tokens = cm.get_context_stats()
        self._emit_session_event(
            ContextStatsEvent(
                session_id=session.session_id,
                message_count=count,
                total_tokens=tokens,
                context_window_tokens=cm.context_window_tokens,
            )
        )

    def _push_sync(
        self,
        client_id: str,
        session: Session,
        *,
        replay: bool,
        fallback_reason: str | None = None,
    ) -> None:
        """向指定 client 推送一个有序 bootstrap batch。"""
        client_target = EventTarget(scope="client", client_ids=[client_id])
        baseline = (
            self._event_stream.current_cursor(session.session_id)
            if self._event_stream is not None
            else None
        )
        bootstrap_id = uuid.uuid4().hex if baseline is not None else None

        cm = session.context_manager
        agent = session.agent

        def mark_baseline(event: WingEvent) -> WingEvent:
            event.baseline_cursor = baseline
            event.bootstrap_id = bootstrap_id
            event.fallback_reason = fallback_reason
            return event

        if replay:
            event_bus.emit(
                mark_baseline(
                    session.sync_event(target=client_target, include_agent=True)
                )
            )

        event_bus.emit(
            mark_baseline(
                SessionInitEvent(
                    session_id=session.session_id,
                    tools=[t.effective_llm_name for t in agent.tools],
                    model=agent.model,
                    permission_mode="bypassPermissions" if agent.yolo else "default",
                    cwd=str(agent.cwd) if agent.cwd else "",
                    target=client_target,
                )
            )
        )

        count, tokens = cm.get_context_stats()
        event_bus.emit(
            mark_baseline(
                ContextStatsEvent(
                    session_id=session.session_id,
                    message_count=count,
                    total_tokens=tokens,
                    context_window_tokens=cm.context_window_tokens,
                    target=client_target,
                )
            )
        )
