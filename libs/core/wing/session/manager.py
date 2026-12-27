# wing/session/manager.py
"""
wing/session/manager.py — SessionManager

管理 session 生命周期、消息路由、prompt 命令展开。

核心设计约束：
  - SessionManager 只处理跨 session 行为（create、resume、switch、fork、列表；id 均为精确匹配）
  - 单 session 内部逻辑（metadata 管理、title 设置）在 Session 中
  - 持久状态统一经由 SessionStore——SM 不直接与存储介质打交道
  - WingAgent 不知道 SessionManager 的存在——它通过 EventBus 投递事件。
  - EventBus 不知道 WingAgent 的存在——它只是路由管道。
  - 路由表由 WingRuntime 统一管理，SM 不感知 client_id 和 contextvars。
  - / 开头且命中 prompt 命令 → 展开为纯文本后投递给 session.post()（没有独立分发层）
"""

from __future__ import annotations

import asyncio
from contextlib import ExitStack, contextmanager, suppress
import threading
import time
from collections.abc import Collection, Generator, Iterable, Mapping, Sequence
from dataclasses import dataclass
from datetime import datetime
from typing import Literal, Protocol, TYPE_CHECKING

from wing.agent.dream import DreamSettings
from wing.attribution import validate_origin_session_id
from wing.audit import audit_recorder
from wing.chain import TrackedList
from wing.context.cache_store import CacheStore
from wing.common.logger import log, log_excerpt
from wing.common.utils import (
    InvalidInputError,
    generate_session_id,
    is_valid_session_id,
    parse_session_id_time,
    require_utf8,
    validate_session_id,
    validate_session_title,
)
from wing.config import Config, get_config
from wing.hooks import hooks
from wing.media import file_too_large_message, upload_image_ref
from wing.metrics import backfill_catalog, record_session_created
from wing.event import (
    DeliveredEvent,
    EventTarget,
    SessionInfo,
    SessionStatus,
)
from wing.event_bus import event_bus
from wing.commands import expand_prompt_command
from wing.request_context import session_context
from wing.schema import (
    ChainNode,
    MediaRef,
    Message,
    MessageSender,
    require_deliverable,
    resolve_message_sender,
    validate_message_sender,
)
from wing.store import (
    ArchivedSession,
    FileRef,
    SessionCreation,
    SessionDirMissing,
    SessionMetadata,
    SessionStore,
    SessionSummary,
    validate_file_name,
)
from wing.telemetry.registry import registry

from .fork import _copy_session_media, _fork_slice, _remap_record_uuids
from .model_binding import ModelBinding, resolve_model_binding
from .override import AgentOverride, validate_override_utf8
from .session import (
    Session,
    SessionLiveEvent,
    tool_refs,
    validate_media_refs,
    validate_tool_refs,
)
from .tags import PIN_TAG, TagMutation, apply_tag_ops, sanitize_tag_meta, sanitize_tags
from .template import AgentTemplate, AgentTemplateManager

if TYPE_CHECKING:
    from wing.memory.service import MemoryService
    from wing.event import WingEvent


_sessions_evicted = registry.counter(
    "wing_sessions_evicted_total", "Sessions evicted from memory", ("reason",)
)
_sessions_archived = registry.counter(
    "wing_sessions_archived_total", "Sessions moved into the archive", ("trigger",)
)
_session_hydrations = registry.counter(
    "wing_session_hydrations_total", "Sessions loaded into memory by resume"
)
_session_hydration = registry.histogram(
    "wing_session_hydration_seconds", "Time to load and register a resumed session"
)


class SessionArchivedError(Exception):
    """目标会话已被归档（live 区找不到、归档区命中）。

    **刻意不是 ``LookupError`` 的子类**：网关路由把 LookupError 统一折成 404 +
    "session not found"，而"已归档"是一条**可行动**的存在性结论（"恢复它再继续"）
    ——gateway 为它单独注册异常处理器，回 404 + 结构化 ``error="session_archived"``，
    与"真不存在"（``not_found``）区分。子类化会让所有既有 ``except LookupError``
    把它吞成普通 404，提示就没了。

    message 面向客户端（HTTP detail / WS error 帧 / TUI toast）：只说"要恢复"，
    不背 CLI 语法（命令怎么拼是各自前端的事；CLI 自己组装提示）。
    """

    def __init__(self, session_id: str) -> None:
        super().__init__(f"session {session_id!r} is archived; restore it before use")
        self.session_id = session_id


def _warn_alias(requested: str, resolved: str) -> None:
    """别名（请求 id ≠ 存储键）时说清发生了什么——**不做静默归一**。

    大小写 / Unicode 归一化不敏感的文件系统上（macOS APFS 默认 / Windows NTFS），
    ``team-a`` 与 ``Team-A`` 是同一份日志：只会有一条 warning，然后按磁盘真名
    继续（内存索引也用真名，两个拼写因此落在同一个会话上）。
    """
    if requested == resolved:
        return
    log.warning(
        f"session id {requested!r} resolves to existing session {resolved!r} on this "
        "filesystem (case / Unicode-normalization insensitive); using the on-disk id"
    )


def _validate_override(override: AgentOverride) -> None:
    validate_override_utf8(override)
    if override.tools is not None:
        validate_tool_refs(override.tools)
    if override.model_id is not None:
        get_config().require_model(override.model_id)


def _validate_tag_merge(existing: Iterable[str] | None, *, add: Iterable[str]) -> None:
    """按实际合并规则校验，不修改会话或写盘。"""
    apply_tag_ops(existing, add=add)


def _load_metadata_for_tag_merge(
    store: SessionStore, session_id: str
) -> SessionMetadata | None:
    for _ in range(2):
        metadata = store.load_metadata(session_id)
        if metadata is not None and metadata.model_fields_set:
            return metadata
    # 仅有历史、合法空对象和读失败都可能走到这里。文件存储的摘要读取会传出持续的 I/O 错误，
    # 且任何带标签的会话都有摘要。不能把读失败当成空标签集写回。
    summary = store.read_summary(session_id)
    return summary.metadata if summary is not None else None


def _session_epoch(
    session_id: str, last_interaction: str | None, created_at: datetime | None = None
) -> float | None:
    """取会话活动时间，以创建时间和旧会话的 ID 时间依次兜底。

    时区口径：naive 的 ISO 字符串（仓库内唯一实际写法，`datetime.now().isoformat()`）
    与 id 前缀回退按**宿主本地时区**折算 epoch，带 `Z` / `+00:00` 的 aware 字符串按
    UTC 折算——同一份列表里不要混写两种字符串，否则按本地 UTC 偏移错序（小时级）。
    数值分支是防御代码（`SessionMetadata.last_interaction` 只声明 `str`）。

    调用方分两类：**排序**（``list_sessions``）把 None 折成 0.0 用（"排最后"，
    永不抛——排序键不可解析不该让整个列表 500）；**归档判定**必须把 None 当
    「年龄未知」跳过（不发明时间，保守不动未知会话）。
    """
    ts = last_interaction
    if ts is not None:
        if isinstance(ts, str):
            try:
                dt = datetime.fromisoformat(ts.replace("Z", "+00:00"))
                return dt.timestamp()
            except Exception:
                pass
        elif isinstance(ts, (int, float)):
            return float(ts)
    stamped = created_at or parse_session_id_time(session_id)
    return stamped.timestamp() if stamped is not None else None


def session_sort_time(row: SessionInfo) -> float:
    return _session_epoch(row.id, row.last_interaction, row.created_at) or 0.0


class SessionListObserver(Protocol):
    """会话层同步报告已生效的变化，观察者按 ID 重读列表事实。"""

    def changed(self, session_id: str) -> None: ...
    def archive_changed(self) -> None: ...
    def reset(self) -> None: ...


@dataclass(frozen=True)
class LiveSessionState:
    """已加载会话的不可变运行态快照（列表投影的跨线程输入）。

    列表投影要跑进 worker 线程（磁盘扫描几十毫秒，不能占事件循环），而 worker
    不能碰内存里的 ``Session``：``_list_row`` 要读的只有下面三样，在 loop 上拍
    成这份不可变数据，worker 只消费它——线程安全不依赖 GIL 的偶然性。
    """

    store: SessionStore
    status: SessionStatus
    model: ModelBinding


class SessionManager:
    """管理 session 生命周期、消息路由、prompt 命令展开。

    每个 Session 有独立的 WingAgent。
    事件通过全局 EventBus 投递。

    持久化经由 store 注册表（如 {"file": FileSessionStore, "memory": MemorySessionStore}），
    创建 session 时选择后端，Session 持有自己所属的 store 引用。

    内部方法（_ 开头）：
      - _post：消息路由入口，由 WingRuntime 调用

    外部方法：
      - create_session：创建新 session（可选 backend）
      - fork_session：从指定消息分叉（继承源 session 后端）
      - resume_session：恢复已有 session（精确匹配 session id）

    路由表由 WingRuntime 统一管理，SM 不感知 client_id 和 contextvars。
    """

    def __init__(
        self,
        stores: dict[str, SessionStore],
        default_backend: str = "file",
        *,
        config: Config | None = None,
        list_observer: SessionListObserver | None = None,
        memory: MemoryService | None = None,
    ) -> None:
        if not stores:
            raise ValueError("stores cannot be empty")
        if default_backend not in stores:
            raise ValueError(
                f"default backend '{default_backend}' not in stores: {list(stores)}"
            )
        self._sessions: dict[str, Session] = {}
        # 谁拥有 ``self._sessions``：列表投影的跨线程入口（``snapshot_live_sessions``）
        # 只允许在这个线程上取内存态（见那里的 RuntimeError 说明）。
        self._owner_thread = threading.get_ident()
        self._memory = memory
        self._stores = stores
        self._default_backend = default_backend
        self._list_observer = list_observer
        self._archive_notification_batches = 0
        self._archive_notification_pending = False

        # 逐出（eviction）簿记：空闲计时器 + 在途拆解任务。
        # `_last_active` 是纯内存管理数据（不是持久状态）——任何会话状态
        # 变化（事件/操作）都会 touch 刷新；摘除时随会话一起丢弃。
        self._last_active: dict[str, float] = {}
        self._teardowns: set[asyncio.Task[None]] = set()

        config = config if config is not None else get_config()
        idle_seconds = config.memory.dream_idle_seconds
        self._dream_settings = (
            DreamSettings(idle_seconds)
            if idle_seconds is not None and memory is not None
            else None
        )
        self._template_manager = AgentTemplateManager(config.agents, config)
        event_bus.subscribe_weak(self, SessionManager._on_session_event)

    def _on_session_event(self, event: WingEvent) -> None:
        if (
            isinstance(event, SessionLiveEvent)
            and (sid := event.session_id) is not None
        ):
            if (session := self._sessions.get(sid)) is not None:
                session.on_live_event(event)

    @property
    def template_manager(self) -> AgentTemplateManager:
        """Agent 模板管理器。"""
        return self._template_manager

    def reload_templates(self) -> None:
        """按**当前 config** 重建模板管理器（config 热重载后调用）。

        模板是 config 的派生状态（`agents[].model` 经 id 表解析成调用名 +
        provider）：不重建的话，「reload 后新建的会话用旧模板（旧 id 映射）、
        已存在会话 resume 时用新映射」两条路径会分叉。重建只影响**未来的**
        模板解析；已在内存的会话保持自己的 agent（切模型是用户的显式动作）。

        Raises:
            ValueError: 新 config 的 `agents[]` 无法解析（理论上不可达——
                config 加载期已强制；调用方按「config 项的一部分」处理）。
        """
        config = get_config()
        self._template_manager = AgentTemplateManager(config.agents, config)
        if self._list_observer is not None:
            self._list_observer.reset()

    def _list_changed(self, session_id: str) -> None:
        if self._list_observer is not None:
            self._list_observer.changed(session_id)

    def _template_or_default(self, name: str | None) -> AgentTemplate:
        """按记录里的模板名取模板；缺失 / 已不存在（config 演化）→ 默认模板。

        「metadata 是模板的唯一来源」这条规则只有一份实现，resume（真的按模板
        重建 agent）与列表投影（未加载会话的模型列）共用它——否则两边会给出
        不同的默认模板答案。
        """
        template = self._template_manager.get(name) if name is not None else None
        return template if template is not None else self._template_manager.default

    # ============================================================
    # 外部方法：session 生命周期
    # ============================================================

    def get_session(self, session_id: str) -> Session | None:
        return self._sessions.get(session_id)

    def iter_sessions(self) -> list[Session]:
        """返回所有活跃 session 的列表（快照）。"""
        return list(self._sessions.values())

    def _generate_session_id(self) -> str:
        """生成唯一 session id（委托 common.utils.generate_session_id）。"""
        return generate_session_id()

    def create_session(
        self,
        template_name: str | None = None,
        workspace: str | None = None,
        agent_override: AgentOverride | None = None,
        backend: str | None = None,
        tags: Iterable[str] | None = None,
        session_id: str | None = None,
        parent_session_id: str | None = None,
        *,
        thinking: bool | None = None,
        title: str | None = None,
    ) -> Session:
        """创建（或按 id 收养）session。

        ``session_id`` 是 **create-or-adopt** 入口（编排方自带 id 的场景，如 Claude Agent SDK 系
        消费方用自己的 UUID 建会话）：给定时该 id 即最终 session id——已存在（内存或任 store）则
        **收养**既有会话，语义等同 :meth:`resume_session`（模板 / workspace 来自 metadata，agent
        覆盖只应用 resume 子集，见 :meth:`Session.apply_resume_override`），且不触发
        `before_session_start`（session id 未变，是"恢复"而非"创建新会话"）；不存在则以该 id 建
        会话（此时 agent 覆盖是创建语义：全字段应用）。不给 ``session_id`` 时 id 由后端生成（见
        :meth:`_generate_session_id`）——**既有策略是默认，不是唯一**。

        ``parent_session_id`` 是**血缘**（谁创建了我）：
        只做格式卫生（同 session id 规则）、**不校验存在性**（弱引用——幽灵父由展示层降级为根），
        与 ``session_id`` 同时给出且字面相等（自指）即 400。血缘随创建写入 metadata，
        此后不会改变。收养请求里的 parent 会被忽略并记 warning。

        Args:
            template_name: Agent 模板名称，None 时使用默认模板（仅新会话生效）
            workspace: 工作目录（仅新会话生效）
            agent_override: AgentOverride 参数覆盖（None 字段不覆盖 template 值；收养路径只应用
                model_id/effort/tools）
            backend: 存储后端名称（如 file/memory），None 时使用默认后端
            tags: 创建即打标 / 收养时并入（经 :meth:`set_session_tags` 同一套校验）
            session_id: 指定 session id（create-or-adopt）；None = 自生成
            parent_session_id: 创建者会话 id（血缘）；None = 根会话（用户直接创建）
            thinking: 新会话的显式 thinking 覆盖（None 跟随 provider）
            title: 创建即带名（落 ``session_name``，仅新会话生效）。不合规（空 /
                纯空白 / 多行 / 超 100 字符 / 非 UTF-8）是请求错，见
                :func:`validate_session_title`；收养路径忽略并记 warning

        Raises:
            ValueError: session_id / parent_session_id 不合规（含自指）/ 模板不存在 /
                backend 未知 / 标签非法 / 标题不合规
        """
        # 闸门先于一切：不合规的 id 不得触达任何 store（防路径穿越），也必须在任何写盘之前失败——否则失败的 create
        # 会留下半份 metadata，下一次同 id 的 create 就会"收养"幽灵会话。parent 同属纯校验且**先于收养分支**：
        # 自指在任何路径上都是 400。
        if session_id is not None:
            validate_session_id(session_id)
        if parent_session_id is not None:
            validate_session_id(parent_session_id, field="parent session id")
            if session_id is not None and parent_session_id == session_id:
                raise ValueError(
                    "parent session id must differ from session id "
                    f"(self-reference: {session_id!r})"
                )
        # 标题同属纯校验（先校验、后收养）：空 / 纯空白 / 多行 / 超长的标题在任何
        # 路径上都是请求错——写进空串会永久挡住自动标题（`session_name is not None`
        # 的守卫），而且"id 已存在"不该把它吞成 200。
        if title is not None:
            validate_session_title(title)
        if tags is not None:
            tags = tuple(tags)
        if session_id is not None:
            adopted = self._adopt_session(
                session_id,
                agent_override=agent_override,
                tags=tags,
                parent_session_id=parent_session_id,
                title=title,
            )
            if adopted is not None:
                return adopted

        backend_name = backend if backend is not None else self._default_backend
        store = self._stores.get(backend_name)
        if store is None:
            raise ValueError(
                f"Unknown storage backend '{backend_name}'. "
                f"Available: {list(self._stores)}"
            )

        # 标签、覆盖文本与工具 ref 的纯校验提到最前（都不写盘）：任何非法输入在任何副作用之前 raise，"失败即零残留"
        # 对 create-or-adopt 尤其重要。全部必须在**认领键**（建会话目录）之前；model_id 查表同理前置——未命中在
        # `apply_agent_override`（认领之后）才 raise 会留下一个空会话目录。
        initial_tags = apply_tag_ops([], add=tags or ())
        if agent_override is not None:
            _validate_override(agent_override)
        if workspace is not None:
            require_utf8(workspace, field="workspace")

        template = self._template_manager.require(template_name)

        # 显式 ID 沿用存储的真实键，覆盖大小写别名和失败写入留下的空目录。
        sid = (
            self._generate_session_id()
            if session_id is None
            else store.claim_session_id(session_id)
        )
        if session_id is not None and sid != session_id:
            _warn_alias(session_id, sid)
            # 空认领目录也可能与另一个后端中的工作集键同名。
            adopted = self._adopt_session(
                sid,
                agent_override=agent_override,
                tags=tags,
                parent_session_id=parent_session_id,
                title=title,
            )
            if adopted is not None:
                return adopted

        messages: TrackedList[ChainNode] = TrackedList(store.open_log(sid))

        session = Session.from_template(
            memory=self._memory,
            dream_settings=self._dream_settings,
            template=template,
            session_id=sid,
            messages=messages,
            store=store,
            workspace=workspace,
        )
        try:
            # 重建已删除的 ID 时先清掉上一会话的缓存窗口。
            CacheStore(sid).clear()
            creation = session.initialize_creation(
                parent_session_id=parent_session_id,
                tags=initial_tags,
                agent_override=agent_override,
                thinking=thinking,
                title=title,
            )
        except BaseException:
            self._discard_unregistered(session)
            raise

        self._record_session_catalog(session, creation)
        self._register(session)

        log.info(f"Session created: {sid} (template={template.name})")
        return session

    def _discard_unregistered(self, session: Session) -> None:
        session.detach()
        # 同步调用可能没有运行中的事件循环，此时封写后保留原始异常。
        with suppress(RuntimeError):
            self._schedule_teardown(session)

    def _register(self, session: Session) -> None:
        """把会话接入工作集，直播事件依此索引投递给在场会话。"""
        session_id = session.session_id
        self._sessions[session_id] = session
        # 总线弱引用 manager，因此无列表观察者时也有意绑定此方法。
        # 移除强引用会让单独保留的会话句柄在 manager 回收后静默停记账。
        session.on_list_change = self._list_changed
        self._list_changed(session_id)
        self.touch(session_id)

    def _record_session_catalog(
        self,
        session: Session,
        creation: SessionCreation,
        *,
        forked_from: str | None = None,
    ) -> None:
        """把**新建**会话登记进用量目录（`wing.metrics.catalog`，写一次即不再更新）。

        显式创建与 fork 登记一次，收养和 resume 沿用既有行。
        """
        record_session_created(
            session.session_id,
            parent_session_id=session.parent_session_id,
            forked_from=forked_from,
            workspace=creation.workspace,
            template_name=creation.template_name,
            model_id=creation.model_id,
            created_at=creation.created_at,
        )

    def backfill_session_catalog(self) -> int:
        """把磁盘上的存量会话补进用量目录（网关启动后的后台任务，幂等）。

        补齐历史或外部导入的数据，也可补偿统计库暂时不可用时缺失的行。

        Returns:
            本次补齐的行数（差集语义：重跑返回 0）。
        """
        return backfill_catalog(self._stores.values())

    def compress_archived_sessions(self) -> int:
        """把归档区里仍是纯文本的 history 压成冷存储形态（后台 job 的线程侧）。

        逐后端转发（能力位 ``archivable`` 的才转）：file 后端把
        ``.archive/<sid>/history.jsonl`` 压成 ``.gz``，memory 后端天然返回 0。
        每轮的文件数 / 字节预算由 store 自己的默认值决定（存量摊成多轮）。

        文件 I/O（压缩 / 校验）跑在这里——调用方把它放进 ``to_thread``。

        Returns:
            本次实际压缩的会话数（幂等：收完之后每轮只是个位数的 listdir）。
        """
        return sum(
            store.compress_archived()
            for store in self._stores.values()
            if store.archivable
        )

    # ── resolve ───────────────────────────────

    def _resolve_with_store(self, session_id: str) -> tuple[str, SessionStore] | None:
        """跨 stores 精确解析 session id，返回 (真实键, store)。

        优先命中内存中的 session，再按 stores 注册顺序查后端是否存在。

        **闸门在最前**（`is_valid_session_id`）：不合规的值一律按"不存在"处理，
        绝不允许它进入任何 store 调用——file 后端拿它拼路径，这是路径穿越的
        唯一入口（gate 在这里，所有网络路径都经过本方法）。

        **存储命中返回真实键**：大小写 / Unicode 归一化不敏感的文件系统上
        （macOS APFS / Windows NTFS），``team-a`` 与 ``Team-A`` 可指向同一目录。
        命中时沿用真实键，别名命中会留一行 warning。

        解析失败与闸门拒绝最终都映射为 404，不向客户端区分（不给探测反馈）。
        """
        if not is_valid_session_id(session_id):
            return None
        if session_id in self._sessions:
            return session_id, self._sessions[session_id].store
        for store in self._stores.values():
            canonical = store.resolve_stored_id(session_id)
            if canonical is None or not store.exists(canonical):
                # 目录 / 键存在但不是会话（空壳、杂物目录）与"不存在"同价。
                continue
            _warn_alias(session_id, canonical)
            return canonical, store
        return None

    def resolve_session_id(self, session_id: str) -> str | None:
        """按 id 解析出存储里的**真实键**（纯解析，不水合）；不存在 / 不合规 → None。

        大小写 / Unicode 归一化不敏感的文件系统上，两个不同写法指向同一个会话目录
        （见 :meth:`_resolve_with_store`）。进程级库里按会话键存的数据（如缓存账本）
        写的是真名，读路径因此必须先归一——否则 `Team-A` 读不到 `team-a` 的行。

        归档区不参与（冻结语义，与 `_resolve_with_store` 同口径）：归档会话按"不存在"处理。
        """
        resolved = self._resolve_with_store(session_id)
        return resolved[0] if resolved is not None else None

    def _archived_store(self, session_id: str) -> SessionStore | None:
        """该 id 落在（任一后端的）归档区时返回其 store；否则 None。

        归档区**不参与** :meth:`_resolve_with_store` 的正常解析（冻结语义）：
        这里的探测只服务"找不到时给一句可行动的提示"。
        """
        if not is_valid_session_id(session_id):
            return None
        for store in self._stores.values():
            if store.resolve_archived_id(session_id) is not None:
                return store
        return None

    def is_archived(self, session_id: str) -> bool:
        """查询该 ID 在任一后端的实际归档状态。"""
        store = self._archived_store(session_id)
        return store is not None and store.is_archived(session_id)

    def missing_session_error(self, session_id: str) -> Exception:
        """构造「会话不存在」的错误：归档区命中 → :class:`SessionArchivedError`，
        否则普通 ``LookupError``。

        只在**找不到**的路径上探测归档区（每后端一次目录 stat）——正常路径零
        额外成本。id 不合规与真不存在同价（LookupError），不向客户端区分。
        """
        if self._archived_store(session_id) is not None:
            return SessionArchivedError(session_id)
        return LookupError(f"Session not found: {session_id!r}")

    def resume_session(
        self,
        session_id: str,
        agent_override: AgentOverride | None = None,
    ) -> Session:
        """恢复已有 session（精确匹配 session id）。已在内存中则直接返回。

        模板只从 metadata.template_name 解析——resume 不接受显式模板：**metadata 是模板的唯一
        来源**，要换模板请在恢复后走 `session/update`（agent 字段）。template_name 缺失或已不存在
        于 config 时回退默认模板。

        ``agent_override`` 是 resume 语义的参数覆盖（编排方 `--model` 等）：只应用 `model_id` /
        `effort` / `tools` 子集——见 :meth:`Session.apply_resume_override`（不改链上前缀是不变量）。

        Args:
            session_id: 目标 session ID（须为完整 ID）
            agent_override: 恢复后应用的参数覆盖（None = 不覆盖）

        Returns:
            恢复后的 Session 实例

        Raises:
            LookupError: session 不存在
            ValueError: 覆盖里的 model_id 未命中 id 空间 / 工具引用无法解析
        """
        result = self._resolve_with_store(session_id)
        if result is None:
            raise self.missing_session_error(session_id)
        return self._resume_resolved(*result, agent_override=agent_override)

    def _resume_resolved(
        self,
        resolved: str,
        store: SessionStore,
        *,
        agent_override: AgentOverride | None,
        tags: Iterable[str] | None = None,
    ) -> Session:
        """恢复已定位的会话，在应用覆盖之前校验收养时的标签合并。

        冷会话构造时可能对齐模型记录并写盘，先按存储中的标签拦截超限。
        构造会独立读取元数据，覆盖和注册前还要按实际会话再校验一次。
        无标签恢复沿用普通读取，读失败时模板和工作目录仍可能回落到默认值。
        """
        existing = self._sessions.get(resolved)
        if existing is not None:
            if tags:
                _validate_tag_merge(existing.tags, add=tags)
            # 已在内存的早退路径同样要应用覆盖——否则"刚被逐出的会话 resume
            # 时覆盖生效、未逐出的会话覆盖丢失"会成为一个静默分叉。
            if agent_override is not None:
                existing.apply_resume_override(agent_override)
            return existing

        started = time.perf_counter()
        if tags:
            try:
                metadata = _load_metadata_for_tag_merge(store, resolved)
            except OSError:
                # 保留原有请求错误的优先级，读取失败不能掩盖非法标签或覆盖。
                _validate_tag_merge(None, add=tags)
                if agent_override is not None:
                    _validate_override(agent_override)
                raise
            _validate_tag_merge(
                metadata.tags if metadata is not None else None, add=tags
            )
        else:
            metadata = store.load_metadata(resolved)

        # metadata 是模板的唯一来源：template_name > 默认
        tpl = self._template_or_default(
            metadata.template_name if metadata is not None else None
        )

        messages: TrackedList[ChainNode] = TrackedList.load(
            store.open_log(resolved), Message
        )
        # workspace 从 metadata 恢复，使 CM 构造时即以正确工作目录加载相对路径的 rules/skills。漏传会让 CM 以
        # workspace=None 构建、patterns 退化到进程 cwd 展开，把错误文件加载进系统提示词（`Session.__init__` 的事后回填
        # 救不回来——rules/skills 在 CM.__init__ 里就已急切加载并缓存）。
        session = Session.from_template(
            memory=self._memory,
            dream_settings=self._dream_settings,
            template=tpl,
            session_id=resolved,
            messages=messages,
            store=store,
            workspace=metadata.workspace if metadata is not None else None,
        )
        try:
            if tags:
                _validate_tag_merge(session.tags, add=tags)
            if agent_override is not None:
                session.apply_resume_override(agent_override)
        except BaseException:
            self._discard_unregistered(session)
            raise
        self._register(session)
        _session_hydration.observe(time.perf_counter() - started)
        _session_hydrations.inc()
        log.info(f"Session resumed: {resolved}")
        return session

    def _adopt_session(
        self,
        session_id: str,
        *,
        agent_override: AgentOverride | None,
        tags: Iterable[str] | None,
        parent_session_id: str | None,
        title: str | None,
    ) -> Session | None:
        """create-or-adopt 的「已存在」分支：收养既有会话。

        语义 = :meth:`resume_session` + 覆盖子集 + tags 并入：
        - 模板 / workspace 来自 metadata（"创建"参数对既有会话无意义）；
        - `agent_override` 走 resume 子集（model_id/effort/tools）；
        - `tags` 由 `_resume_resolved` 在覆盖前校验，覆盖成功后按 add 语义幂等并入；
        - `title` / `parent_session_id` 被忽略并记 warning（名字 / 血缘都是创建时
          写一次的事实；改名走 `wing update --title`）；
        - **不触发 `before_session_start`**：session id 未变，这是"恢复既有
          会话"而非"创建新会话"（该 hook 的语义边界就是"新 session id"）。

        Returns:
            收养到的 Session；``session_id`` 不存在（或未成会话）时返回 None。

        Raises:
            SessionArchivedError: 该 id 落在归档区——**不做隐式恢复**（冻结语义
                没有例外路径；要接着用先显式 unarchive），也绝不因此新建一个
                同 id 的 live 会话（两个区同 id 是数据分裂）。
        """
        resolved = self._resolve_with_store(session_id)
        if resolved is None:
            if self._archived_store(session_id) is not None:
                raise SessionArchivedError(session_id)
            return None
        session = self._resume_resolved(
            *resolved, agent_override=agent_override, tags=tags
        )
        if tags:
            session.apply_tag_ops(add=tags)
        if parent_session_id is not None:
            log.warning(
                f"Session {session.session_id}: create-or-adopt ignores parent session "
                f"id {parent_session_id!r} (lineage is written once, at creation)"
            )
        if title is not None:
            log.warning(
                f"Session {session.session_id}: create-or-adopt ignores title "
                f"{title!r} (name is written once, at creation; rename it with "
                f"`wing update <sid> --title`)"
            )
        log.info(f"Session adopted: {session.session_id} (create-or-adopt)")
        return session

    def fork_session(
        self,
        session_id: str,
        target_uuid: str,
    ) -> tuple[Session, str | None] | None:
        """从指定 session 的 target_uuid 处 fork 出新 session。

        **子会话 = 源会话记录的前缀**（append 顺序，见 ``_fork_slice``）：源
        记录的 uuid 全量重映射后写进子会话自己的日志，再用加载路径构造内存态
        ——"子会话在内存里就长得像重启后加载出来的样子"，活跃链由 tip 回溯
        自然得出。被压缩区间的记录随行走（用户仍可回到压缩前的 User Message），
        但不会进入活跃链。

        元数据一次写全（workspace / forked_from / template_name / 模型快照 /
        系统提示词与动态状态快照 / last_interaction）；消息与元数据均经由源
        session 所属 store 写入——fork 的正确性由 store 单一所有者保证。
        """
        source = self._sessions.get(session_id)
        if source is None:
            return None

        store = source.store
        new_session_id = self._generate_session_id()

        # 记录前缀切片（append 顺序）+ uuid 重映射，写进子会话自己的日志
        try:
            copied, draft = _fork_slice(
                store.open_log(session_id).iter_all(), target_uuid
            )
        except ValueError:
            log.warning(f"fork_session: uuid {target_uuid} not found")
            return None
        child_log = store.open_log(new_session_id)
        child_records = _remap_record_uuids(copied)
        child_log.append(child_records)
        # 子会话自包含：把记录（含压缩区间——用户仍可回退到压缩点之前）引用的
        # 媒体对象复制进子目录。失败 WARN 不阻断 fork。
        _copy_session_media(store, session_id, new_session_id, child_records)

        # 用加载路径构造内存态（同 resume）：活跃链 = tip 回溯，压缩区间不进链
        new_messages: TrackedList[ChainNode] = TrackedList.load(child_log, Message)

        # 一次写全元数据——模型 / 提示词 / 工具集 / yolo / max_turns 都是**快照**（子会话 agent 由源 agent 反向抽取模板
        # 构造，记录同一对值，resume 才不会偏离 fork 时用户看到的值）。提示词 / 工具集 / yolo / max_turns 取 **live 有效
        # 值**，thinking / reasoning_effort 取**显式记录**（固化协议默认值会破坏前缀身份）。
        creation = SessionCreation(
            created_at=datetime.now(),
            workspace=source.session_workspace,
            template_name=source.template_name,
            model_id=source.model_id,
        )
        store.save_metadata(
            new_session_id,
            SessionMetadata(
                creation=creation,
                workspace=creation.workspace,
                forked_from=session_id,
                template_name=creation.template_name,
                model_id=creation.model_id,
                model_name=source.agent.model,
                provider_name=source.agent.provider_name,
                system_prompt=source.context_manager.setin_system_prompt or None,
                append_system_prompt=(
                    source.context_manager.append_system_prompt or None
                ),
                tools=tool_refs(source.agent.tools),
                thinking=source.persisted_thinking,
                reasoning_effort=source.persisted_reasoning_effort,
                yolo=source.agent.yolo,
                max_turns=source.agent.max_turns,
                last_interaction=creation.created_at.isoformat(),
            ),
        )

        template = AgentTemplate.from_agent(
            source.agent, name=source.template_name, model_id=source.model_id
        )
        new_session = Session.from_template(
            memory=self._memory,
            dream_settings=self._dream_settings,
            template=template,
            session_id=new_session_id,
            messages=new_messages,
            store=store,
            workspace=source.session_workspace,
        )
        # 先注册已有存储快照的子会话，使 hook 内发出的事件能投递到它。
        self._register(new_session)
        # 用量目录：fork 同样是新建（`forked_from` 是内容血统，父血缘不写——fork 是根）。
        self._record_session_catalog(new_session, creation, forked_from=session_id)

        # fork 也是"创建新 session"（session id 变化）：before_session_start 在子会话上生效，hook 注入的环境信息属于这个
        # 新 session。子会话已继承源的追加内容，不自幂等的 hook 会在其上再叠一层（钩子自身的问题，见 issue #131）；
        # session id 变化本就让上游缓存无法复用。
        hooks.invoke("before_session_start", new_session)

        # 记录对齐（hook 注入后的 append + **实际生效**的工具集：按 ref 还原可能
        # 降级——远程宿主断连——记录必须与 live 一致，否则重启后声明集凭空变化）。
        new_session.sync_append_system_prompt()
        new_session.sync_tools_record()

        return new_session, draft

    def session_exists(self, session_id: str) -> bool:
        """会话是否存在（纯解析，不水合、不发事件）。

        与 ``upload_media`` / ``set_session_tags`` 走同一个 ``_resolve_with_store``：
        判据（id 形状 + 内存 + 各 store）与它们看到的完全一致——两个调用点对
        「同一个 id 算不算存在」不能有第二套说法。
        """
        return self._resolve_with_store(session_id) is not None

    # ── 标签 ─────────────────────────────────

    def set_session_tags(
        self,
        session_id: str,
        *,
        add: Iterable[str] = (),
        remove: Iterable[str] = (),
    ) -> TagMutation:
        """按 session id 原子增删标签（幂等；读或写都不触发水合）。

        标签是**持久 metadata**（不是运行时状态），因此有两条互斥路径：已在内存 → 经
        ``Session.apply_tag_ops`` 改内存元数据（内存对象是磁盘事实的同一来源，绕开它会被后续
        save 回写覆盖）；未加载 / 已逐出 → 直接 store 读改写，保持 inactive。

        打标时间（``tag_meta``）随同一处变更维护：新增记时间、移除删记录，与 tags 一次落盘。
        session id 先过格式闸门（``_resolve_with_store``）：不合规的值按"不存在"处理，绝不触达 store
        （防路径穿越）。add / remove 皆空 = 纯读（返回当前标签，不产生任何写）。

        Raises:
            LookupError: 会话不存在（内存与磁盘都没有；id 格式不合规同价）
            ValueError: 标签非法 / 超过单会话上限
        """
        resolved = self._resolve_with_store(session_id)
        if resolved is None:
            raise self.missing_session_error(session_id)
        resolved_id, store = resolved

        session = self._sessions.get(resolved_id)
        if session is not None:
            return session.apply_tag_ops(add=add, remove=remove)

        metadata = store.load_metadata(resolved_id) or SessionMetadata()
        mutation = apply_tag_ops(
            metadata.tags, add=add, remove=remove, meta=metadata.tag_meta
        )
        if mutation.added or mutation.removed:
            metadata.tags = mutation.tags or None
            metadata.tag_meta = mutation.tag_meta or None
            store.save_metadata(resolved_id, metadata)
            self._list_changed(resolved_id)
        return mutation

    # ── 媒体（上行字节） ─────────────────────

    def upload_media(
        self, session_id: str, data: bytes, *, name: str | None = None
    ) -> MediaRef:
        """把一份媒体字节写进会话媒体目录并返回引用（内容寻址，幂等）。

        上传是"字节 → 存储 → 引用"的用例，落点与 `set_session_tags` 同款：**不水合**
        会话（``_resolve_with_store`` 纯解析）——被逐出的会话不该因一次上传被换入内存
        （`/api/session/list` 的「活跃在前」顺序契约与 `inactive` 痕迹都会被搅动）。
        写入目标是解析出的**磁盘真名**（别名不另起一份会话目录）。id 由字节现算
        （sha256），``name`` 只作展示素材，不参与寻址。

        校验（``wing.media.upload_image_ref``：非空 / 字节上限 / 支持格式 / 尺寸可解析 /
        长边上限）全部发生在落盘**之前**：失败抛 ``InvalidInputError``，存储零副作用
        （不建目录、不写对象）。两道上限取生效配置 ``images.max_bytes`` 与
        ``images.max_edge``（与 ReadImage 同一口径）。

        Raises:
            LookupError: 会话不存在（内存与磁盘都没有；id 格式不合规同价）
            InvalidInputError: 字节不合规（空 / 超上限 / 非支持格式 / 尺寸不可解析 /
                长边超限）
        """
        resolved = self._resolve_with_store(session_id)
        if resolved is None:
            raise self.missing_session_error(session_id)
        resolved_id, store = resolved

        images = get_config().images
        ref = upload_image_ref(
            data,
            max_bytes=images.max_bytes,
            max_edge=images.max_edge,
            name=name,
        )
        store.write_media(resolved_id, ref.id, data)
        return ref

    def read_media(self, session_id: str, media_id: str) -> bytes | None:
        """读取会话媒体对象的字节（读端点；**纯解析 + 存储读，不水合**）。

        与 ``upload_media`` 同款解析：被逐出的会话不该因一次读图被换入内存。字节
        缺失（合法 id 但对象不在）返回 None——两个 404（会话 / 对象）由路由分开报。
        字节只来自该会话的媒体目录（``store.read_media`` 的唯一来源）。

        Raises:
            LookupError: 会话不存在（内存与磁盘都没有；id 格式不合规同价）
            ValueError: media id 不合规（不是 64 位小写 hex——防路径穿越的闸门）
        """
        resolved = self._resolve_with_store(session_id)
        if resolved is None:
            raise self.missing_session_error(session_id)
        resolved_id, store = resolved
        return store.read_media(resolved_id, media_id)

    # ── 用户文件（上行字节） ─────────────────

    def upload_file(self, session_id: str, data: bytes, *, name: str) -> FileRef:
        """把一份用户文件写进会话文件目录并返回**实际落盘**引用。

        与 ``upload_media`` 同一落点（**不水合**、写入解析出的磁盘真名），差别在
        寻址方式：文件按名寻址且**允许同名多份**（字节不同即 ``-N`` 后缀，绝不覆盖
        ——链上的 ``[file: …]`` 引用指向既有那份）。``name`` 是必填的：agent 与
        用户都靠名字识别这个文件（没有名字的文件无法被引用）。

        校验（名字卫生 / 非空 / ≤ ``files.max_bytes``）全部发生在落盘**之前**：
        失败抛 ``InvalidInputError``，存储零副作用（不建目录、不写字节）。

        并发口径：解析与落盘之间会话被归档（上传在 worker 线程、归档在 loop 线程）
        → 按「会话不在了」回复（归档命中 → ``SessionArchivedError``）。**已知残留
        窗口**：写盘整体先于归档完成时上传成功、字节随目录进归档区，但响应里的
        ``path`` 指向的是已经搬走的 live 路径——那份文件要到恢复之后才在 live 路径
        上可读（窗口 = 一次写盘，最坏一个 ``files.max_bytes`` 上限）。

        Raises:
            LookupError: 会话不存在（内存与磁盘都没有；id 格式不合规同价）
            InvalidInputError: 名字不合规 / 空 body / 超 ``files.max_bytes``
        """
        resolved = self._resolve_with_store(session_id)
        if resolved is None:
            raise self.missing_session_error(session_id)
        resolved_id, store = resolved

        name = validate_file_name(name)
        max_bytes = get_config().files.max_bytes
        if not data:
            raise InvalidInputError("empty request body: expected file bytes")
        if len(data) > max_bytes:
            raise InvalidInputError(file_too_large_message(len(data), max_bytes))
        try:
            return store.write_file(resolved_id, name, data)
        except SessionDirMissing:
            # 解析与上锁之间会话被归档（worker 线程与 loop 线程的并发窗口）：按「会话不在了」的同一口径回复（404 +
            # session_archived），与归档之后才发起的上传逐字一致。只捕 SessionDirMissing：实现内部的 KeyError 之类（同属
            # LookupError）是服务端故障，不能折成 404。
            raise self.missing_session_error(resolved_id) from None

    # ============================================================
    # 外部方法：逐出（eviction）
    # ============================================================

    def touch(self, session_id: str) -> None:
        """刷新会话的空闲计时器（任何状态变化都算一次「在场」）。

        由 SessionReaper 的 EventBus 订阅驱动——事件流即会话状态变化的
        全量来源，无需在各调用点插桩。未加载的 session id 静默忽略。
        """
        if session_id in self._sessions:
            self._last_active[session_id] = time.monotonic()

    def ensure_loaded(self, session_id: str) -> Session:
        """取会话；不在内存时从磁盘水合（复用 resume 路径）。

        逐出后的入口都应经此取会话：被逐出不再是「会话不存在」，
        只是「不在内存」——磁盘上也没有才 LookupError。

        Raises:
            LookupError: 内存与磁盘都没有该会话
        """
        session = self._sessions.get(session_id)
        if session is not None:
            return session
        return self.resume_session(session_id)

    def evict(
        self,
        session_id: str,
        reason: str,
        *,
        category: Literal["idle", "released", "archived", "other"] = "other",
    ) -> bool:
        """摘除会话并异步拆解（幂等；未加载返回 False）。

        摘除（pop）是同步的、且发生在拆解协程真正运行之前——单线程事件
        循环下即原子，拆解失败不影响「已逐出」这个事实。拆解任务登记在
        `_teardowns` 里（强引用防 GC，测试可等待其完成）。

        摘除前同步落一次用量账本：拆解是异步的，进程在它跑完前退出时它就
        不再有机会写盘（lifespan 的收尾 flush 只覆盖当时还在 `_sessions`
        里的会话）——逐出即落盘把「摘除」与「最后一次累计持久化」绑成一步。
        """
        session = self._sessions.get(session_id)
        if session is None:
            return False
        # 先建任务：无运行中的事件循环时在此抛错，状态未被改动（会话保持
        # 在场），不会留下"已摘除却没拆解"的孤儿对象。
        self._schedule_teardown(session, reason)
        # 摘除即封写：最后一次同步落盘 → 封盘 → 摘除（顺序即语义）。此后
        # 迟到的落盘（teardown 收尾 / 节流重试）都是 no-op——否则会把 live
        # 目录写回来（归档场景下的数据分裂红线，见 Session.detach）。
        session.flush_usage()
        session.detach()
        self._sessions.pop(session_id, None)
        self._last_active.pop(session_id, None)
        _sessions_evicted.inc(reason=category)
        self._list_changed(session_id)
        return True

    def _schedule_teardown(self, session: Session, reason: str | None = None) -> None:
        task = asyncio.get_running_loop().create_task(self._teardown(session, reason))
        self._teardowns.add(task)
        task.add_done_callback(self._teardowns.discard)

    async def _teardown(self, session: Session, reason: str | None) -> None:
        """拆解会话运行期资源并记一行日志（异常不逃逸）。

        拆解跑在独立任务里（reaper sweep / release 端点都不携带上下文）——
        显式绑定 session，让拆解链路的日志自动带上归属。
        """
        with session_context(session.session_id):
            try:
                await session.aclose()
            except Exception as e:
                log.error(f"Session teardown failed ({session.session_id}): {e}")
            if reason is not None:
                log.info(f"Session evicted: {session.session_id} ({reason})")

    def evict_idle_sessions(
        self, ttl_seconds: float, now: float | None = None
    ) -> list[str]:
        """逐出所有「空闲超过 ttl 且未被钉住」的会话，返回 id 列表。

        同步完成「决策 + 摘除」；拆解异步收尾。`now` 可注入（单测用假时钟）。
        """
        current = time.monotonic() if now is None else now
        evicted: list[str] = []
        for session_id, session in list(self._sessions.items()):
            if self._blocked_reason(session) is not None:
                continue
            last_active = self._last_active.get(session_id, current)
            idle = current - last_active
            if idle < ttl_seconds:
                continue
            if self.evict(session_id, reason=f"idle {int(idle)}s", category="idle"):
                evicted.append(session_id)
        return evicted

    def release_session(self, session_id: str) -> tuple[bool, str]:
        """显式逐出（用户主动 release）：忽略空闲时长，不忽略钉住条件。

        Returns:
            (released, detail)：released=False 表示会话本就不在内存（幂等，
            不是错误——它已经在「逐出」这个目标状态里了）。

        Raises:
            LookupError: 内存与磁盘都没有该会话
            RuntimeError: 被钉住（忙碌 / 有待处理输入 / 被订阅 / 非持久后端）
        """
        session = self._sessions.get(session_id)
        if session is None:
            if self._resolve_with_store(session_id) is None:
                raise self.missing_session_error(session_id)
            return False, "not loaded"
        blocker = self._blocked_reason(session)
        if blocker is not None:
            raise RuntimeError(f"session cannot be released: {blocker}")
        self.evict(session_id, reason="released", category="released")
        return True, "released"

    async def wait_teardowns(self) -> None:
        """等待全部在途拆解完成（测试与收尾路径用）。

        只等**未完成**的 task：``_schedule_teardown`` 的清理是
        ``task.add_done_callback(self._teardowns.discard)``——done callback 只是排进
        ready 队列，在它轮到之前集合里躺着一个 ``done()`` 的 task；而
        ``await asyncio.gather(已完成的 task)`` **不挂起**（子 task 全完成时同步
        ``set_result``），``while`` 于是成了一个不让出事件循环的忙转，那个
        discard 被永久饿死、函数永不返回（issue #347）。过滤 ``done()`` 是结构性的：
        判据只看状态，不赌谁先排队。集合的清理仍由它自己的 discard 回调负责。

        残余：**没有内部 deadline**——真有 teardown task 永远不完成时，这里仍会
        老实 await 到底（只是不再空转）。pytest 跑的测试面由全局兜底超时接住
        （带栈失败）；#347 建议的「``wait_for`` + 超时报出未完成清单」可以另补。
        """
        while pending := [t for t in self._teardowns if not t.done()]:
            await asyncio.gather(*pending, return_exceptions=True)

    async def stop_dreaming(self) -> None:
        settings = self._dream_settings
        self._dream_settings = None
        loop = asyncio.get_running_loop()
        deadline = loop.time() + 5
        tasks = [
            task
            for session in self._sessions.values()
            if (task := session.stop_dreaming()) is not None
        ]
        if tasks:
            _, pending = await asyncio.wait(tasks, timeout=deadline - loop.time())
            if pending:
                log.warning(
                    f"Dream shutdown: {len(pending)} task(s) survived cancellation"
                )
        if settings is not None:
            await settings.slot.finish_cancellations(timeout=deadline - loop.time())

    def flush_usage(self) -> None:
        """把所有在场会话的用量账本落盘（进程退出前的最后落盘点）。

        回合收尾与逐出路径各自已落；这里兜住「回合进行中进程退出」的尾巴
        ——最后一次累计也是跨重启延续的一部分。已落过的会话是 no-op。
        """
        for session in self._sessions.values():
            session.flush_usage()

    def _blocked_reason(self, session: Session) -> str | None:
        """不可逐出的原因；None = 可以逐出。

        四类：在飞 turn（working / waiting）、inbox 有待处理输入、非持久
        后端、有订阅的客户端。前两者是正确性（拆解会打断它们），后两者是
        语义（memory 后端逐出即毁数据；订阅中的会话是用户的工作集）。

        另加两条（都发生在 status 仍是 idle 的时候）：**手动压缩在飞**——它是会话级
        独占操作（`WingAgent.compacting`），拆解会把它正在改写的链拆掉；**旁路调用在飞**
        （`WingAgent.aside_running`）——拆解会取消它并让等在 HTTP 上的调用方收到 409，
        而它的结果与事件本该送达仍在订阅的前端。
        """
        if session.status != "idle":
            return f"status={session.status}"
        if session.agent.compacting:
            return "compacting"
        if session.agent.aside_running:
            return "aside"
        if session.agent.has_pending_input:
            # 消息已入队但 turn 未开始（status 仍 idle）——直接投递
            # `agent.post()` 的路径（工具侧内部投递等）不经过
            # SM._post，不会 touch 计时器，只靠 timer 会漏判。
            return "pending input"
        if not session.store.durable:
            return f"non-durable store '{session.store.name}'"
        if event_bus.subscribers_of(session.session_id):
            return "subscribed"
        return None

    # ============================================================
    # 外部方法：归档（archive）
    # ============================================================

    def _archive_changed(self) -> None:
        if self._list_observer is None:
            return
        if self._archive_notification_batches:
            self._archive_notification_pending = True
        else:
            self._archive_notification_pending = False
            self._list_observer.archive_changed()

    @contextmanager
    def _batch_archive_notifications(self) -> Generator[None]:
        # sweep 让出事件循环期间，其他请求的归档通知也等索引批量写入完成。
        self._archive_notification_batches += 1
        try:
            yield
        finally:
            self._archive_notification_batches -= 1
            if self._archive_notification_pending:
                self._archive_changed()

    def archive_session(
        self, session_id: str, *, automatic: bool = False
    ) -> tuple[bool, str]:
        """把会话移入归档区（幂等；用户显式动作 / sweep 共用本入口）。

        归档区是**冷存储**：归档后的会话从列表消失、不可解析（resume / send /
        tag 一律"已归档"），恢复必须显式 :meth:`unarchive_session`。移动是纯
        rename——不改任何字节，归档只是换了位置（归档区里的 ``history.jsonl``
        之后由后台 job 压成 ``.gz``，恢复时解压回原样）。

        钉住条件与 :meth:`release_session` 同一套（忙碌 / 待处理输入 / 订阅中 /
        非归档后端）；**空闲可收回**的会话会先逐出再移动：归档必然要让它离开
        内存，而且"先摘除、再 rename"是同一事件循环轮次里的同步两步——此窗口内
        不可能有水合/订阅插入（否则活 Session 会把目录写回 live 区，数据分裂）。

        Returns:
            (archived, detail)：archived=False 是幂等 / 空动作（不是错误）——
            已在归档区（"already archived"）或没有标题、历史和标签的会话
            （"nothing to archive"）。

        Raises:
            LookupError: live 区与归档区都没有该会话
            RuntimeError: 钉住（忙碌 / 待处理输入 / 订阅中）、后端不支持归档、
                或 live 与归档区同时存在（手工拷贝等异常态）
        """
        resolved = self._resolve_with_store(session_id)
        if resolved is None:
            if self._archived_store(session_id) is not None:
                return False, "already archived"
            raise LookupError(f"Session not found: {session_id!r}")

        resolved_id, store = resolved
        if not store.archivable:
            raise RuntimeError(f"store '{store.name}' does not support archiving")

        if not store.has_archivable_content(resolved_id):
            return False, "nothing to archive"

        # 双存在预检**先于**任何副作用：否则 evict 之后 store 再抛（双存在 /
        # rename 竞态）会留下"已逐出但没归档"的半截状态（无回滚）。
        if store.resolve_archived_id(resolved_id) is not None:
            raise RuntimeError(
                f"session '{resolved_id}' exists in both live and archive dirs"
            )

        session = self._sessions.get(resolved_id)
        if session is not None:
            blocker = self._blocked_reason(session)
            if blocker is not None:
                raise RuntimeError(f"session cannot be archived: {blocker}")
            self.evict(resolved_id, reason="archived", category="archived")
        try:
            store.archive(resolved_id)
        except OSError as e:
            # 移动失败（rename / 建目录）：内存态已摘除，磁盘照旧（会话仍可
            # 水合，重跑归档即可修复）——转成 RuntimeError 让路由回 409 而不是
            # 500，并把原因说清楚（半副作用是内存态，不是数据）。
            raise RuntimeError(
                f"session '{resolved_id}' could not be moved to the archive: {e}"
            ) from e
        # 归档即冻结：账本行没人再读得到（端点不解析归档会话），留着只会让进程级
        # 库随"曾经存在过"的会话数线性长大（每会话几百 KB）。会话仍可 unarchive，
        # 恢复后账本从空开始——它本来就是滚动窗口，而归档前的参照早就过了 72h TTL。
        self._list_changed(resolved_id)
        self._archive_changed()
        CacheStore(resolved_id).clear()
        _sessions_archived.inc(trigger="auto" if automatic else "manual")
        log.info(f"Session archived: {resolved_id}")
        return True, "archived"

    def unarchive_session(self, session_id: str) -> tuple[bool, str]:
        """把会话从归档区移回 live 区（幂等）。

        恢复会**刷新 last_interaction**（显式动作 = 兴趣信号）：否则自动 sweep
        会按"归档前的旧年龄"在下一轮把它立刻收回去（恢复后只看 tail / ps 的
        用户会觉得会话又凭空消失）。这是恢复方向的唯一写操作（改一个字段）。
        归档方向仍是纯 rename（字节零变化；归档区里的 ``history.jsonl`` 之后
        由后台 job 压成 ``.gz``，恢复时解压回原样、逐字节一致）。

        Returns:
            (restored, detail)：restored=False 表示不在归档区（幂等 no-op——
            会话在 live 区存在即这一种）；detail ∈ {"restored", "not archived"}。

        Raises:
            LookupError: live 区与归档区都没有该会话
            RuntimeError: live 区已有同名会话（双存在异常态，不覆盖）
        """
        live = self._resolve_with_store(session_id)
        archived: tuple[SessionStore, str] | None = None
        if is_valid_session_id(session_id):
            for store in self._stores.values():
                canonical = store.resolve_archived_id(session_id)
                if canonical is not None:
                    archived = (store, canonical)
                    break

        if archived is not None and live is not None:
            raise RuntimeError(
                f"session {session_id!r} exists in both live and archive dirs"
            )
        if archived is not None:
            store, canonical = archived
            _warn_alias(session_id, canonical)
            try:
                store.unarchive(canonical)
            except OSError as e:
                # 与归档方向对称：移动失败（权限 / IO）转 RuntimeError → 409，
                # 而不是让 OSError 逃逸成 500（两个方向的失败类该长一样）。
                raise RuntimeError(
                    f"session '{canonical}' could not be moved back from the "
                    f"archive: {e}"
                ) from e
            # 恢复是显式动作 = 兴趣信号：刷新 last_interaction，否则自动 sweep 下一轮会按旧年龄把它立刻收回。
            # 落盘失败只 WARN——移动已完成，报错只会让调用方以为没恢复。
            self._refresh_last_interaction(store, canonical)
            self._list_changed(canonical)
            self._archive_changed()
            log.info(f"Session restored from archive: {canonical}")
            return True, "restored"
        if live is not None:
            return False, "not archived"
        raise LookupError(f"Session not found: {session_id!r}")

    def _refresh_last_interaction(self, store: SessionStore, session_id: str) -> None:
        """把会话的 last_interaction 拨到现在（恢复路径专用；失败只 WARN）。"""
        try:
            metadata = store.load_metadata(session_id) or SessionMetadata()
            metadata.last_interaction = datetime.now().isoformat()
            store.save_metadata(session_id, metadata)
        except Exception as e:  # noqa: BLE001 —— 恢复已完成，落盘失败不反悔
            log.warning(
                f"Session {session_id}: failed to refresh last_interaction "
                f"after restore: {e}"
            )

    def list_archived_sessions(self) -> list[ArchivedSession]:
        """列出归档区条目（跨后端聚合；读索引，不扫会话目录）。

        投影口径与 ``list_sessions`` 对齐：tags 清洗后投影；模型四件套经
        ``resolve_model_binding`` 现算（id 命中走当前映射、未命中回落归档快照、
        再退模板默认——归档条目的"在跑什么模型"与 ps 用同一条链读）。

        排序：最后交互时间降序（未知排最后）→ id 升序定序——与 list_sessions
        同一精神：并列项顺序不能取决于索引文件的物理顺序。
        """
        config = get_config()
        result: list[ArchivedSession] = []
        for store in self._stores.values():
            if not store.archivable:
                continue
            for entry in store.list_archived():
                binding = resolve_model_binding(
                    SessionMetadata(
                        model_id=entry.model_id,
                        model_name=entry.model_name,
                        provider_name=entry.provider_name,
                        template_name=entry.template_name,
                    ),
                    config,
                    self._template_or_default(entry.template_name),
                )
                result.append(
                    entry.model_copy(
                        update={
                            "tags": sanitize_tags(entry.tags),
                            "model_id": binding.model_id,
                            "model_name": binding.model_name,
                            "provider_name": binding.provider_name,
                            "model_display_name": binding.model_display_name,
                        }
                    )
                )
        result.sort(
            key=lambda e: (-(_session_epoch(e.id, e.last_interaction) or 0.0), e.id)
        )
        return result

    async def archive_stale_sessions(self, idle_days: float) -> list[str]:
        """归档所有「超过 ``idle_days`` 未交互」的会话，返回被归档的 id 列表。

        与逐出（纯内存判定）不同：归档要碰磁盘、成本 O(会话数)，因此分两阶段：

        ① **线程内**枚举候选（读 metadata 判年龄；见 :meth:`_collect_stale`）——
        这一阶段在事件循环上会卡住网关（流式 token / 请求响应全被拖住）；
        ② **事件循环上**逐个终检（重读磁盘事实）并复用 :meth:`archive_session`
        完成「逐出 + 移动」（显式归档路径；sweep 只碰不在内存里的会话）——移动必须与 resume / subscribe 等同步路径同线程
        顺序执行，否则"目录被搬走时刚好在加载"会留下幽灵目录（数据分裂）。

        ``idle_days <= 0`` = 关闭（关闭自动归档；显式归档不受影响）；带 ``pin``
        标签的会话豁免；钉住条件命中（忙碌 / 订阅 / 待处理输入）跳过本轮。
        """
        if idle_days <= 0:
            return []
        candidates = await asyncio.to_thread(self._collect_stale, idle_days)
        archived: list[str] = []
        with self._batch_archive_notifications(), ExitStack() as index_batches:
            # 索引批量写：n 条候选只读改写一次（不做的话每条都要读+写整份
            # index.json，O(n²) 且 n 次 fsync）。目录移动仍逐条即时、原子。
            for store in self._distinct_stores(candidates):
                index_batches.enter_context(store.index_batch())
            for store, session_id in candidates:
                try:
                    if not self._still_stale(store, session_id, idle_days):
                        continue  # 期间被交互 / 被打了 pin / 已消失 / 已归档
                    changed, _ = self.archive_session(session_id, automatic=True)
                    if changed:
                        archived.append(session_id)
                except (LookupError, RuntimeError) as e:
                    # 钉住 / 双存在 / 竞态消失：跳过本轮，下一轮再判定
                    log.warning(f"Archive sweep: skipping {session_id!r}: {e}")
                except OSError as e:
                    log.error(f"Archive sweep: {session_id!r} failed: {e}")
                finally:
                    # 批量 sweep 的候选可能上千（老用户升级后的第一轮）：候选之间让出事件循环，否则整批是一个同步长
                    # 块——所有会话的流式输出与请求全停。单条候选内部（终检 → 逐出 → rename）仍是同一轮次。
                    await asyncio.sleep(0)
        return archived

    @staticmethod
    def _distinct_stores(
        candidates: list[tuple[SessionStore, str]],
    ) -> list[SessionStore]:
        """候选里出现过的存储（保持出现顺序；索引批量窗口按 store 开一次）。"""
        seen: dict[int, SessionStore] = {}
        for store, _ in candidates:
            seen.setdefault(id(store), store)
        return list(seen.values())

    def _collect_stale(self, idle_days: float) -> list[tuple[SessionStore, str]]:
        """（阶段①，线程内调用）枚举「超过阈值未交互」的候选（纯读）。

        判据：是会话（``list_summaries`` 口径）、年龄**已知且**超过阈值——
        ``_session_epoch`` 为 None（时间取不到）的**跳过**：不发明时间，保守
        不动未知会话。pin 豁免在这里初筛（省掉阶段②的重读），但结论以阶段②
        的终检为准（见 :meth:`_still_stale`）。
        """
        threshold = time.time() - idle_days * 86400.0
        candidates: list[tuple[SessionStore, str]] = []
        for store in self._stores.values():
            if not store.archivable:
                continue
            for summary in store.list_summaries():
                metadata = summary.metadata
                epoch = _session_epoch(
                    summary.id,
                    metadata.last_interaction,
                    metadata.creation.created_at if metadata.creation else None,
                )
                if epoch is None or epoch >= threshold:
                    continue
                if PIN_TAG in sanitize_tags(metadata.tags):
                    continue
                candidates.append((store, summary.id))
        return candidates

    def _still_stale(
        self, store: SessionStore, session_id: str, idle_days: float
    ) -> bool:
        """（阶段②，事件循环上调用）终检候选是否**仍然**应该归档。

        重读磁盘事实：阶段①到②之间有真实的等待窗口（线程调度 / 事件循环让出），
        期间的交互（新消息、打 pin、甚至已归档）必须让候选当场失效——归档是
        破坏可见性的动作，不能按过期的快照执行。

        **在内存里的一律不动**：sweep 只管"不在工作集里"的会话（内存 tier 的
        回收是逐出 job 的职责）。这条规则的两面都必要：用户刚 resume 打开的
        会话不能被后台从脚下收走（resume 刻意不写 metadata——"空转 resume
        零写盘"是既有不变量——所以不能靠刷新年龄保护它）；而还在被前端订阅 /
        正忙的会话本来也不该被动。会话被逐出后重新成为磁盘会话，下一轮 sweep
        按它的磁盘年龄照常处理。
        """
        if session_id in self._sessions:
            return False
        metadata = store.load_metadata(session_id)
        if metadata is None:
            return False  # 已消失（手工删除等）
        if PIN_TAG in sanitize_tags(metadata.tags):
            return False
        epoch = _session_epoch(
            session_id,
            metadata.last_interaction,
            metadata.creation.created_at if metadata.creation else None,
        )
        if epoch is None:
            return False
        return epoch < time.time() - idle_days * 86400.0

    # ============================================================
    # 外部方法：查询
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
        """列出所有有效 session（跨 stores 聚合），按「活跃优先 + 最后交互时间降序」。

        每个 session 携带运行时 `status`：已加载进内存（在 `self._sessions` 中）→ 取 live 状态
        （idle/working/waiting）；未 resume → `inactive`。

        排序口径（唯一事实来源，前端按原序渲染、不再重排）：① `status != "inactive"` 的（= 已在
        内存里的工作集）在前，未加载的在后；② 组内按 `_session_epoch` 降序（最后一次交互时间、
        创建时间、旧 ID 前缀依次兜底）；
        ③ 完全并列（含都取不到时间）时按 session id 升序——**只为定序**，不是优先级：没有它，并列
        项的先后就取决于 store 的枚举顺序（`iterdir()` / SQL 返回序），同一个列表两次请求可能给出
        不同顺序。

        `status` 只用来区分 active / inactive，不再有组内优先级：`waiting`（正在等用户回答）不因为
        状态本身提前——需要突出 waiting 时看面板上的状态图标（`?`）。workspace 也不参与排序。

        模型四件套（`model_id` / `model_name` / `provider_name` / `model_display_name`）与 `status`
        同源同刻地投影：在内存的会话取 live agent（`Session.model_binding`），未加载的按 resume 链
        解析盘上记录（`resolve_model_binding`）。两条路都不发网络请求、不建会话。

        `last_turn_end` / `last_turn_subtype` 取自 `summary.metadata`（冷读磁盘，与是否存在内存无关）
        ——「已完成」收件箱要的就是「未加载 / 已被逐出的会话也带着最近一次收口事实」；未加载 /
        没收口过的会话为 None。

        ``statuses`` / ``tags`` / ``parent`` 是**子集过滤**（缺省不过滤，同时给出即 AND）：

        - ``statuses``：只保留状态落在集合内的行（``None`` = 不过滤；空集合 = 无行）。
          「在内存的会话」即 ``statuses={"idle","working","waiting"}``。
        - ``tags``：只保留**携带全部**给定标签的行（AND，与 ``wing ps --tag`` 的
          既有标签口径一致）；标签按字面比对（写侧已保证不存在的标签不可能命中，
          滤它是空结果，不是错误）。
        - ``parent``：只保留 **parent_session_id 逐字等于**该值的行（直接子——不含
          父自己、不含孙辈）。血缘是弱引用，值只做字面比对：**格式合法但不存在的
          父**是空结果（无从枚举、也不该报错），词法非法由路由层折成 400。

        过滤发生在**可见性规则之后**：无名且无标的会话本就不进列表（无论状态如何），
        过滤不会让它们出现——过滤只做减法，不造行。

        结果是**全量列表的子序列**（同样的行、同样的相对顺序）。仅查询活跃状态时，
        候选来自当前工作集；查询包含 ``inactive`` 或缺省状态时，候选来自各 store。

        ``config`` / ``live`` 是**给线程池调用方的注入口**（缺省就地取，行为与注入前
        逐字相同）：本函数整条链只读磁盘 + 纯函数行装配，HTTP 路由因此可以把它放进
        ``asyncio.to_thread``（不占事件循环）。那两样必须在**调用线程**上先备好：
        ``get_config()`` 是懒加载单例（首次调用读盘）、``live`` 是 `snapshot_live_sessions`
        的不可变快照（worker 不碰内存里的 ``Session``，也不迭代 ``self._sessions``）。
        """
        if config is None:
            config = get_config()
        if live is None:
            live = self.snapshot_live_sessions()
        active_only = statuses is not None and "inactive" not in statuses
        result = []
        for summary in self._iter_list_summaries(active_only=active_only, live=live):
            row = self._list_row(summary, config, live)
            if row is not None:
                result.append(row)

        if statuses is not None:
            result = [s for s in result if s.status in statuses]
        if tags:
            result = [s for s in result if all(t in s.tags for t in tags)]
        if parent is not None:
            result = [s for s in result if s.parent_session_id == parent]

        # 活跃优先（False < True），组内时间新的在前；并列时按 id 定序（见 docstring）。
        result.sort(
            key=lambda s: (
                s.status == "inactive",
                -session_sort_time(s),
                s.id,
            )
        )

        return result

    def snapshot_live_sessions(self) -> dict[str, LiveSessionState]:
        """已加载会话的运行态快照（``session_id → LiveSessionState``）。

        在**调用线程**上取：``self._sessions`` 的迭代（逐出 / 载入会改这个 dict）与
        内存会话的运行态都只在这里读一次，worker 线程随后只消费这份不可变数据。

        Raises:
            RuntimeError: 不在拥有 ``self._sessions`` 的线程上。宿主把事件循环跑在
                另一个线程时（TestClient 的 portal 线程）那也算——判据是「构造线程
                **或**正在跑事件循环的线程」。线程池 worker（``asyncio.to_thread``）
                两条都不满足：在那种地方调 ``list_sessions()`` 却漏传 ``live`` 会
                迭代一个被别的线程改的 dict（偶发的 ``dictionary changed size
                during iteration``），这里让它当场炸而不是偶发。
        """
        if not self._owns_in_memory_state():
            raise RuntimeError(
                "snapshot_live_sessions() must run on the manager's thread "
                f"(thread {self._owner_thread}) or an event loop thread; pass "
                "live=... explicitly when calling list_sessions() from a worker"
            )
        return {
            session_id: self._live_state(session)
            for session_id, session in list(self._sessions.items())
        }

    def _owns_in_memory_state(self) -> bool:
        """当前线程是否拥有 ``self._sessions``（构造线程，或事件循环线程）。"""
        if threading.get_ident() == self._owner_thread:
            return True
        try:
            asyncio.get_running_loop()
        except RuntimeError:
            return False
        return True

    @staticmethod
    def _live_state(session: Session) -> LiveSessionState:
        return LiveSessionState(
            store=session.store,
            status=session.status,
            model=session.model_binding(),
        )

    def _iter_list_summaries(
        self, *, active_only: bool, live: Mapping[str, LiveSessionState]
    ) -> Iterable[SessionSummary]:
        """列表候选（`active_only` = 只从当前工作集取）。

        两条路径都只读 `live` 快照、**不迭代 `self._sessions`**——本函数会被
        `list_sessions` 带进 worker 线程，那里迭代一个会被别的线程改的 dict 会抛
        ``dictionary changed size during iteration``。
        """
        if active_only:
            ids_by_store: dict[SessionStore, set[str]] = {}
            for session_id, state in live.items():
                ids_by_store.setdefault(state.store, set()).add(session_id)
            for store, session_ids in ids_by_store.items():
                yield from store.read_summaries_for_ids(session_ids)
            return

        seen = set()
        for store in self._stores.values():
            for summary in store.list_summaries():
                state = live.get(summary.id)
                if summary.id in seen or (
                    state is not None and state.store is not store
                ):
                    continue
                seen.add(summary.id)
                yield summary

    def read_session_workspace(self, session_id: str) -> str | None:
        """Read workspace metadata without loading the session or its history."""
        resolved = self._resolve_with_store(session_id)
        if resolved is None:
            return None
        canonical, store = resolved
        loaded = self.get_session(canonical)
        if loaded is not None:
            return loaded.session_workspace
        metadata = store.load_metadata(canonical)
        return metadata.workspace if metadata is not None else None

    def read_list_session(self, session_id: str) -> SessionInfo | None:
        """按规范 ID 投影单行，读取目标会话的存储摘要与现有运行态。"""
        loaded = self._sessions.get(session_id)
        live = {session_id: self._live_state(loaded)} if loaded is not None else {}
        stores = (loaded.store,) if loaded is not None else self._stores.values()
        for store in stores:
            summary = store.read_summary(session_id)
            if summary is not None:
                return self._list_row(summary, get_config(), live)
        return None

    def _list_row(
        self,
        summary: SessionSummary,
        config: Config,
        live: Mapping[str, LiveSessionState],
    ) -> SessionInfo | None:
        metadata = summary.metadata
        name = metadata.session_name or summary.first_user_message
        tags = sanitize_tags(metadata.tags)
        if not name and not tags:
            return None
        state = live.get(summary.id)
        binding = (
            state.model
            if state is not None
            else resolve_model_binding(
                metadata, config, self._template_or_default(metadata.template_name)
            )
        )
        return SessionInfo(
            id=summary.id,
            name=name,
            created_at=metadata.creation.created_at if metadata.creation else None,
            workspace=metadata.workspace,
            parent_session_id=metadata.parent_session_id,
            last_interaction=metadata.last_interaction,
            last_turn_end=metadata.last_turn_end,
            last_turn_subtype=metadata.last_turn_subtype,
            status=state.status if state is not None else "inactive",
            tags=tags,
            tag_meta=sanitize_tag_meta(metadata.tag_meta, tags),
            model_id=binding.model_id,
            model_name=binding.model_name,
            provider_name=binding.provider_name,
            model_display_name=binding.model_display_name,
        )

    # ============================================================
    # 外部方法：消息路由入口
    # ============================================================

    async def _post(
        self,
        content: str,
        request_id: str | None = None,
        session_id: str | None = None,
        tool_call_id: str | None = None,
        media: list[MediaRef] | None = None,
        origin_session_id: str | None = None,
        *,
        sender: MessageSender | None = None,
    ) -> None:
        """路由消息到指定 session。（内部方法，由 WingRuntime 调用）

        Contextvars 由 WingRuntime.post() 统一管理，此方法不设置/恢复。

        - 不在内存的会话先按需水合（逐出后仍可投递）
        - **所有输入校验（空正文、UTF-8、媒体引用、``request_id``、waiter 准入、
          ``sender``/``origin_session_id``、命令展开）都发生在 DeliveredEvent 之前**
          —— ack 是「网关收下了」的承诺，被拒的输入不该拿到它；输入类拒绝优先于
          状态类拒绝（同一份输入在会话拆解时报 400 而不是 409）。**新增校验一律
          放 ack 之前。**
        - 已知状态类（会话正在拆解，``Agent.closing``）同样在 ack 之前：预检与入队
          之间**没有挂起点**（同一次事件循环步内完成，``Inbox.post`` 体内无 await），
          所以这段不许引入真正的 await —— 那会让预检退化成竞态。ack 之后只允许
          I/O 失败（元数据落盘、审计写入）。
        - 携带的媒体引用先过闸门（id 格式 + 对象存在）——不可兑现即拒（幽灵引用
          不进历史，也没有送达 ack）
        - 客户端自述的 ``origin_session_id`` 必须是可直接放进单行归属提示的 id。
          内部 wake 来源沿用会话 id 的规则，归属提示需要的转义由模型投影完成。
        - / 开头且匹配 prompt 命令 → 展开为纯文本后投递；空分词（``"/"``、``"///"``、
          ``"/   "``）不是命令，按字面投递
        - 否则 → 直接投递给 session.post()

        Raises:
            LookupError: 内存与磁盘都没有该会话（调用方负责映射错误面）
            InvalidInputError: 输入校验失败（空正文、不可编码为 UTF-8、媒体引用不可兑现、
                ``origin_session_id`` 不合格式）或定向答复已无待答的工具调用
            SessionBusyError: 会话正在拆解（``Agent.require_open``）——不发送达 ack
        """
        assert session_id is not None, "session_id is required by WingRuntime"

        validate_message_sender(sender)
        if sender == "wake" and origin_session_id is not None:
            validate_session_id(origin_session_id, field="wake source session id")
        else:
            validate_origin_session_id(origin_session_id)
        session = self.ensure_loaded(session_id)
        validate_media_refs(session.store, session.session_id, media)
        session.agent.require_input_id_available(request_id)
        if tool_call_id is not None:
            session.agent.require_feedback_waiter(tool_call_id)

        # 命令展开也在 ack 之前：空模板的 prompt 命令会展开成空串，那同样是一条
        # 输入校验。空分词不是命令 → 走下面的字面投递。
        if content.startswith("/"):
            parts = content.lstrip("/").split(maxsplit=1)
            if parts:
                cmd_name = parts[0]
                args = parts[1] if len(parts) > 1 else ""
                expanded = expand_prompt_command(cmd_name, args)
                if expanded is not None:
                    content = expanded

        # 便宜的在前。定向答复（``tool_call_id``）不套空正文判据（空文本是合法提交
        # 路径），UTF-8 则无条件——定向答复今天也照管。
        if tool_call_id is None:
            require_deliverable(content, media)
        require_utf8(content, field="message content")

        session.agent.require_open()

        event_bus.emit(
            DeliveredEvent(
                session_id=session.session_id,
                target=EventTarget(scope="session"),
            )
        )

        log.info(
            "SM._post: routing '%s' to session.post (session=%s)",
            log_excerpt(content, 50),
            session_id,
        )
        await session.post(
            content,
            request_id=request_id,
            tool_call_id=tool_call_id,
            media=media,
            origin_session_id=origin_session_id,
            sender=sender,
        )
        if tool_call_id is not None:
            audit_recorder.record_user_message(
                session.session_id,
                created_at=datetime.now(),
                origin_session_id=origin_session_id,
                sender=resolve_message_sender(sender, origin_session_id),
                tool_call_id=tool_call_id,
            )
