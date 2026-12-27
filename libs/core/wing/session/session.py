# wing/session/session.py
"""
wing/session/session.py — Session 类

Session 是有行为的对象，在构造器中创建 ContextManager 和 WingAgent。
负责单 session 内部操作：metadata 管理、第一条消息自动 title。

设计约束：
  - Session 通过 from_template 类方法创建（统一入口）
  - Session 不反向引用 agent（agent 在 Session 之下）
  - Session 不直接与存储介质打交道——持久状态全部经由 SessionStore
    （metadata 读写、消息日志均委托 store；TrackedList 在第一条消息
    到来时经 MessageLog 创建底层存储）
"""

from __future__ import annotations

import asyncio
import time
from collections.abc import Callable, Iterable
from datetime import datetime
from pathlib import Path
from typing import TYPE_CHECKING, assert_never

from wing.chain import TrackedList
from wing.common.utils import InvalidInputError, require_utf8
from wing.common.logger import log
from wing.config import get_config
from wing.context import ContextManager
from wing.event import (
    EventTarget,
    InterruptedEvent,
    LLMCallMetricsEvent,
    SessionHistoryRefreshedEvent,
    SyncSessionEvent,
    ToolCallResultEvent,
    TurnResultEvent,
    UserMessageAcceptedEvent,
    UserMessageCommittedEvent,
    wire_dump,
)
from wing.event_bus import event_bus
from wing.hooks import hooks
from wing.media import SUPPORTED_IMAGE_MIMES, MediaAccess
from wing.schema import (
    NON_USER_TEXT_SENDERS,
    ChainNode,
    HistoryMessage,
    HistoryToolCall,
    MediaRef,
    Message,
    MessageSender,
    Tool,
    validate_message_sender,
)
from wing.store import (
    SessionCreation,
    SessionMetadata,
    SessionStore,
    SessionUsage,
    TagMeta,
    title_line,
    validate_media_id,
)
from wing.tool_registry import ToolRef

from .model_binding import (
    ModelBinding,
    UnavailableSnapshotProvider,
    resolve_recorded_model,
)
from .override import validate_override_utf8
from .tags import TagMutation, apply_tag_ops, sanitize_tag_meta, sanitize_tags
from .usage import UsageTracker

if TYPE_CHECKING:
    from wing.memory.service import MemoryService
    from wing.agent import WingAgent
    from wing.agent.dream import DreamSettings
    from wing.agent.inbox import InputRequestIds
    from wing.event.base import AgentInfo, SessionStatus

    from .override import AgentOverride
    from .template import AgentTemplate


def serialize_message(msg: Message) -> HistoryMessage:
    """Message → 前端重放投影（形状契约见 :class:`HistoryMessage`）。

    SyncSessionEvent.messages（已提交）与 uncommitted（未提交 assistant
    投影）共用此形状——前端经同一条 replay_messages 路径渲染。assistant 的
    content / reasoning_content / tool_calls 实时派生自 content_blocks。
    """
    d: HistoryMessage = {
        "role": msg.role,
        "content": msg.content or "",
        "uuid": msg.uuid,
    }
    if msg.ts is not None:
        d["ts"] = msg.ts
    if msg.reasoning_content:
        d["reasoning_content"] = msg.reasoning_content
    if msg.tool_calls:
        calls: list[HistoryToolCall] = [
            {"id": tc.id, "name": tc.name, "arguments": tc.arguments}
            for tc in msg.tool_calls
        ]
        d["tool_calls"] = calls
    if msg.tool_call_id:
        d["tool_call_id"] = msg.tool_call_id
    if msg.role == "tool" and msg.tool_success is not None:
        d["tool_success"] = msg.tool_success
    if msg.media:
        # 引用式媒体（MediaRef 元数据），绝无 base64——字节在 SessionStore。
        d["media"] = list(msg.media)
    if msg.origin_session_id is not None:
        # 发送方事实（resume 路径）：前端据此在气泡上方标注谁发的。
        d["origin_session_id"] = msg.origin_session_id
    if msg.sender is not None:
        d["sender"] = msg.sender
    return d


def tool_refs(tools: list[Tool]) -> list[str]:
    """把 Tool 列表投影为可持久化的 ref 列表（"Bash" / "client.Read"）。

    与 `WingAgent.set_tools()` 接受的引用格式一致——ref 可在任何进程经
    `tool_registry.resolve()` 还原；闭包 / dispatch 闭包不可持久化，这正是
    "只存引用不存对象"的原因。会话状态持久化（metadata.tools）与 fork 的
    工具集对齐共用本投影。
    """
    return [str(ToolRef(namespace=t.namespace, name=t.name)) for t in tools]


def validate_tool_refs(tools: list[str]) -> None:
    """纯校验工具 ref 可解析；不可解析即 raise ValueError。

    **先校验后动手**：一次覆盖里 model / 提示词 / 工具逐个应用，若工具排在后
    面才失败，前面的字段已经落盘（`_persist_model` 会写 metadata）——"部分
    应用"正是要避免的状态（尤其 create-or-adopt：失败的 create 不该留下任何
    残留）。所有覆盖入口（创建 / resume / update_state）都先过这里。
    """
    from wing.tool_registry import tool_registry

    for ref in tools:
        tool_registry.require(ref)


def ignored_override_fields(override: "AgentOverride", *, resume: bool) -> list[str]:
    """本次覆盖里**不会生效**的字段名（纯函数，供 warning 与单测）。

    ``resume=True`` 时 ``system_prompt`` / ``append_system_prompt`` /
    ``max_turns`` / ``yolo`` 一律不生效（它们改请求前缀或会话既有限额，
    属创建期语义）。其余字段（``model_id`` / ``effort`` / ``tools``）两条
    路径都生效——provider 已不是覆盖字段（运行期事实，随 model_id 映射而来）。
    """
    ignored: list[str] = []
    if resume:
        ignored.extend(
            name
            for name, value in (
                ("system_prompt", override.system_prompt),
                ("append_system_prompt", override.append_system_prompt),
                ("max_turns", override.max_turns),
                ("yolo", override.yolo),
            )
            if value is not None
        )
    return ignored


def bind_media(store: SessionStore, session_id: str) -> MediaAccess:
    """把 store 的媒体读写绑定到某个会话（窄接口签名不变）。

    媒体对象是会话私有资产（file 后端 ``<sessions-root>/<sid>/media/<id>``）：
    存储接口带 session 上下文，而工具（ReadImage）与 provider 序列化只认
    ``MediaAccess.read(id) / write(id, bytes)``——这里用闭包完成绑定，消费方零改动。
    ``path`` 是**投影层**（占位文案）用的只读查询：不含字节、不物化（memory
    后端恒 None → 文案降级）。
    """
    return MediaAccess(
        read=lambda media_id: store.read_media(session_id, media_id),
        write=lambda media_id, data: store.write_media(session_id, media_id, data),
        path=lambda media_id: store.media_path(session_id, media_id),
    )


def _build_runtime(
    template: "AgentTemplate",
    session_id: str,
    messages: TrackedList[ChainNode],
    store: SessionStore,
    workspace: str | None,
    *,
    memory: MemoryService | None = None,
    input_request_ids: InputRequestIds | None = None,
    dream_settings: DreamSettings | None = None,
) -> tuple[ContextManager, "WingAgent"]:
    """按模板装配一对 (ContextManager, WingAgent)。

    构造顺序是契约：CM → provider 校验（不可解析 = 模板/配置错误，创建即失败）
    → 会话媒体窄接口 → WingAgent。``from_template`` 与 ``switch_template`` 共用。
    """
    from wing.agent import WingAgent

    context_manager = ContextManager(
        session_id=session_id,
        messages=messages,
        system_prompt=template.system_prompt,
        compactor=template.compactor,
        skills_patterns=template.skills_patterns,
        rules_patterns=template.rules_patterns,
        workspace=workspace,
    )
    # provider name 先校验（不可解析 = 模板/配置错误，创建即失败）；
    # 实例经共享池解析（无状态化，见 wing.provider.pool）。
    get_config().get_provider(template.provider_name)
    # 会话媒体读写：窄接口经闭包绑定本会话的存储根（工具与序列化零感知）。
    media = bind_media(store, session_id)
    agent = WingAgent(
        model=template.model,
        provider_name=template.provider_name,
        stream=True,
        context_manager=context_manager,
        tools=template.resolved_tools,
        max_turns=template.max_turns,
        yolo=template.yolo,
        media=media,
        memory=memory,
        input_request_ids=input_request_ids,
        dream_settings=dream_settings if store.name == "file" else None,
    )
    return context_manager, agent


def validate_media_refs(
    store: SessionStore, session_id: str, media: list[MediaRef] | None
) -> None:
    """校验入站媒体引用可兑现，且元数据能在所有前端无损表示。

    消息入口闸门（``SessionManager._post`` 调用）：

    - id 必须是 64 位小写 hex（防路径穿越 + 防把逻辑错误静默带进历史）；
    - mime 必须在读图支持列表内（``SUPPORTED_IMAGE_MIMES``）——它原样进线格式
      （``data:{mime};base64`` / anthropic 的 ``media_type``），一个写错的 mime
      会让整次请求被上游 400，在这里挡下比让它烧掉一轮划算；
    - 对象必须已存在（会话目录或遗留池——``media_exists`` 是纯查询，不写盘）。

    缺任何一条即 ``InvalidInputError``（HTTP 400 语义）：幽灵引用不是"暂时读不到"，
    而是调用方发了不该发的请求——放它进历史只会让后续每一轮请求都渲染一个永远缺失
    的占位。尺寸须能用 Rust u32 表示，字节数须能用 JS 安全整数表示。
    校验只约束新输入的字段范围，尺寸和字节数仍然是提示性元数据。

    None / 空列表 = 无媒体（no-op）：无媒体路径不因本闸门产生任何分支或开销。
    """
    for ref in media or []:
        try:
            validate_media_id(ref.id)
        except ValueError as e:
            raise InvalidInputError(f"invalid media reference: {e}") from e
        if ref.mime not in SUPPORTED_IMAGE_MIMES:
            raise InvalidInputError(
                f"unsupported media reference mime {ref.mime!r} for id={ref.id!r} "
                f"(supported: {sorted(SUPPORTED_IMAGE_MIMES)})"
            )
        for field, value, maximum in (
            ("width", ref.width, (1 << 32) - 1),
            ("height", ref.height, (1 << 32) - 1),
            ("bytes", ref.bytes, (1 << 53) - 1),
        ):
            if not 0 <= value <= maximum:
                raise InvalidInputError(
                    f"media reference {field} must be in 0..{maximum}"
                )
        if not store.media_exists(session_id, ref.id):
            raise InvalidInputError(
                f"media reference not found in session {session_id!r}: "
                f"id={ref.id!r} (upload the media object before referencing it)"
            )


SessionLiveEvent = (
    LLMCallMetricsEvent
    | ToolCallResultEvent
    | UserMessageCommittedEvent
    | UserMessageAcceptedEvent
    | TurnResultEvent
)


class Session:
    """有行为的 Session 对象。

    通过 from_template 类方法创建，在构造器中创建 ContextManager 和 WingAgent。
    负责 session 内部操作：metadata 管理、第一条消息自动 title。
    """

    def __init__(
        self,
        session_id: str,
        messages: TrackedList[ChainNode],
        context_manager: ContextManager,
        agent: "WingAgent",
        store: SessionStore,
        workspace: str | None = None,
        *,
        dream_settings: DreamSettings | None = None,
    ) -> None:
        """底层构造器——由 from_template 调用，不建议直接使用。"""
        # 摘除标志（见 `detach`）：封住摘除后的 metadata / 账本落盘。构造期就要
        # 存在——_restore_persisted_model 会在 __init__ 里就写一次 metadata。
        self._detached = False
        self._initializing_metadata = False
        self._session_id = session_id
        self._messages = messages
        self._store = store
        self._dream_settings = dream_settings
        # 元数据写入成功或运行状态变更后通知列表。在场会话通过这个绑定方法
        # 有意强引用 SessionManager，维持记账分派，直到 detach 解绑。
        self.on_list_change: Callable[[str], None] | None = None
        self._template_name: str | None = None
        # 模型身份三元组的引用词（内存态）：id 是唯一引用词，provider/name 是
        # agent 持有的运行期事实。构造期由 _restore_persisted_model 填充；无
        # 记录时在下方按 live agent 反查兜底。
        self._model_id: str | None = None

        metadata = store.load_metadata(session_id) or SessionMetadata()
        if workspace is not None:
            metadata.workspace = workspace
        self._metadata = metadata
        self._saved_completion = (metadata.last_turn_end, metadata.last_turn_subtype)

        self._context_manager = context_manager
        self._agent = agent
        context_manager.on_history_refresh = self._publish_history_refresh
        agent.on_status_change = self._list_changed

        # 将 workspace 注入 agent 作为 Bash 工具的 cwd。
        # 无论是新建（workspace 参数）还是磁盘恢复（metadata），
        # 都在此处统一设置，确保 resume 后 agent cwd 正确。
        if self._metadata.workspace:
            self._agent.set_cwd(Path(self._metadata.workspace).resolve())

        # 持久状态还原：模型绑定 / 系统提示词 / 工具集 / 动态开关——构造时统一应用，覆盖 resume（重启 / 逐出后水合）
        # 与 fork 子会话构造两条路径。记录存在时优先于模板默认。
        self._restore_persisted_state()

        # model id 兜底（无记录 / 记录不可用回落模板默认时）：由 live agent 的
        # (provider, name) 反查补全——新会话因此从第一帧起就有引用词，/info 与
        # 状态事件不必等下一条显式动作。反查查不中即保持 None（不猜测）。
        if self._model_id is None:
            self._model_id = get_config().identify(
                self._agent.provider_name, self._agent.model
            )

        self._usage = UsageTracker(self._metadata.usage, persist=self._persist_usage)
        # 会话状态写与拆解的唯一互斥（issue #339）：`update_state` / `switch_template` / `aclose` 都跨 `await` 读改
        # `self._agent`，不串行就会漏 agent（并发两次切模板各造一个，输的那个没人 shutdown）。锁方向唯一：
        # 本锁 → agent 的 `_interrupt_lock`（agent 不反向引用 session，无环）。
        self._state_lock = asyncio.Lock()
        self._closed = False

        log.info(f"Session initialized: {session_id}")

    @classmethod
    def from_template(
        cls,
        template: "AgentTemplate",
        session_id: str,
        messages: TrackedList[ChainNode],
        store: SessionStore,
        workspace: str | None = None,
        *,
        memory: MemoryService | None = None,
        dream_settings: DreamSettings | None = None,
    ) -> "Session":
        """从模板构建全新 Session。

        Args:
            template: 解析后的 AgentTemplate
            session_id: Session ID
            messages: TrackedList 消息列表
            store: 该 session 所属的 SessionStore
            workspace: 工作目录
        """
        context_manager, agent = _build_runtime(
            template,
            session_id,
            messages,
            store,
            workspace,
            memory=memory,
            dream_settings=dream_settings,
        )

        session = cls(
            session_id=session_id,
            messages=messages,
            context_manager=context_manager,
            agent=agent,
            store=store,
            workspace=workspace,
            dream_settings=dream_settings,
        )
        session._template_name = template.name
        session._metadata.template_name = template.name
        return session

    def _require_writable(self) -> None:
        """状态写与装新 agent 的前置：会话必须还在场且未关闭。

        两条不变量，一个判据：

        - `_closed`（`aclose` 的终局）：再装 agent 就是漏一个没人关的 worker
          （它的 worker 落在一个已摘除的会话上，谁都不会再 shutdown）；
        - `_detached`（`SessionManager.evict` 同步封盘）：metadata / 账本 / 消息
          日志的写口都封了，此后的状态写只生效在内存、随即随对象一起消失 ——
          返回成功就是在骗调用方（HTTP 200 + `SessionStateChangedEvent`，而会话
          下次水合读回的仍是旧模板）。

        可达性：`evict` 之后会话已从 `_sessions` 摘下，HTTP 入口在 `_require_session`
        就 404 了，**新的**状态写因此进不来（拿锁前没有挂起点）；唯一能撞上的是
        **在飞的**切换 —— 它已持锁、停在 `await old_agent.shutdown()` 上，这期间
        被 idle 收割 / release / 归档摘除，恢复后不能装作什么都没发生（那就是
        「一半 500、一半假 200」）。所以 `_switch_template` 在挂起点**之后**还要
        再判一次。`RuntimeError` 而不是 `SessionBusyError`：这是调用方不该走到这里
        的不变量违反（HTTP 面 500），不是在描述一种正常的并发结果。
        """
        if self._closed or self._detached:
            state = "closed" if self._closed else "detached (evicted)"
            raise RuntimeError(
                f"session {self._session_id} is {state}; refusing a state write that "
                "would be silently dropped or leave an agent nobody shuts down"
            )

    async def switch_template(self, template: "AgentTemplate") -> None:
        """原地替换 agent，保留消息历史（对外入口）。

        持 `_state_lock` 后交给 `_switch_template`：`asyncio.Lock` 不可重入，而
        `update_state(template=…)` 已在锁内，内层实现因此单独拆出。
        """
        async with self._state_lock:
            self._require_writable()
            await self._switch_template(template)

    async def _switch_template(self, template: "AgentTemplate") -> None:
        """替换 agent 的实现体——**调用方必须已持有 `_state_lock`**。

        在同一个 session 内：
        1. await 旧 agent.shutdown() 清空 inbox 并 cancel worker
        2. 用同一个 TrackedList 构建新 ContextManager
        3. 用新模板创建新 WingAgent

        不产生 session 切换事件，SM 和 TUI 不感知 session 变化。

        `await old_agent.shutdown()` 是本方法唯一的挂起点，且它在装新 agent
        （`_build_runtime`）**之前**——没有互斥就有两个漏 agent 的出口
        （issue #339）：并发两次切换各自读到同一个旧 agent、各造一个新 agent，
        后赋值的赢、输的那个没人 shutdown（孤儿 worker 等循环 GC，回收时落一条
        无归属的 ERROR）；切换进行中会话被逐出（`aclose` 关掉旧 agent）则会在
        已关闭的会话上再装一个没人关的 worker。持锁后两个出口分别只剩 1 个 / 0
        个 worker（`libs/core/tests/test_session_state_lock.py`）。

        调用方（`update_state` / `switch_template`）在锁内先过 `_require_writable`；
        这里在**唯一的挂起点之后**再判一次：等 `shutdown()` 的这段时间里会话可能
        已被摘除（idle 收割 / release / 归档），那时再装 agent 既落不了盘、也没人
        关它。
        """
        # 干净关闭旧 agent 的 worker；provider 实例归共享池，不随 agent 关闭
        # （其他会话可能正在用，且新 agent 多半解析到同一实例）。
        old_agent = self._agent
        await old_agent.shutdown(
            notify=old_agent.status != "idle" or old_agent.has_pending_input
        )

        # 挂起点之后重判：`shutdown()` 期间会话可能已被摘除 / 关闭（此时
        # `self._agent` 仍是那个已关闭的旧 agent，新 agent 不该被造出来）。
        self._require_writable()

        self._context_manager, self._agent = _build_runtime(
            template,
            self._session_id,
            self._messages,
            self._store,
            self._metadata.workspace,
            memory=old_agent.memory,
            input_request_ids=old_agent.input_request_ids,
            dream_settings=self._dream_settings,
        )
        old_agent.on_status_change = None
        self._agent.on_status_change = self._list_changed
        self._context_manager.on_history_refresh = self._publish_history_refresh
        # 追加系统提示词是会话级内容（hook 注入的环境信息 + 追加指令），
        # 与模板无关：新 CM 上重新挂载持久化值（否则重启/切换后丢失）。
        if self._metadata.append_system_prompt:
            self._context_manager.append_system_prompt = (
                self._metadata.append_system_prompt
            )

        cwd = (
            str(Path(self._metadata.workspace).resolve())
            if self._metadata.workspace
            else None
        )
        self._agent.set_cwd(Path(cwd) if cwd else None)

        self._template_name = template.name
        self._metadata.template_name = template.name
        # 模型引用词：模板自带 id（fork 的 from_agent 传入源会话 id）；缺省按
        # 新模板的 (provider, name) 反查补全（模板来自配置，正常必命中）。
        self._model_id = template.model_id or get_config().identify(
            template.provider_name, template.model
        )
        # 模板切换以新模板为准——此前记录的显式覆盖（基础提示词 / 工具 /
        # 动态开关 / 限额）随切换作废：清记录即「跟随新模板与配置」的持久化
        # 表达（新 agent 已按新模板构造），避免重启后把旧覆盖又贴回新 agent。
        self._metadata.system_prompt = None
        self._metadata.tools = None
        self._metadata.thinking = None
        self._metadata.reasoning_effort = None
        self._metadata.yolo = None
        self._metadata.max_turns = None
        # 模板切换覆写模型记录（新模板的生效模型；_model_id 已在上面就位，
        # _persist_model 写三元组）；保存整个 metadata，与上面的清理同一次落盘。
        self._persist_model()
        log.info(f"Session {self._session_id}: switched to agent '{template.name}'")

    async def aclose(self) -> None:
        """释放运行期资源（逐出路径专用）。

        只关闭本会话的 worker；provider 实例归共享池（其他会话共用、逐出
        不拆池）——agent 只持有 name，没有任何 client 所有权要终结。

        关闭后停止记账并做一次防御性的账本落盘，供直接调用 aclose 的路径使用。
        `SessionManager.evict` 已在摘除前同步落盘并封盘。

        与 `update_state` / `switch_template` 共用 `_state_lock`（issue #339）：
        拆解因此排在在飞的切换**之后**——切换先拿锁，这里关掉的正是它刚装上的新
        agent；不持锁则这里关掉的是旧 agent，切换随后又装一个没人关的 worker。
        代价是排队：等锁时长上限 = 一个 `shutdown()` 阶梯（`_stop_worker` 的
        6 s × 3），通常毫秒级。`SessionManager.evict` 同步返回，release / archive
        的 HTTP 响应不等这一步，只有 `wait_teardowns()`（测试与收尾路径）会等。
        """
        queued = time.monotonic()
        async with self._state_lock:
            # 排队可见性：锁被在飞的切换长期持有时，这里是「拆解为什么慢」的唯一
            # 线索（否则只能看到 wait_teardowns 变慢而无从定位）。
            log.debug(
                f"Session {self._session_id}: teardown acquired the state lock "
                f"after {int((time.monotonic() - queued) * 1000)}ms"
            )
            await self._agent.shutdown()
            self._closed = True
            self.flush_usage()

    def apply_agent_override(self, override: AgentOverride) -> None:
        """应用 AgentOverride 到当前 session 的 agent（创建时调用）。

        在 from_template 之后调用，通过 agent 自身的公共方法覆盖 template 的特定字段，不直接操作
        内部状态。Override 语义：None 字段不覆盖（保留 template 值）；system_prompt 替换、
        append_system_prompt 追加，两者同时存在时先替换再追加；``model_id`` 是唯一的模型覆盖入口
        （单键查表，命中即切换调用名与 provider，未命中 raise——provider 随映射而来，不再单独下发）。

        每个被应用的字段同步写入 metadata 并落盘——override 是显式动作，其效果必须跨重启（resume）与
        fork 存活，否则系统提示词 / 工具集 / 开关在重启后变回模板默认，请求前缀与重启前不一致
        （KV cache 碎裂）。工具 ref 先做纯校验（失败时不落任何字段），文本字段的可编码性同样在应用
        之前收口（非法 UTF-8 → 落盘就会炸）；被忽略的字段以 :func:`ignored_override_fields` 为统一
        判据。
        """
        cm = self._context_manager
        agent = self._agent

        validate_override_utf8(override)

        ignored = ignored_override_fields(override, resume=False)
        if ignored:
            log.warning(
                f"Session {self._session_id}: agent override ignores "
                f"{', '.join(ignored)} (create-time fields only)"
            )

        if override.tools is not None:
            validate_tool_refs(override.tools)

        # model_id 覆盖走 _apply_model：与运行时切换同一条路径，一并落盘模型记录。
        if override.model_id is not None:
            self._apply_model(override.model_id)

        if override.system_prompt is not None:
            cm.setin_system_prompt = override.system_prompt
            self._record_state(system_prompt=override.system_prompt)

        if override.append_system_prompt is not None:
            cm.append_to_system_prompt(override.append_system_prompt)
            self._record_state(append_system_prompt=cm.append_system_prompt or None)

        if override.tools is not None:
            agent.set_tools(override.tools)
            self._record_state(tools=list(override.tools))

        if override.max_turns is not None:
            agent.set_max_turns(override.max_turns)
            self._record_state(max_turns=override.max_turns)

        if override.effort is not None:
            agent.set_reasoning_effort(override.effort)
            self._record_state(reasoning_effort=override.effort)

        if override.yolo is not None:
            agent.set_yolo(override.yolo)
            self._record_state(yolo=override.yolo)

        log.info(
            f"Session {self._session_id}: applied agent override "
            f"(model_id={override.model_id}, "
            f"tools={override.tools}, "
            f"max_turns={override.max_turns}, effort={override.effort}, "
            f"yolo={override.yolo})"
        )

    def apply_resume_override(self, override: AgentOverride) -> None:
        """应用 **resume 语义** 的 AgentOverride 子集（恢复既有会话时调用）。

        只应用 ``model_id`` / ``effort`` / ``tools``——它们改的是
        "下一轮怎么发起请求"，不触碰已落链的对话内容。其余字段**一律不应用**：

        - ``system_prompt`` / ``append_system_prompt``：改的是系统提示词，
          即请求前缀的第一段——既有会话的链是按老前缀建立的，中途换掉会让
          前缀身份漂移（KV cache 碎裂）；要换请对新会话用创建覆盖，或走
          `session/update` 的显式动作；
        - ``max_turns``：会话既有限额是运行时状态，不因"续链"被改写；
        - ``yolo``：同上（创建期决定，resume 不重贴）。

        给了被忽略的字段会打 warning（**不做静默忽略**：编排方能在日志里看到
        `--system-prompt` 在 `-r` 下没生效），但仍然继续应用子集。

        每个被应用的字段同步写入 metadata 并落盘（与创建覆盖同一套语义），
        因此跨重启 / 逐出后水合仍然生效。
        """
        ignored = ignored_override_fields(override, resume=True)
        if ignored:
            log.warning(
                f"Session {self._session_id}: resume override ignores "
                f"{', '.join(ignored)} (prompt fields would change the "
                "conversation prefix; max_turns / yolo are create-time session "
                "settings)"
            )

        # 纯校验在前（工具 ref 不可解析时不得留下"model 已切换"的半截状态）
        validate_override_utf8(override)
        if override.tools is not None:
            validate_tool_refs(override.tools)

        if override.model_id is not None:
            self._apply_model(override.model_id)

        if override.tools is not None:
            self._agent.set_tools(override.tools)
            self._record_state(tools=list(override.tools))

        if override.effort is not None:
            self._agent.set_reasoning_effort(override.effort)
            self._record_state(reasoning_effort=override.effort)

        log.info(
            f"Session {self._session_id}: applied resume override "
            f"(model_id={override.model_id}, "
            f"tools={override.tools}, effort={override.effort})"
        )

    # ── 暴露属性 ──────────────────────────────────

    @property
    def agent(self) -> "WingAgent":
        return self._agent

    @property
    def model_id(self) -> str | None:
        """当前模型的引用词（∈ 配置声明的 id 空间；不可用时 None）。

        三元组的唯一对外读口：/info、AgentInfo、状态事件、fork 快照都取它。
        provider_name / model_name（运行期事实）从 ``self.agent`` 读。
        """
        return self._model_id

    @property
    def template_name(self) -> str | None:
        """当前 session 使用的 agent 模板名称。"""
        return self._template_name

    @property
    def session_id(self) -> str:
        return self._session_id

    @property
    def context_manager(self) -> ContextManager:
        return self._context_manager

    @property
    def session_name(self) -> str | None:
        """当前 session 名称（来自 metadata）。"""
        return self._metadata.session_name

    @property
    def session_workspace(self) -> str | None:
        """当前 session 的工作目录（来自 metadata）。"""
        return self._metadata.workspace

    @property
    def parent_session_id(self) -> str | None:
        """创建者会话 id（来自 metadata；血缘，只读投影）。

        弱引用语义见 ``SessionMetadata.parent_session_id``：这里只如实投影记录，
        不解析父会话是否存在（幽灵父由展示层降级为根）。
        """
        return self._metadata.parent_session_id

    @property
    def tags(self) -> list[str]:
        """当前会话标签（metadata.tags 的投影；插入序，读侧已清洗）。

        磁盘载入的存量数据可能被手改 / 老版本写入：投影前经 ``sanitize_tags``
        去重 + 丢弃违规格值（绝不 raise）——展示面永远合法。
        """
        return sanitize_tags(self._metadata.tags)

    @property
    def tag_meta(self) -> dict[str, TagMeta]:
        """当前会话的标签记录（打标时间等；键集 ⊆ ``tags``，读侧已清洗）。"""
        return sanitize_tag_meta(self._metadata.tag_meta, self.tags)

    @property
    def status(self) -> "SessionStatus":
        """Session 运行时状态（idle/working/waiting），委托 agent 推导。"""
        return self._agent.status

    def set_workspace(self, path: str) -> None:
        """切换 session 工作目录。

        校验路径合法性（存在且为目录），更新 agent cwd、
        ContextManager workspace，并持久化到 metadata.json。

        Args:
            path: 目标路径（支持 ~ 展开）

        Raises:
            ValueError: 路径不可编码为 UTF-8 / 不存在 / 不是目录
        """
        require_utf8(path, field="workspace")
        resolved = Path(path).expanduser().resolve()
        if not resolved.exists():
            raise ValueError(f"workspace path does not exist: {resolved}")
        if not resolved.is_dir():
            raise ValueError(f"workspace path is not a directory: {resolved}")

        resolved_str = str(resolved)
        self._metadata.workspace = resolved_str
        self._agent.set_cwd(resolved)
        self._context_manager.set_workspace(resolved)
        self._save_metadata()
        log.info(f"Session {self._session_id}: workspace changed to {resolved_str}")

    # ── 序列化方法 ──────────────────────────────────

    def model_binding(self) -> ModelBinding:
        """当前生效的模型绑定（引用词 + 运行期事实 + 展示名，同源同刻）。

        与 :meth:`to_agent_info` 的模型四件套同源：``model_id`` 来自内存态三元组
        （构造期恢复或显式动作写入），其余三项来自 live agent。**记录面**的同义
        投影是 :func:`wing.session.model_binding.resolve_model_binding`（列表里的
        未加载会话用那条路）——两处的答案必须是同一个模型。

        展示名取当前配置声明，缺省为 None。投影可在 provider 实例构造失败时使用。
        """
        return ModelBinding(
            model_id=self._model_id,
            model_name=self._agent.model,
            provider_name=self._agent.provider_name,
            model_display_name=self._agent.model_display_name,
        )

    def to_agent_info(self) -> "AgentInfo":
        """从 Session 的 agent 和 context_manager 构造 AgentInfo。

        模型四件套走 :meth:`model_binding`（与列表条目同一次取法）：四处出口
        （info / get / sync 重放 / 列表）说的必须是同一个模型。
        """
        from wing.event.base import AgentInfo

        cm = self._context_manager
        binding = self.model_binding()
        skills, rules = cm.get_resource_declarations()
        return AgentInfo(
            model_name=binding.model_name,
            model_id=binding.model_id,
            system_prompt=cm.system_prompt.content if cm.system_prompt else None,
            tools=[t.effective_llm_name for t in self._agent.tools],
            skills=skills,
            rules=rules,
            workspace=self._metadata.workspace,
            provider_name=binding.provider_name,
            model_display_name=binding.model_display_name,
        )

    def serialize_messages(self) -> list[HistoryMessage]:
        """投影活跃链消息，在最后一段上附加其轮次结果。"""
        messages: list[HistoryMessage] = []
        anchor: HistoryMessage | None = None
        for node in self._messages:
            if isinstance(node, Message):
                message = serialize_message(node)
                messages.append(message)
                if node.role in ("user", "assistant"):
                    anchor = message
            elif isinstance(node, TurnResultEvent):
                if anchor is not None:
                    anchor["turn_result"] = {
                        "is_error": node.is_error,
                        "duration_ms": node.duration_ms,
                    }
                anchor = None
            elif isinstance(node, InterruptedEvent):
                anchor = None
        return messages

    def sync_event(
        self,
        *,
        draft: str | None = None,
        target: EventTarget | None = None,
        include_agent: bool = False,
        refresh: bool = False,
    ) -> SyncSessionEvent | SessionHistoryRefreshedEvent:
        """Project the active history and all live state at the same point in time."""
        cm = self.context_manager
        agent = self.agent
        event_type = SessionHistoryRefreshedEvent if refresh else SyncSessionEvent
        return event_type(
            session_id=self.session_id,
            messages=self.serialize_messages(),
            uncommitted=agent.uncommitted_message(),
            uncommitted_tools=agent.uncommitted_tools(),
            tool_execution_timings=agent.tool_execution_timings(),
            pending_user_messages=agent.pending_user_messages(),
            events=[
                wire_dump(e)
                for e in cm.get_active_events(pending_ask_ids=agent.pending_ask_ids())
            ],
            status=self.status,
            turn_started_at=(
                agent.turn_started_at.isoformat() if agent.turn_started_at else None
            ),
            agent=self.to_agent_info() if include_agent else None,
            name=self.session_name if include_agent else None,
            draft=draft,
            usage=self.usage,
            target=target,
        )

    def _publish_history_refresh(self) -> None:
        # 判据是「有没有人订阅这条会话」（逐出钉住的同一份关系），不是「谁的 kinds 白名单收了 sync_session /
        # session_history_refreshed」：过滤只发生在 EventBus.emit 选收件人那一步，这份快照（含 serialize_messages）
        # 照旧会被造出来再被筛掉。触发点只有压缩落盘那几条路径，量小，先不为它扩表。
        if event_bus.subscribers_of(self.session_id):
            self.agent.emit(
                self.sync_event(
                    target=EventTarget(scope="session"),
                    include_agent=True,
                    refresh=True,
                )
            )

    @property
    def last_interaction(self) -> str | None:
        """最后一次用户互动时间（ISO 8601 格式）。"""
        return self._metadata.last_interaction

    @property
    def last_turn_end(self) -> str | None:
        """最近一次收口轮次的结束时刻（本地 naive ISO；None = 还没有收口过）。

        口径与写点见 ``SessionMetadata.last_turn_end``。
        """
        return self._metadata.last_turn_end

    @property
    def last_turn_subtype(self) -> str | None:
        """该轮的 ``turn_result`` subtype（逐字透传，未收口过为 None）。"""
        return self._metadata.last_turn_subtype

    @property
    def store(self) -> SessionStore:
        """该 session 所属的 SessionStore（fork 继承后端、SM 聚合用）。"""
        return self._store

    @property
    def usage(self) -> SessionUsage:
        """会话用量与运行时长累计（内存账本的当前快照）。

        `/api/session/info` 与 `sync_session` 快照的素材；累计口径见
        `SessionUsage`。快照是读口——消费方拿到的副本不回写账本。
        """
        return self._usage.snapshot()

    def flush_usage(self) -> None:
        """把用量账本落一次盘（回合收尾 / 释放 / 进程退出前的落盘点；no-op 幂等）。"""
        self._usage.flush()

    def stop_dreaming(self) -> asyncio.Task[None] | None:
        self._dream_settings = None
        return self._agent.stop_dreaming()

    def detach(self) -> None:
        """与会话解绑（逐出路径专用）：此后本对象的落盘写口全部封住（幂等）。

        为什么必须封：摘除后的会话对象可能还有迟到的落盘（teardown 的
        ``aclose`` 收尾、节流窗口内的账本重试、任何仍持有引用的迟到调用方）
        ——写路径会把 ``<root>/<sid>/`` 连父目录一起重建，紧接着归档 rename
        之后写回 = live 与归档区**双存在**（两侧 409、只能手工清理）。摘除前的
        同步落盘（``SessionManager.evict``）是最后一次正确写点。

        封的口径 = 三类写口：用量账本（``UsageTracker.seal``）、metadata
        （``_save_metadata``）和消息日志（``TrackedList.seal`` → 后端实例）。
        列表通知（``on_list_change``）解绑后，Session 释放对 SessionManager 的引用。
        """
        self._detached = True
        self.stop_dreaming()
        self.on_list_change = None
        self._agent.on_status_change = None
        self._usage.seal()
        self._messages.seal()

    def on_live_event(self, event: SessionLiveEvent) -> None:
        """经 SessionManager 按会话投递的直播事件，用于记账和刷新列表。"""
        if self._closed or event.session_id != self._session_id:
            return
        if isinstance(event, LLMCallMetricsEvent):
            self._usage.record_llm_call(
                prompt_tokens=event.prompt_tokens,
                completion_tokens=event.completion_tokens,
                cached_tokens=event.cached_tokens,
                duration_ms=event.duration_ms,
            )
        elif isinstance(event, ToolCallResultEvent):
            self._usage.record_tool_call(duration_ms=event.duration_ms)
        elif isinstance(event, UserMessageCommittedEvent):
            self._list_changed()
        elif isinstance(event, UserMessageAcceptedEvent):
            self._usage.record_user_message(event.sender)
        elif isinstance(event, TurnResultEvent):
            # 收口事实先写进 metadata、再记账本：``record_turn`` 的 ``_touch`` 在
            # 节流窗口到期时会立刻落盘，字段晚写就只能留在内存里（随后的显式
            # flush 因脏标记已清而是 no-op）。
            self._metadata.last_turn_end = datetime.now().isoformat()
            self._metadata.last_turn_subtype = event.subtype
            self._usage.record_turn()
            self._usage.flush()
        else:
            assert_never(event)

    def _persist_usage(self, usage: SessionUsage) -> None:
        """把用量账本全量写回 metadata.usage 并落盘（best-effort）。

        与 `_persist_model` 同口径：磁盘写失败只打 warning 并抛给
        `UsageTracker` 保留脏标记稍后重试——live 账本已经生效，改不了任何
        请求结果。**任何**失败都在这里带会话 id 留痕（tracker 的 except 只
        保留重试标记，不重复记日志）。
        """
        self._metadata.usage = usage
        try:
            self._save_metadata(list_changed=False)
        except Exception as e:
            log.warning(
                f"Session {self._session_id}: usage not persisted ({e}); will retry"
            )
            raise

    @property
    def persisted_thinking(self) -> bool | None:
        """记录在案的 thinking 开关（None = 无记录，跟随 provider 配置）。

        fork 快照（`SessionManager.fork_session`）取**记录**而非 live 派生值：
        派生默认（如 anthropic 未配置 thinking 时的 disabled）被固化进子会话
        记录后，会变成源会话请求体里不存在的显式配置——前缀身份被破坏，
        跨协议切模型时还会把一种协议的默认值贴到另一种协议上。
        """
        return self._metadata.thinking

    @property
    def persisted_reasoning_effort(self) -> str | None:
        """记录在案的推理力度（None = 无记录，跟随 provider 配置）。"""
        return self._metadata.reasoning_effort

    # ── metadata 管理 ──────────────────────────────

    def initialize_creation(
        self,
        *,
        parent_session_id: str | None,
        tags: TagMutation,
        agent_override: AgentOverride | None,
        thinking: bool | None,
        title: str | None,
    ) -> SessionCreation:
        """在注册前执行创建 hook，原子保存参数与 hook 写入的元数据。

        ``title`` 是**创建即带名**（``POST /api/session/create`` 的 ``title``）：
        与血缘 / 标签同一次 ``_save_metadata()`` 落盘，因此不会出现"会话已经能被
        ``wing ps`` 看见、名字还是首条消息切片"的窗口。写在 ``before_session_start``
        **之前**——hook 因此看得到标题，并可用常规 setter（:meth:`set_title`）覆盖。
        """
        if self._initializing_metadata or self.on_list_change is not None:
            raise RuntimeError("session creation is already in progress or registered")
        self._initializing_metadata = True
        try:
            self._metadata.parent_session_id = parent_session_id
            if title is not None:
                self._metadata.session_name = title
            self._metadata.tags = tags.tags or None
            self._metadata.tag_meta = tags.tag_meta or None
            if agent_override is not None:
                self.apply_agent_override(agent_override)
            if thinking is not None:
                self.set_thinking(thinking)
            hooks.invoke("before_session_start", self)
            self.sync_append_system_prompt()
        finally:
            self._initializing_metadata = False

        creation = SessionCreation(
            created_at=datetime.now(),
            workspace=self.session_workspace,
            template_name=self.template_name,
            model_id=self.model_id,
        )
        if self._detached:
            raise RuntimeError("session detached during creation")
        self._metadata.creation = creation
        self._save_metadata()
        return creation

    def _list_changed(self) -> None:
        if self.on_list_change is not None:
            self.on_list_change(self._session_id)

    def _save_metadata(
        self, *, list_changed: bool = True, title: str | None = None
    ) -> None:
        """保存元数据。title 为 None 时保留原标题，否则先保存候选副本再更新内存。

        创建钩子中仅暂存标题，初始化结束时统一保存。摘除后仅更新本对象。
        这两种情况下都不在此处通知列表。
        """
        if self._detached:
            log.warning(
                f"Session {self._session_id}: metadata write skipped (detached)"
            )
            persist = False
        else:
            persist = not self._initializing_metadata
        if persist:
            metadata = self._metadata
            if title is not None:
                metadata = metadata.model_copy(update={"session_name": title})
            self._store.save_metadata(self._session_id, metadata)
        # 写入成功后、通知列表前才发布新标题，避免失败的改名被后续打标写回。
        if title is not None:
            self._metadata.session_name = title
        if not persist:
            return
        completion = (self._metadata.last_turn_end, self._metadata.last_turn_subtype)
        if list_changed or completion != self._saved_completion:
            self._saved_completion = completion
            self._list_changed()

    def set_title(self, title: str) -> None:
        """设置并保存 session 标题。

        保存失败时保留原标题。列表通知在提交后执行，回调异常会传给调用方，
        此时更新请求可能报错，但已写入并发布的标题不会回滚。

        Raises:
            ValueError: 标题不可编码为 UTF-8（落盘就会炸，且失败路径不留半份记录）
        """
        require_utf8(title, field="session title")
        self._save_metadata(title=title)

    def apply_tag_ops(
        self, *, add: Iterable[str] = (), remove: Iterable[str] = ()
    ) -> TagMutation:
        """原子应用标签增删（幂等，无实际变化不写入）。

        打标时间随变更一并维护（新增记时间、移除删记录）——整条 metadata
        一次落盘，两个字段不会各自漂移。

        Raises:
            ValueError: 标签非法（校验在 ``session.tags`` 统一执行）
        """
        mutation = apply_tag_ops(
            self._metadata.tags,
            add=add,
            remove=remove,
            meta=self._metadata.tag_meta,
        )
        if mutation.added or mutation.removed:
            previous_tags, previous_meta = self._metadata.tags, self._metadata.tag_meta
            self._metadata.tags = mutation.tags or None
            self._metadata.tag_meta = mutation.tag_meta or None
            try:
                self._save_metadata()
            except (OSError, UnicodeEncodeError):
                self._metadata.tags, self._metadata.tag_meta = (
                    previous_tags,
                    previous_meta,
                )
                raise
        return mutation

    async def update_state(
        self,
        *,
        model_id: str | None = None,
        template: "AgentTemplate | None" = None,
        title: str | None = None,
        thinking: bool | None = None,
        reasoning_effort: str | None = None,
        yolo: bool | None = None,
        workspace: str | None = None,
        tools: list[str] | None = None,
    ) -> None:
        """更新 session 状态。按 template → model → tools → title → thinking → effort → yolo → workspace 顺序执行。

        整段 mutation 持 `_state_lock`（issue #339）：并发两次 `update_state` 串行
        成「按到达顺序依次生效」，`{agent: X}` 与 `{model_id: Y}` 并发时模型变更
        也不会落在被换掉的旧 agent 上。校验段全在锁外（纯函数、无副作用），排队
        不改变「任何字段非法在 mutation 之前退出」。模板切换走不持锁的
        `_switch_template`（本方法已持锁，`asyncio.Lock` 不可重入）。

        Raises:
            RuntimeError: 会话已关闭 / 已摘除（`_require_writable`）——那时的状态
                写只会被静默丢弃，不能返回成功

        Args:
            model_id: 切换模型（引用词 = providers[].models 的 id；未命中 raise）
            template: 切换 agent 模板（None 表示不切换）
            title: 设置标题
            thinking: 开关 thinking 模式
            reasoning_effort: 推理力度
            yolo: 开关 yolo 模式
            workspace: 切换工作目录
            tools: 切换工具集（全量替换，ref 格式）
        """
        # 纯校验：任何字段非法在 mutation 之前退出，避免部分应用
        if tools is not None:
            validate_tool_refs(tools)
        # 文本字段的可编码性：model_id / effort 先写内存态、再落 metadata 与 LLM 请求体——非 UTF-8（孤立代理
        # 字符）会让 `_persist_model` 在 `encode("utf-8")` 处抛错，而那时**内存态已被污染**（此后 `/info`
        # 序列化就炸）。拦在 mutation 之前：不可编码的输入等价于"没发生过"。
        if model_id is not None:
            require_utf8(model_id, field="model_id")
        if reasoning_effort is not None:
            require_utf8(reasoning_effort, field="reasoning_effort")
        # id 查表同样前置（`_apply_model` 内仍会查一次，二次查表无副作用）：mutation 是**有序**的（template
        # → model → …），未命中的 model_id 必须与其它非法字段同价——否则会先切模板、落盘三元组，
        # 再在 `_apply_model` 处 raise：错误响应 + 已生效的变更同时出现。
        if model_id is not None:
            get_config().require_model(model_id)

        async with self._state_lock:
            # 校验段之后、第一次 mutation 之前：拿锁的这段时间里会话可能已被
            # 摘除 / 关闭（见 `_require_writable`）。
            self._require_writable()
            if template is not None:
                await self._switch_template(template)

            if model_id is not None:
                self._apply_model(model_id)

            if tools is not None:
                self.agent.set_tools(tools)
                self._record_state(tools=list(tools))

            if title is not None:
                self.set_title(title)

            if thinking is not None:
                self.set_thinking(thinking)

            if reasoning_effort is not None:
                self.agent.set_reasoning_effort(reasoning_effort)
                self._record_state(reasoning_effort=reasoning_effort)

            if yolo is not None:
                self.agent.set_yolo(yolo)
                self._record_state(yolo=yolo)

            if workspace is not None:
                self.set_workspace(workspace)

    def set_thinking(self, thinking: bool) -> None:
        """设置会话级 thinking 并记录显式覆盖。"""
        self.agent.set_thinking(thinking)
        self._record_state(thinking=thinking)

    def _record_state(self, **fields: object) -> None:
        """把显式动作产生的会话状态写进 metadata 并落盘。

        保存的是整个 metadata 模型（幂等）；字段一律来自「用户显式动作 /
        创建 override / fork 快照」——绝不在普通请求路径上顺手快照，避免把
        模板/配置默认值固化成记录、挡住未来的配置变更。

        落盘是 best-effort（与 _persist_model 同口径）：live 状态已经生效，
        把一次磁盘写失败变成 500 只会制造新的前后端错位；最坏退化是本次
        进程内正确、重启后跟随模板/配置默认。**不可编码为 UTF-8 的值**
        （hook 注入的文本 / 配置里的非法转义）与"写不进去"同价：写盘必然
        失败，没有重试余地。
        """
        for name, value in fields.items():
            setattr(self._metadata, name, value)
        try:
            self._save_metadata(list_changed=False)
        except (OSError, UnicodeEncodeError) as e:
            log.warning(f"Session {self._session_id}: state not persisted ({e})")

    def sync_tools_record(self) -> None:
        """把**当前生效**的工具集快照进 metadata 并落盘（fork 专用）。

        fork 记录的是源会话的 live refs，但按 ref 还原可能降级（远程工具宿主
        断连后 registry 里已无该 ref）：记录与 live 不一致会让子会话重启后
        tools 声明凭空变化——正是本次要消灭的"重建后前缀漂移"。fork 构造完
        子会话后调用本方法，把记录对齐到实际生效集合。
        """
        self._record_state(tools=tool_refs(self._agent.tools))

    def sync_append_system_prompt(self) -> None:
        """把 CM 当前 append_system_prompt 快照进 metadata 并落盘。

        创建及 fork 在 before_session_start hook 跑完后调用，以便之后重建 CM
        时复现同一系统提示词。
        与记录相同（含同为 None）时跳过，不产生写噪声。
        """
        value = self._context_manager.append_system_prompt or None
        if value == self._metadata.append_system_prompt:
            return
        self._record_state(append_system_prompt=value)

    def _apply_model(self, model_id: str) -> None:
        """按引用词切换模型（含 provider 随映射而来的切换）。

        单键查表：命中即 `agent.set_model(ref.name, ref.provider_name)` 并记下
        `_model_id`；**未命中 raise**（C7 文案，`Config.require_model`）——先查
        后改，状态零变化。Session 与 agent 都不持有 provider 实例：实例归共享池，
        agent 只记 name（切回同名解析到同一实例，无创建 / 关闭动作）。

        切换成功后把生效的 (model_id, provider, name) 三元组记入 metadata 并
        落盘——这是显式模型动作的落盘点，也是模型选择跨进程重启的唯一恢复来源。

        会话级开关（thinking / reasoning_effort）住 agent、与 provider 实例
        无关，跨 provider 切换天然保留（不存在实例更替导致的状态归零）；
        agent 级状态（yolo / max_turns）同样不随切换变化。
        """
        ref = get_config().require_model(model_id)
        self.agent.set_model(ref.name, ref.provider_name)
        self._model_id = ref.id
        self._persist_model()

    def _persist_model(self) -> None:
        """把模型身份三元组 (model_id, provider_name, model_name) 记入 metadata 并落盘。

        三元组一次写全（不落半写记录：读取侧对 id 解析不出的记录按快照恢复，并经
        `Config.identify` 反查能补到的 id）。model_id 是引用词，provider_name /
        model_name 是此刻的运行期事实快照。保存的是整个 metadata，因此调用方
        （如 switch_template）设置的其他字段（template_name 等）随同一次写入落盘。

        落盘是 best-effort：写失败（disk full / 只读挂载 / 权限）只打 warning，
        不让 OSError 穿出去——切换已经生效，把请求变成 500 只会制造一次新的
        前后端错位（agent 在新模型上跑、前端以为失败）。最坏退化成本次进程内
        正确、重启后回模板默认。不可编码为 UTF-8 的模型名（配置里的非法转义 /
        远端工具宿主注册的名字）同样是"写不进去"，一并按 best-effort 处理。
        """
        self._metadata.model_id = self._model_id
        self._metadata.model_name = self.agent.model
        self._metadata.provider_name = self.agent.provider_name
        try:
            self._save_metadata()
        except (OSError, UnicodeEncodeError) as e:
            log.warning(
                f"Session {self._session_id}: model record not persisted ({e}); "
                "switch stays in effect for this process"
            )
            # 已加载会话按 agent 的生效模型投影。
            self._list_changed()

    # ── 持久状态还原（构造时统一应用）─────────────

    def _restore_persisted_state(self) -> None:
        """把 metadata 记录的会话状态应用到 agent / CM（构造时统一调用）。

        覆盖 resume、fork 子会话构造、带 session_id 的磁盘恢复三条路径——
        「重建 agent = 从磁盘复现请求前缀」，这是 KV cache 跨重启存活的前提。
        全字段「记录存在才应用」：缺失视为无记录，跟随模板/配置默认，绝不
        把默认值固化成记录。

        顺序：提示词 → 工具 → 模型 → 动态开关。模型排在开关之前：请求首次
        发起前所有状态就位（开关住 agent、与 provider 实例无关，顺序不敏感，
        保持"模型先行"以对齐历史语义）。
        """
        self._restore_persisted_prompt()
        self._restore_persisted_tools()
        self._restore_persisted_model()
        self._restore_persisted_agent_options()

    def _restore_persisted_prompt(self) -> None:
        """还原基础系统提示词替换与追加系统提示词。"""
        cm = self._context_manager
        if self._metadata.system_prompt is not None:
            cm.setin_system_prompt = self._metadata.system_prompt
        if self._metadata.append_system_prompt:
            cm.append_system_prompt = self._metadata.append_system_prompt

    def _restore_persisted_tools(self) -> None:
        """按记录还原可执行工具集（尽力而为）。

        ref 可能因远程宿主未连接 / 配置变更而失效：逐个解析、失效的跳过并
        告警；非空记录全部失效或绑定失败时保持模板工具集（宁可多给，不可
        裸奔——远程工具与动态工具切换尚无系统化设计，先按最简单语义处理）。

        `None`（无记录）与 `[]`（显式清空工具集）语义不同：后者是用户的
        显式动作，必须原样还原。
        """
        refs = self._metadata.tools
        if refs is None:
            return
        from wing.tool_registry import tool_registry

        resolved = [ref for ref in refs if tool_registry.resolve(ref) is not None]
        missing = [ref for ref in refs if ref not in resolved]
        if missing:
            log.warning(
                f"Session {self._session_id}: {len(missing)} recorded tool(s) "
                f"no longer resolvable, skipped: {missing}"
            )
        if refs and not resolved:
            log.warning(
                f"Session {self._session_id}: no recorded tool resolves; "
                "keeping template tools"
            )
            return
        # 还原 = 重建 agent：声明集复位为未初始化，set_tools 走 init 冷路径
        # （声明集直接跟随可执行集）——绝不触发热切换的 reminder 注入（那条
        # 消息在重启前的链里不存在，会碎掉请求前缀）。
        self._context_manager.reset_declared_tools()
        try:
            self._agent.set_tools(resolved)
        except ValueError as e:
            log.warning(
                f"Session {self._session_id}: cannot restore recorded tools ({e}); "
                "keeping template tools"
            )

    def _restore_persisted_agent_options(self) -> None:
        """还原 agent 级开关与限额（构造路径专用；无记录即跟随模板/配置）。

        thinking / reasoning_effort 现在也是 agent 级状态（provider 无状态化：
        实例不再承载会话开关），与 yolo / max_turns 同口径——「记录存在才应用，
        缺失跟随模板/配置默认」，绝不把派生默认固化成记录。
        """
        m = self._metadata
        if m.thinking is not None:
            self._agent.set_thinking(m.thinking)
        if m.reasoning_effort is not None:
            self._agent.set_reasoning_effort(m.reasoning_effort)
        if m.yolo is not None:
            self._agent.set_yolo(m.yolo)
        if m.max_turns is not None:
            self._agent.set_max_turns(m.max_turns)

    def _restore_persisted_model(self) -> None:
        """应用记录模型，仅在解析到 id 且绑定有变化时对齐 metadata。

        解析不到 id 时保留原记录：记录里的 id 与快照可供配置修复后再恢复。
        """
        m = self._metadata
        recorded = resolve_recorded_model(m, get_config())
        if isinstance(recorded, UnavailableSnapshotProvider):
            log.warning(
                f"Session {self._session_id}: cannot restore model "
                f"'{m.model_name}' on provider '{m.provider_name}' ({recorded.detail}); "
                "falling back to template default (record kept)"
            )
            return
        if recorded is None:
            return

        self.agent.set_model(recorded.model_name, recorded.provider_name)
        self._model_id = recorded.model_id
        if recorded.source == "id":
            log.info(
                f"Session {self._session_id}: restored model id "
                f"'{recorded.model_id}' → '{recorded.model_name}' "
                f"(provider '{recorded.provider_name}')"
            )
        else:
            if m.model_id is not None:
                log.warning(
                    f"Session {self._session_id}: recorded model id "
                    f"'{m.model_id}' is not in config; restoring recorded "
                    f"snapshot '{m.model_name}' (provider '{m.provider_name}')"
                )
            if self._model_id is None:
                log.warning(
                    f"Session {self._session_id}: recorded model "
                    f"'{m.model_name}' is not declared by provider "
                    f"'{m.provider_name}' (no model id backfilled); "
                    "restoring anyway"
                )
            log.info(
                f"Session {self._session_id}: restored model '{m.model_name}' "
                f"(provider '{m.provider_name}')"
                + (
                    f"; backfilled model id '{self._model_id}'"
                    if self._model_id is not None
                    else "; no id backfilled"
                )
            )

        if self._model_id is not None and (
            self._model_id,
            self.agent.provider_name,
            self.agent.model,
        ) != (m.model_id, m.provider_name, m.model_name):
            log.info(
                f"Session {self._session_id}: aligning persisted model record to "
                f"(id='{self._model_id}', provider='{self.agent.provider_name}', "
                f"name='{self.agent.model}')"
            )
            self._persist_model()

    # ── 第一条消息 metadata 写入 ──────────────────

    def _check_first_message_metadata(
        self, content: str, sender: MessageSender | None
    ) -> None:
        """首条可用的用户文本设置标题（仅变更模型，不落盘）。

        跳过唤醒、系统提醒和压缩节点。

        判断条件是 metadata.session_name 为 None（而非存储中是否存在记录）——
        fork 产生的 session 已有 metadata（forked_from 等），但标题仍为空，
        应正常获得自动标题，且保存时不会覆盖其他字段（模型整体保存）。

        取法只有一份实现（:func:`wing.store.title_line`）：**第一条非空行 → 折叠
        空白 → 截 100 字符**。多行提示词模板因此不再把整段模板切片当名字。

        空 content（纯图消息：内容全在 media）与全空白 content **都不写标题**：
        ``title_line`` 返回 None 时保持 ``session_name is None`` —— 写进空串会让
        `session_name is not None` 永久挡住后续文本消息的自动标题。

        ``post`` 随后将标题和互动时间一起保存。
        """
        if (
            self._metadata.session_name is not None
            or not content
            or sender in NON_USER_TEXT_SENDERS
        ):
            return
        title = title_line(content)
        if title is not None:
            self._metadata.session_name = title

    async def post(
        self,
        content: str,
        request_id: str | None = None,
        tool_call_id: str | None = None,
        media: list[MediaRef] | None = None,
        origin_session_id: str | None = None,
        *,
        sender: MessageSender | None = None,
    ) -> None:
        """投递用户消息。

        普通输入可设置会话标题。普通输入和定向 Ask 回复均在转发前更新互动时间。
        media 非空时消息携带媒体引用（字节在会话媒体目录；引用已由
        ``SessionManager._post`` 校验可兑现）。来源会话 id 可以是客户端声明或
        wake 触发源，随内部 ``sender`` 覆盖值透传给 agent。

        每条消息都会保存 ``last_interaction``，供列表排序和归档使用。
        UTF-8 校验先于元数据更新。

        Raises:
            ValueError: 正文不可编码为 UTF-8（它在首条消息时会成为标题，也会进
                LLM 请求体——两处都在 ``encode("utf-8")`` 处炸）
        """
        # SessionManager._post 的 waiter 准入与 Inbox.resolve 必须在同一事件循环轮次（期间挂起会让 waiter 先失效，
        # 被拒的答复已改 metadata）。require_utf8 与 _post 的送达 ack 前预检重复但保留：它守紧随其后的 metadata
        # 改写与落盘——不可编码的正文必须在写盘之前失败。
        validate_message_sender(sender)
        require_utf8(content, field="message content")
        previous_title = self._metadata.session_name
        previous_interaction = self._metadata.last_interaction
        if tool_call_id is None:
            self._check_first_message_metadata(content, sender)
        self._metadata.last_interaction = datetime.now().isoformat()
        try:
            self._save_metadata()
        except BaseException:
            self._metadata.session_name = previous_title
            self._metadata.last_interaction = previous_interaction
            raise
        await self._agent.post(
            content,
            request_id=request_id,
            tool_call_id=tool_call_id,
            media=media,
            origin_session_id=origin_session_id,
            sender=sender,
        )
