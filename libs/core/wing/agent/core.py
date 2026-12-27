# wing/agent/core.py
"""WingAgent — 瘦壳：组装 + 对外接口 + worker 生命周期。

实现 ToolContext Protocol，供工具侧通过窄接口访问 agent 能力。
内部编排委托给 ReActLoop / ToolExecutor / AgentEventSink / Inbox。
"""

from __future__ import annotations

import asyncio
import functools
import inspect
import time
import uuid
from collections.abc import Callable
from contextlib import nullcontext
from datetime import datetime, timezone
from pathlib import Path
from typing import TYPE_CHECKING, Any

from wing.common.logger import log
from wing.config import (
    ModelCapabilities,
    ModelSpec,
    get_config,
    resolve_model_capabilities,
    resolve_model_display_name,
)
from wing.event import (
    ASK_CANCEL_TOKEN,
    AskEndState,
    AskEvent,
    AskSettledEvent,
    InterruptedEvent,
    NoticeEvent,
    ToolExecutionTiming,
    WingEvent,
)
from wing.provider import RequestOptions
from wing.provider.base import ModelProvider
from wing.provider.pool import get_provider
from wing.schema import (
    CacheProbe,
    HistoryMessage,
    MediaRef,
    Message,
    MessageSender,
    Tool,
)
from wing.telemetry.errors import record_error

from .aside import AsideChannel
from .diagnostics import _worker_frames
from .dream import Dreaming, DreamSettings
from .event_sink import AgentEventSink
from .inbox import Inbox, InputRequestIds
from .react_loop import ReActLoop
from .tool_executor import ToolExecutor, _current_tool_call_id

if TYPE_CHECKING:
    from wing.memory.service import MemoryService
    from wing.aside import AsideResult, AsideSpec
    from wing.event import PendingUserMessage
    from wing.media import MediaAccess


# ── 打断收口阶梯 ──
# 取消可能被吸收（CancelledError 未投递）：可重投的等待再 cancel 会重新投递，线程池 future 只能挂账——故收口
# 有界（单次等待盖过 `_INTERRUPT_GATHER_TIMEOUT`；最坏 `_INTERRUPT_WAIT_SECONDS × _INTERRUPT_MAX_CANCELS`）。
_INTERRUPT_WAIT_SECONDS = 6.0
_INTERRUPT_MAX_CANCELS = 3


class SessionBusyError(RuntimeError):
    """会话不空闲 / 已有独占操作在飞——该操作被拒绝（而不是排队等待）。

    **刻意是 ``RuntimeError`` 的子类**：网关把它单独映射成 409（客户端据此给出
    "先中断再压缩"这类可行动提示），而把 ``RuntimeError`` 当"操作失败"的调用方
    （runtime 的其它入口、未来的进程内消费者）仍能照旧捕获。不是 ``LookupError``
    ——会话明明在场。
    """


def _find_model_spec(provider_name: str, model: str) -> ModelSpec | None:
    """按 (provider, 调用名) 查目录里的模型声明；provider 已从配置移除时返回 None。

    目录数据一律从 ``get_config()`` 读（模型级窗口 / 能力的唯一来源；provider
    池按设计不持有第二份目录快照）——切换目标不可查时不拦切换、也不改阈值。
    """
    provider_cfg = get_config().find_provider(provider_name)
    return provider_cfg.find_model(model) if provider_cfg is not None else None


class WingAgent:
    """Agent 核心——组装各部件，提供对外接口。

    provider 实例不归 agent 持有：只记 name，经共享池实时解析
    （``wing.provider.pool``）——reload 换新后自动拿到新实例。会话级
    LLM 调用参数（thinking / reasoning_effort 开关）住在本类，经
    `request_options()` 在每次调用时注入 provider。
    """

    def __init__(
        self,
        model: str,
        provider_name: str,
        context_manager: Any,  # ContextManager（避免循环导入）
        stream: bool = False,
        tools: list[Tool] | None = None,
        max_turns: int | None = None,
        yolo: bool | None = None,
        media: MediaAccess | None = None,
        input_request_ids: InputRequestIds | None = None,
        memory: MemoryService | None = None,
        dream_settings: DreamSettings | None = None,
    ) -> None:
        self.memory = memory
        self.model = model
        self._provider_name = provider_name
        self.context_manager = context_manager
        self.stream = stream
        """主调用是否流式（I1：旁路必须与主调用相同，所以它是会话事实而不是机制常量）。"""
        self._media = media
        """会话媒体读写窄接口（工具写图 / provider 序列化读图）。

        为 None 表示该 agent 没有媒体存储（测试构造的裸 agent）——工具侧
        必须据此安全拒绝（不得假定可用）。"""

        # 会话级模型开关（provider 无状态化后住在本类；None = 跟随 provider
        # 配置默认）。per-call 经 request_options() 注入——绝不落在共享实例上。
        self._thinking: bool | None = None
        self._reasoning_effort: str | None = None

        # ── 内部部件组装 ──
        # 运行状态从轮次与 waiter 推导。两处变更完成后同步通知 Session。
        self.on_status_change: Callable[[], None] | None = None
        self._inbox = Inbox(input_request_ids)
        self._sink = AgentEventSink(
            session_id=self.session_id,
            append_event=context_manager.append_event,
        )
        self.context_manager.on_background_compaction_failure = (
            self._notice_background_compaction_failure
        )
        self._executor = ToolExecutor(self._sink)
        self._loop = ReActLoop(
            tool_executor=self._executor,
            sink=self._sink,
            context_manager=context_manager,
            inbox=self._inbox,
            current_model=lambda: self.model,
            current_provider=lambda: self.model_provider,
            current_tools=lambda: self.tools,
            current_options=self.request_options,
            current_cwd=lambda: self.cwd,
            stream=stream,
            set_working=self._set_working,
        )

        # ── 工具集 ──
        self._tools: dict[str, Tool] = self._bind_tools(tools or [])
        self._executor.set_tools(self._tools)
        self.context_manager.on_tools_changed(self.tools)

        # ── 配置 ──
        self._yolo: bool = yolo if yolo is not None else get_config().yolo
        self._cwd: Path | None = None
        self._loop.max_turns = max_turns

        # ── Interrupt hooks ──
        self._interrupt_hooks: dict[str, Callable[[], None]] = {}

        # ── Worker 生命周期 ──
        # 当前 turn 的开始时刻（UTC）——working 期间有效，供 resume 的 SyncSessionEvent.turn_started_at 取值
        # （前端据此恢复已耗时而非从 resume 时刻重算）。
        self._turn_started_at: datetime | None = None
        self._interrupt_lock = asyncio.Lock()
        # shutdown 是一次性的终局：置位后终局续期（见 `_on_worker_done` /
        # `_arm_worker_renewal`）与 interrupt 的直接重建都不再发生——"逐出后
        # 又被复活"必须不可能。
        self._closing: bool = False
        # 在飞的手动压缩（会话级独占操作，见 `compact`）。它持有 inbox 取出口闸门，
        # 期间 worker 取不到任何输入；interrupt / shutdown 据此取消它。
        self._compact_task: asyncio.Task[tuple[int, int]] | None = None
        # 旁路调用（`/btw` 的机制面）：与 turn 正交、不走 inbox、不写链。构造参数全是
        # 零参 callable / 只读面——旁路取的是**调用入口**那一刻的会话事实。
        self._aside = AsideChannel(
            session_id=self.session_id,
            context_manager=context_manager,
            sink=self._sink,
            model=lambda: self.model,
            provider_name=lambda: self.provider_name,
            provider=get_provider,
            options=self.request_options,
            stream=lambda: self.stream,
            closing=lambda: self.closing,
        )
        self._dream = (
            Dreaming(self, self._loop, self._aside, memory, dream_settings)
            if memory is not None and dream_settings is not None
            else None
        )
        self._worker = self._spawn_worker()

    # ── ToolContext Protocol 实现 ──

    @property
    def session_id(self) -> str:
        return self.context_manager.id

    @property
    def media(self) -> MediaAccess | None:
        """会话媒体读写窄接口（工具经 ctx.media 写图；None = 无媒体存储）。"""
        return self._media

    @property
    def capabilities(self) -> ModelCapabilities:
        """当前模型的能力声明（实时解析，跟随 /model 切换）。

        无缓存：模型名是 agent 状态（self.model），声明是 provider 配置事实
        （model_provider.config）——两者各自单所有者，交给纯函数合成即可。
        """
        return resolve_model_capabilities(self.model_provider.config, self.model)

    @property
    def model_display_name(self) -> str | None:
        """按当前配置投影展示名，未声明时返回 None。

        与冷会话列表共用声明侧解析，provider 实例的构建和退场不影响展示名。
        """
        provider_cfg = get_config().find_provider(self._provider_name)
        return resolve_model_display_name(provider_cfg, self.model)

    @property
    def yolo(self) -> bool:
        return self._yolo

    @property
    def cwd(self) -> Path | None:
        return self._cwd

    def set_yolo(self, value: bool) -> None:
        self._yolo = value

    def set_cwd(self, path: Path | None) -> None:
        self._cwd = path

    async def ask_feedback(self, event: AskEvent, timeout: float) -> str:
        """Emit Ask 事件并等待用户按 tool_call_id 定向回复。

        所有 ask（AskUserQuestion 与 Bash 危险命令确认）的唯一漏斗，因此也是**结算
        记录的唯一发射点**：每条退出路径（正常答复 / 取消 / 超时 / 打断）恰好落下一条
        同 id 的 :class:`AskSettledEvent`（见 :meth:`_settle_ask`）。

        结算在注销 waiter **之后**发：先注销，``pending_ask_ids`` 才不再包含该 id
        ——否则重放会同时下发 pending 与结算两条，前端多画一张活卡。
        """
        tool_call_id = _current_tool_call_id.get() or uuid.uuid4().hex
        event.tool_call_id = tool_call_id
        if event.session_id is None:
            event.session_id = self.session_id
        self.emit(event)

        previous = self.status
        future = self._inbox.register_waiter(tool_call_id)
        self._notify_status(previous)
        settlement: tuple[AskEndState, str | None] | None = None
        try:
            answer: str = await asyncio.wait_for(future, timeout=timeout)
        except asyncio.TimeoutError:
            settlement = ("expired", None)
            raise
        except BaseException as error:
            # 中断（CancelledError）与任何其它异常都是同一件事：这次 ask 没有答复就
            # 结束了（结算态词表里没有"内部错误"，也不该有）。发射在下面的 finally
            # 里——它没有 await 点，取消不会在发射中途重投递，teardown 期间链仍可写。
            if isinstance(error, asyncio.CancelledError):
                log.info(
                    f"ask_feedback: ask interrupted before an answer "
                    f"(session={self.session_id} tool_call_id={tool_call_id})"
                )
            else:
                # 不是取消却也不是超时：内部 bug / 意外异常。结算按 interrupted 记账，
                # 但必须把原始异常与栈留在这里——ask 这一层吞掉它就彻底隐身了。
                log.error(
                    f"ask_feedback: ask ended by an unexpected {type(error).__name__} "
                    f"(session={self.session_id} tool_call_id={tool_call_id}): {error}",
                    exc_info=True,
                )
            settlement = ("interrupted", None)
            raise
        else:
            if answer.strip() == ASK_CANCEL_TOKEN:
                settlement = ("cancelled", None)
            else:
                settlement = ("answered", answer)
            return answer
        finally:
            previous = self.status
            self._inbox.unregister_waiter(tool_call_id)
            if settlement is not None:
                self._settle_ask(event, *settlement)
            self._notify_status(previous)

    def _settle_ask(
        self, event: AskEvent, state: AskEndState, answer: str | None = None
    ) -> None:
        """为一次 ask 轮次落下结算记录（与它的 ``ask`` 记录成对）。

        结算记录自包含：同 `tool_call_id`、同 `questions`（pydantic 校验会重建这份
        列表），外加权威 `state` / `answer`——前端只凭这一条就能渲染问题与答案。
        ``ask`` 记录不被改写（append-only：它是"当时确实提问了"的事实）。

        走 sink 的降级窗口：结算是"这次 ask 怎么收场"的**报告**，而它报告的结果
        （返回给工具的答复 / 重新抛出的原始异常）才是事实——落盘失败绝不能改写
        后者（`answered` 时把答复变成工具错误，`interrupted` 时把原始异常换成
        落盘错误）。代价与其它上报路径相同：磁盘上没有这条记录，日志里有一条 ERROR。
        """
        settled = AskSettledEvent(
            session_id=event.session_id,
            tool_call_id=event.tool_call_id,
            questions=event.questions,
            state=state,
            answer=answer,
        )
        with self._sink.best_effort():
            self.emit(settled)

    def _notice_background_compaction_failure(self) -> None:
        with self._sink.best_effort():
            self.emit(
                NoticeEvent(
                    level="warning", message="后台上下文压缩失败，当前上下文已保留。"
                )
            )

    def emit(self, event: WingEvent) -> None:
        """通过 EventBus 广播事件（工具侧 emit 入口）。

        路由到 sink 的统一分流路径：persist=true 即时落盘进链，
        persist=false 纯广播（不落盘、不缓冲）——与 react loop 事件同一出口，
        不存在绕过 sink 的直连 event_bus。
        """
        self._sink.emit(event)

    def register_interrupt_hook(self, hook: Callable[[], None]) -> str:
        """注册 interrupt hook（如杀子进程），返回注销用 id。"""
        hook_id = uuid.uuid4().hex
        self._interrupt_hooks[hook_id] = hook
        return hook_id

    def unregister_interrupt_hook(self, hook_id: str) -> None:
        self._interrupt_hooks.pop(hook_id, None)

    # ── 对外接口 ──

    @property
    def input_request_ids(self) -> InputRequestIds:
        return self._inbox.input_request_ids

    def require_input_id_available(self, request_id: str | None) -> None:
        self.input_request_ids.require_available(request_id)

    def require_feedback_waiter(self, tool_call_id: str) -> None:
        self._inbox.require_feedback_waiter(tool_call_id)

    @property
    def has_pending_input(self) -> bool:
        """inbox 里是否有待处理输入（已投递、worker 尚未取走）。"""
        return self._inbox.has_pending

    def pending_user_messages(self) -> list[PendingUserMessage]:
        return self._loop.pending_user_messages()

    @property
    def preparing_input(self) -> bool:
        return self._loop.preparing_input

    @property
    def tools(self) -> list[Tool]:
        """当前可执行工具集（排序快照）。"""
        return sorted(self._tools.values(), key=lambda t: t.effective_llm_name)

    @property
    def sink(self) -> AgentEventSink:
        """事件发射出口（供 runtime / 工具侧发射事件）。"""
        return self._sink

    @property
    def turn_started_at(self) -> datetime | None:
        """当前 turn 的开始时刻（UTC）；无进行中 turn 时为 None。"""
        return self._turn_started_at

    def tool_execution_timings(self) -> dict[str, ToolExecutionTiming]:
        return self._executor.tool_execution_timings()

    def uncommitted_message(self) -> HistoryMessage | None:
        """未提交的 assistant Message 投影（单个历史条目形状，见 HistoryMessage）。

        按需快照当前一轮的 provider accumulator（未提交内容的唯一权威），
        取**已终结**块组装为 assistant Message 再投影为前端重放形状——与
        中断补提交同源（同一个 snapshot_blocks）。无进行中轮次或无已终结
        块时返回 None。MUST NOT 缓存副本。
        """
        from wing.session import serialize_message

        acc = self._loop.current_acc
        if acc is None:
            return None
        blocks = self.model_provider.snapshot_blocks(acc)
        if not blocks:
            return None
        return serialize_message(Message(role="assistant", content_blocks=blocks))

    def uncommitted_tools(self) -> list[dict]:
        """未终结 tool 调用的原始 args 片段列表（活工具卡渲染素材）。

        按需快照当前 accumulator 的 pending 投影——每项
        `{tool_call_id, tool_name, args_fragment}`，`args_fragment` 是原始
        参数文本（后端不解析，前端经既有局部解析路径渲染）。
        """
        acc = self._loop.current_acc
        if acc is None:
            return []
        return [
            {
                "tool_call_id": v.tool_call_id,
                "tool_name": v.tool_name,
                "args_fragment": v.args_fragment,
            }
            for v in self.model_provider.pending_tool_calls(acc)
        ]

    def pending_ask_ids(self) -> set[str]:
        """仍然挂起的 ask 的 tool_call_id 集合（源自 inbox feedback waiters）。

        resume 重放据此过滤链上的**pending** AskEvent——只下发仍挂起的提问（回
        一个已失效的 pending 记录会渲染出活的 Ask 卡，用户回答进虚空）。结算记录
        （answered / cancelled / expired / interrupted）不在此列：它们一律下发。
        """
        return self._inbox.pending_ask_ids()

    @property
    def max_turns(self) -> int | None:
        return self._loop.max_turns

    @property
    def status(self) -> Any:  # SessionStatus
        """Session 运行时状态。优先级：waiting > working > idle。"""
        if self._inbox.has_waiters:
            return "waiting"
        if self._turn_started_at is not None:
            return "working"
        return "idle"

    def set_tools(self, tool_names: list[str]) -> None:
        """设置工具集——唯一变更入口。

        经 registry 重新解析为未绑定工具（不沿用旧实例的绑定闭包）。
        热切换提醒追加失败时，内存中的声明集和可执行集均保持不变。
        若抛出 HistoryWriteUncertain，重启后仍可能读到未生效的工具变更提醒。
        """
        from wing.tool_registry import tool_registry

        tools = self._bind_tools([tool_registry.require(ref) for ref in tool_names])
        self.context_manager.on_tools_changed(list(tools.values()))
        self._tools = tools
        self._executor.set_tools(tools)
        log.info(f"set_tools: {len(self._tools)} tools")

    def set_max_turns(self, max_turns: int | None) -> None:
        self._loop.max_turns = max_turns

    @property
    def provider_name(self) -> str:
        """当前 provider name（实例经共享池按 name 实时解析）。"""
        return self._provider_name

    @property
    def model_provider(self) -> ModelProvider:
        """当前共享 provider 实例（池解析；reload 换新后自动可见）。

        provider 生命周期归池——agent 不做也不该做关闭动作。
        """
        return get_provider(self._provider_name)

    def set_model(self, model: str, provider_name: str | None = None) -> None:
        """切换模型（必要时切 provider name）。

        model 只由 WingAgent 持有（唯一存储）；provider 只记 name、实例经
        共享池解析。先校验目标 name 可解析再落状态——失败不留半截切换。
        ReActLoop / ToolExecutor 不存储 model——经注入取值器与调用点传参
        获取，无需传播。

        生效窗口 / 压缩保留区随目标模型的声明重绑定（模型级是唯一配置来源）；
        目标模型未声明（id 已从配置删除的恢复路径 / provider 已移除）时保持现值。
        """
        if provider_name is not None and provider_name != self._provider_name:
            get_provider(provider_name)  # 校验（不可解析 → raise，状态不变）
        target_provider = (
            provider_name if provider_name is not None else self._provider_name
        )
        spec = _find_model_spec(target_provider, model)
        if spec is not None:
            compactor = self.context_manager.compactor
            if compactor is not None:
                compactor.set_window(
                    spec.context_window_tokens, spec.keep_recent_tokens
                )
        if provider_name is not None:
            self._provider_name = provider_name
        self.model = model

    def set_reasoning_effort(self, effort: str | None) -> None:
        """设置会话级推理力度覆盖（None = 跟随 provider 配置默认）。"""
        self._reasoning_effort = effort

    @property
    def reasoning_effort(self) -> str | None:
        """会话生效的推理力度：显式覆盖优先，否则 provider 配置默认。"""
        if self._reasoning_effort is not None:
            return self._reasoning_effort
        return self.model_provider.config.reasoning_effort

    def set_thinking(self, enable: bool) -> None:
        """设置会话级 thinking 覆盖（None 语义不可达：显式开关即覆盖）。"""
        self._thinking = enable

    @property
    def thinking(self) -> bool:
        """会话生效的 thinking 状态：显式覆盖优先，否则 provider 配置基线。"""
        if self._thinking is not None:
            return self._thinking
        return self.model_provider.thinking

    def request_options(self) -> RequestOptions:
        """本次模型调用的会话级参数（provider 无状态化的唯一注入点）。

        缓存亲和（session id → prompt_cache_key）、会话媒体读接口、thinking /
        reasoning_effort 覆盖——全部经这里下发；provider 实例零会话状态。

        `cache_probe` 每次调用新建：它只累积**这一次**调用的分段（provider 在
        构建 body 时写入），由 ReAct 层在 usage 帧记账消费。探针只观察不改写
        请求体：不传探针（`cache_probe=None`）的 options 让 provider 一个分段
        都不算，请求体因此逐字节相同。
        """
        return RequestOptions(
            session_id=self.session_id,
            media=self._media,
            thinking=self._thinking,
            reasoning_effort=self._reasoning_effort,
            cache_probe=CacheProbe(),
        )

    async def post(
        self,
        content: str,
        request_id: str | None = None,
        role: str = "user",
        tool_call_id: str | None = None,
        media: list[MediaRef] | None = None,
        origin_session_id: str | None = None,
        *,
        sender: MessageSender | None = None,
    ) -> None:
        """接收用户消息或 feedback。media 非空时消息携带媒体引用（字节在存储）。

        ``origin_session_id`` 是发送方自述（谁发的），只带进消息当事实——正文不动。
        """
        self.require_open()
        item = await self._inbox.post(
            content,
            request_id,
            role,
            tool_call_id,
            media=media,
            origin_session_id=origin_session_id,
            sender=sender,
        )
        if item is not None and self._dream is not None:
            self._dream.leave_idle()
        pending = item.pending_user_message() if item is not None else None
        if pending is not None:
            self._sink.user_message_queued(pending)

    @property
    def compacting(self) -> bool:
        """是否有手动压缩在飞（会话级独占操作）。"""
        return self._compact_task is not None

    @property
    def closing(self) -> bool:
        """该 agent 正在拆解（shutdown / 模板切换 / 逐出）——不再接收新输入。"""
        return self._closing

    def require_open(self) -> None:
        """还能收输入吗 —— 不能就 ``SessionBusyError``（逐字文案是协议面）。

        拒收的条件、异常与文案只有这一处：``post()`` 与 ``SessionManager._post``
        的送达 ack 前预检共用它。
        """
        if self._closing:
            raise SessionBusyError("session is replacing or shutting down its agent")

    @property
    def aside_running(self) -> bool:
        """是否有旁路调用在飞（逐出 / 归档的钉住条件之一）。"""
        return self._aside.running

    async def aside(
        self, spec: "AsideSpec", request_id: str | None = None
    ) -> "AsideResult":
        """发起一次旁路调用（复用当前请求前缀，恰好一次调用，零副作用）。

        不经 inbox、不排队、不受在飞 turn 影响（可在 turn 飞行中调用）；不写链、
        不执行工具、不改会话状态——机制只返回一个值（见 `wing.aside`）。

        Raises:
            AsideInterrupted: 等待期间被 interrupt / shutdown 取消
            AsideError: 上游失败 / 空响应 / 流未闭合
            SessionBusyError: 会话正在拆解
        """
        return await self._aside.run(spec, request_id)

    def reset_dream(self) -> None:
        if self._dream is not None:
            self._dream.reset()

    def stop_dreaming(self) -> asyncio.Task[None] | None:
        return self._dream.stop() if self._dream is not None else None

    async def compact(self, instruction: str | None = None) -> tuple[int, int]:
        """手动压缩上下文：会话级**独占**操作（唯一入口）。

        与 turn 的互斥落在两处：
        - **准入**：非 idle（在跑 turn / 等用户回答 ask）或有排队输入 → 直接拒绝，
          用户必须先把在飞的 turn 中断掉；
        - **取出口闸门**：压缩期间 `Inbox.hold()`，worker 取不到任何输入——压缩中
          到达的消息留在队列里，压缩结束才开始处理，不会与压缩赛跑。

        别的改链入口（`rewind`）由各自的入口拒绝（`WingRuntime.rewind_session`）：
        压缩拿的是窗口快照，放它进来就等于让它被收口时的 `set_tip` 静默覆盖。

        压缩只在最后一个 await 之后写链（`append_detached` / `set_tip` 之间没有挂起
        点），因此被取消（interrupt / shutdown）不会半提交。

        Returns:
            (original_tokens, compressed_tokens)

        Raises:
            SessionBusyError: 会话不空闲 / 已有压缩在飞 / 压缩被中断 / 会话正在关闭
        """
        if self.compacting:
            raise SessionBusyError("compaction already in progress")
        if self._closing:
            # 模板切换 / 逐出正在拆解本 agent：它的 shutdown 已经跑完取消，不会再
            # 收掉这里新建的 task。
            raise SessionBusyError("session is shutting down")
        if self.status != "idle":
            raise SessionBusyError(
                "session is not idle; interrupt the running turn before compacting"
            )
        if self._inbox.has_pending:
            raise SessionBusyError(
                "session has queued input; wait for it to be accepted"
            )

        self._inbox.hold()
        task = asyncio.create_task(self._run_compact(instruction))
        self._compact_task = task
        if self._dream is not None:
            self._dream.pause_idle()
        # 收口只挂在 task 的终局上（不挂在调用方的 finally）：取消可能被吸收，
        # 有界等待超时后压缩仍会写链——那时闸门与 `compacting` 必须继续持有，
        # 否则新 turn 会在它写链之前跑起来。
        task.add_done_callback(self._on_compact_finished)
        try:
            return await task
        except asyncio.CancelledError:
            current = asyncio.current_task()
            if current is None or current.cancelling() == 0:
                # 子任务被外部取消（interrupt / shutdown），本协程自身没被取消
                raise SessionBusyError("compaction interrupted") from None
            # 调用方自己被取消（客户端断连）：连带收掉子任务再走。
            await self._cancel_compaction()
            raise

    def _on_compact_finished(self, task: "asyncio.Task[tuple[int, int]]") -> None:
        """压缩 task 的终局收口：清标记 + 释放取出口闸门（唯一释放点）。"""
        if self._compact_task is not task:
            return
        self._compact_task = None
        self._inbox.release()
        if self._dream is not None:
            self._dream.resume_idle()

    async def _run_compact(self, instruction: str | None) -> tuple[int, int]:
        """压缩本体（独立 task：interrupt / shutdown 取消的是它，不是调用方协程）。"""
        return await self.context_manager.do_manual_compact(
            model=self.model,
            model_provider=self.model_provider,
            current_tools=lambda: self.tools,
            instruction=instruction,
            options=self.request_options(),
        )

    async def _cancel_compaction(self) -> None:
        """取消在飞的手动压缩（有界；压缩被取消时不写链）。

        与 worker 的取消阶梯同款：单次 `cancel()` 可能被吸收（见
        `_INTERRUPT_MAX_CANCELS` 的说明），所以重投到 task 真的终局。超时也放手
        ——闸门与 `compacting` 由 `_on_compact_finished` 在 task 真正结束时释放，
        调用方（interrupt / shutdown）不会因为这边没收干净而误开闸门。
        """
        task = self._compact_task
        if task is None or task.done():
            return
        for _ in range(_INTERRUPT_MAX_CANCELS):
            task.cancel()
            await asyncio.wait({task}, timeout=_INTERRUPT_WAIT_SECONDS)
            if task.done():
                return

    async def interrupt(self) -> list[str]:
        """中断 Agent：清理积压、触发 hooks、取消旧 worker 后重建。

        积压在**等锁之前**清（入口处同步执行）：打断时刻之前排队的输入视为放弃；推迟到拿锁之后再清会
        把锁等待期间新到的消息（客户端 POST 已返回 ok）一并吞掉——排队等待期在正常路径就有秒级，单次
        降级路径最长 ~18s。hooks 与收口在锁内：注定排队的请求不提前杀掉在途 turn 的前台工具，也不会
        并发重建出第二个消费者。

        收口等待是**有界**的取消阶梯（见 `_stop_worker`）：worker 在阶梯内始终不终止时**保留旧
        worker**（绝不重建第二个，避免两个 worker 抢同一个 inbox），打 ERROR 并广播 notice 后立即
        返回；同时登记终局续期——被保留的 worker 随后若自然终止且仍是当前 worker，自动重建消费者
        （否则消息进 inbox 无人消费）。interrupt 绝不会因为 worker 不响应而永久持有
        `_interrupt_lock`。`_closing`（shutdown 的终局闸门）同样挡住这里的重建：已关闭的 agent 不会
        被 interrupt 复活。

        Returns:
            被放弃的准备批次及打断入口处积压输入的 `request_id`。Runtime 将它们带入
            `InterruptedEvent`。准备批次另发 `user_messages_dropped`，其中的 ID 也出现在
            `InterruptedEvent.dropped_request_ids` 里（一次性清理）。

        正常返回（含阶梯耗尽的**降级**路径——那时 `worker_stopped=False`、前面另有 ERROR + notice）
        必有且**仅**一条 INFO（`Agent interrupt complete: …`，与 `shutdown()` 的
        `Agent shutdown complete: …` 对称）：session id、worker 是否终止、consumer 是否重建、入口到
        返回的总耗时（含等锁与取消阶梯）、被丢弃的积压数（口径：**带 `request_id`** 的排队项——内部
        直投不带 id，被清但不计数）——打断过程本身必须可 grep。阶梯中间步骤是 WARNING 级、阶梯耗尽
        另有 ERROR + notice。
        """
        with self._dream.interrupting() if self._dream is not None else nullcontext():
            return await self._interrupt()

    async def _interrupt(self) -> list[str]:
        started = time.monotonic()
        self._cancel_feedback_waiters()
        dropped = [
            b.request_id for b in self._inbox.clear() if b.request_id is not None
        ]
        # 手动压缩是会话级独占操作（持有 inbox 取出口闸门）：积压已在入口清掉（不把
        # 锁/取消等待期间新到的消息一起吞掉），这里再收掉在飞的压缩。取消不写链。
        await self._cancel_compaction()

        rebuilt = False
        async with self._interrupt_lock:
            self._fire_interrupt_hooks()

            old = self._worker
            preparing_ids = self._loop.preparing_request_ids()
            try:
                stopped = await self._stop_worker(old)
            except asyncio.CancelledError:
                # 本协程自身被取消（无法与 worker 收口区分）——沿用既有语义：
                # 吞掉，并按 worker 的实际状态决定后续。
                stopped = old.done()
            if stopped:
                if old.cancelled():
                    dropped[:0] = preparing_ids
                # 终局续期可能已抢先重建（worker 在等待期间正好死亡），
                # shutdown 也可能已置位 _closing——只在还是旧 worker 且未关闭
                # 时重建，避免出现第二个消费者 / 复活已关闭的 agent。
                if self._worker is old and not self._closing:
                    self._worker = self._spawn_worker()
                # 以现状为准：续期回调若已抢先重建，这里不重复计数（也不会
                # 出现第二个消费者）。
                rebuilt = self._worker is not old
            else:
                self._arm_worker_renewal(old)
        # 旁路调用同理要收口（Esc 打断主 turn 时不留悬空的旁路请求），但排在主 turn
        # 的取消阶梯**之后**：旁路不持有任何闸门，没有顺序要求；用户的 Esc 意图是
        # "停下主 turn"，不该先为旁路多等一轮有界取消。
        await self._aside.cancel_all()
        log.info(
            f"Agent interrupt complete: session={self.session_id} "
            f"worker_stopped={stopped} consumer_rebuilt={rebuilt} "
            f"waited={int((time.monotonic() - started) * 1000)}ms "
            f"dropped={len(dropped)}"
        )
        return dropped

    async def shutdown(self, *, notify: bool = False) -> None:
        """显式关闭 Agent：取消阶梯收口，不重建 worker。

        收口与 interrupt 共用同一阶梯（有界）：worker 不响应取消时打 ERROR
        后返回——会话拆解（逐出 / release / 模板切换）绝不会被拖死；`_closing`
        置位后终局续期也被闸门挡住（不会"逐出后又被复活"）。
        注意：不关闭 provider——实例归共享池（其他会话共用），agent 只持有
        name，没有任何 client 所有权要终结。
        """
        self._closing = True
        self.stop_dreaming()
        dropped = [
            b.request_id for b in self._inbox.clear() if b.request_id is not None
        ]
        # 在飞的手动压缩同样要收口：它持有取出口闸门，且会在拆解后的链上写。
        await self._cancel_compaction()
        # 在飞的旁路调用：拆解后它们的事件已经没有订阅者，模型调用也不该继续烧。
        await self._aside.cancel_all()
        async with self._interrupt_lock:
            self._fire_interrupt_hooks()
            self._cancel_feedback_waiters()
            preparing_ids = self._loop.preparing_request_ids()
            worker = self._worker
            try:
                stopped = await self._stop_worker(worker, notify=False)
            except asyncio.CancelledError:
                stopped = worker.done()
        if notify:
            if worker.cancelled():
                dropped[:0] = preparing_ids
            with self._sink.best_effort():
                self._sink.emit(InterruptedEvent(dropped_request_ids=dropped))
        log.info(
            f"Agent shutdown complete: session={self.session_id} "
            f"worker_stopped={stopped}"
        )

    async def _stop_worker(self, worker: asyncio.Task, *, notify: bool = True) -> bool:
        """cancel + 阶梯等待 worker 收口；返回是否已终止（等待保证有界）。

        阶梯：cancel → 最多等 `_INTERRUPT_WAIT_SECONDS` → 未死则重投取消
        （对可重投的等待，重投会重新投递，专治「只记数不投递」的吸收；不可
        取消的等待只能挂账——所以阶梯保持有界、耗尽即放手）→ 最多
        `_INTERRUPT_MAX_CANCELS` 次。耗尽仍未终止：保留 worker 原样
        （由调用方决定语义），ERROR 报告现场，`notify=True` 时广播 notice。
        """
        for attempt in range(1, _INTERRUPT_MAX_CANCELS + 1):
            if worker.done():
                break
            if attempt > 1:
                # 重投前重放 hooks：第一次取消被吞后 worker 仍活着，可能又起了
                # 新子进程——killpg 幂等，重放成本为零。
                self._fire_interrupt_hooks()
            worker.cancel()
            done, _ = await asyncio.wait({worker}, timeout=_INTERRUPT_WAIT_SECONDS)
            if done:
                break
            if attempt < _INTERRUPT_MAX_CANCELS:
                log.warning(
                    f"interrupt: worker 在 cancel #{attempt} 后 "
                    f"{_INTERRUPT_WAIT_SECONDS:g}s 未终止，重投取消 "
                    f"(attempt {attempt + 1}/{_INTERRUPT_MAX_CANCELS})"
                )
        if not worker.done():
            self._report_undead_worker(worker, notify=notify)
            return False
        if not worker.cancelled():
            exc = worker.exception()
            if exc is not None:
                log.error("old worker died with error during interrupt", exc_info=exc)
        return True

    def _spawn_worker(self) -> asyncio.Task[None]:
        """创建消费者任务并挂上终局续期守卫。

        worker 的**所有**创建点都必须经这里（构造 / interrupt 重建 / 续期
        重建）——漏掉一处就意味着那条路径上死掉的 worker 不会再被续期。
        """
        worker: asyncio.Task[None] = asyncio.create_task(self._run())
        worker.add_done_callback(self._on_worker_done)
        return worker

    def _on_worker_done(self, worker: asyncio.Task[None]) -> None:
        """终局续期（通用）：worker 因**非意图性**异常结束 → 自动重建消费者。

        单轮失败由 `_run` 的 while 兜住；但兜底 handler 自身也可能被同一故障
        掀翻（报告动作与落盘同源，如 ENOSPC 贯穿两层的 sink 调用）。worker
        一旦静默结束，inbox 里的消息再无人消费——status 仍是 idle、投递无
        任何反应（僵尸态），只能靠 interrupt 重建。续期把"消费者不死"兜到
        底：不管谁、以什么方式把 `_run` 掀翻，只要不是意图性收口就重建。

        闸门（与 interrupt / shutdown 互斥，绝不出现第二个消费者）：

        - `_closing`：shutdown 是终局——绝不复活已关闭的 agent（死亡照常记
          日志，异常取下不再悬着）；
        - `worker.cancelled()`：取消是**意图性**收口（interrupt 的取消阶梯 /
          shutdown）——重建由收口方自己决定（interrupt 直接重建；阶梯放手后
          被保留的 worker 由 `_arm_worker_renewal` 续期，它连取消路径也要
          兜住，故此处不覆盖）；
        - `self._worker is not worker`：已被替换（等锁期间续期或 interrupt
          抢先重建）——本回调与 `_arm_worker_renewal` 可能同时被登记，两边
          都以这条为准绳（同步回调里串行判定）；已取消的任务上取
          `exception()` 会抛 `CancelledError`，所以取消判据必须写在它前面。

        已知边界：这里只重建消费者，**不替客户端收口**——worker 被
        `BaseException` 掀翻（`Exception` 已经出不了 `_run`）时本轮没有
        turn_result / error / done，前端要等下一次投递的事件才回到 idle。
        极端死法不值得为它引入重复上报面（`_run` 的兜底可能已经报过，
        再发一轮 error/done 只会让前端看到两条收尾）。
        """
        if self._worker is not worker or worker.cancelled():
            # 已被替换（续期 / interrupt 负责上报）/ 意图性取消（已取消的任务
            # 无异常可取——`exception()` 会抛 `CancelledError`，判据顺序不能反）。
            return
        exc = worker.exception()
        if self._closing:
            # shutdown 是终局：不重建（闸门）。异常照常取下并向日志交代——
            # 不取回会由 loop 以 "Task exception was never retrieved" 报出，
            # 与 shutdown 自己的收口日志重复。
            log.error(
                f"worker 在关闭中异常终止: session={self.session_id} "
                f"exception={type(exc).__name__ if exc is not None else '-'}",
                exc_info=exc,
            )
            return
        record_error("worker", "died")
        log.error(
            f"worker 意外终止，重建消费者: session={self.session_id} "
            f"exception={type(exc).__name__ if exc is not None else '-'}",
            exc_info=exc,
        )
        self._worker = self._spawn_worker()

    def _arm_worker_renewal(self, worker: asyncio.Task) -> None:
        """阶梯放手后的终局续期：被保留的 worker 随后死亡则重建消费者。

        只在「仍是当前 worker 且 agent 未关闭（`_closing`）」时重建。续期
        与 interrupt 重建、通用续期（`_on_worker_done`）可能竞争 worker 的
        同一终局——三边都以 `self._worker is worker` 为准绳（同步回调里串行
        判定），不会出现第二个消费者。与通用续期的唯一差别：这里**不**区分
        死法——被保留的 worker 最终以「取消」收场（阶梯之外的那次投递生效）
        同样要续期，否则消息进 inbox 无人消费。
        """

        def _renew(_: asyncio.Task) -> None:
            if self._closing or self._worker is not worker:
                return
            log.warning(
                f"interrupt: 被保留的 worker 随后终止，重建消费者 "
                f"(session={self.session_id})"
            )
            self._worker = self._spawn_worker()

        worker.add_done_callback(_renew)

    def _report_undead_worker(self, worker: asyncio.Task, *, notify: bool) -> None:
        """阶梯耗尽：worker 不响应取消——保留它（不重建），ERROR + notice。"""
        record_error("worker", "undead")
        fut_waiter = getattr(worker, "_fut_waiter", None)
        log.error(
            f"interrupt: worker 在 {_INTERRUPT_MAX_CANCELS} 次取消后仍未终止；"
            f"保留为当前 worker（不重建）：task={worker.get_name()} "
            f"cancelling={worker.cancelling()} "
            f"fut_waiter={type(fut_waiter).__name__ if fut_waiter is not None else '-'} "
            f"stack=[{_worker_frames(worker)}]"
        )
        if notify:
            # 错误路径的副作用同样走降级窗口（#187）：notice 今天 persist=false（窗口在这里是纯防御），但契约统一：
            # 错误路径里的副作用一律不得掀翻调用者——这条链上还有 interrupt 的收口要完成。
            with self._sink.best_effort():
                self._sink.emit(
                    NoticeEvent(
                        level="error",
                        message=(
                            "打断未生效：worker 未在取消阶梯内终止（保留原 worker）"
                            "——若其随后退出将自动恢复；也可再次打断重试"
                        ),
                    )
                )

    def get_status(self) -> dict:
        """返回当前状态快照（网关的 session info 投影素材）。

        本快照要经 provider 解析才能答的字段不止一个（``thinking`` /
        ``reasoning_effort`` 是"显式覆盖优先、否则 provider 配置默认"，``api_url``
        取 provider 实例）——provider 已从配置删除、池里也没有旧实例时它们一起
        失败。它们同时是**请求路径**的值（thinking / effort 进请求体），所以这里
        不做部分降级：报一个编造的默认值比大声失败更糟。
        """
        count, tokens = self.context_manager.get_context_stats()
        return {
            "model": self.model,
            "thinking": self.thinking,
            "reasoning_effort": self.reasoning_effort,
            "message_count": count,
            "total_tokens": tokens,
            "context_window_tokens": self.context_manager.context_window_tokens,
            "tools": [t.effective_llm_name for t in self.tools] if self.tools else [],
            "api_url": getattr(self.model_provider, "base_url", "unknown"),
        }

    # ── 内部 ──

    def _set_working(self, value: bool) -> None:
        if value and self._dream is not None:
            self._dream.start_turn()
        previous = self.status
        self._turn_started_at = datetime.now(timezone.utc) if value else None
        self._notify_status(previous)

    def _cancel_feedback_waiters(self) -> None:
        previous = self.status
        self._inbox.cancel_all_waiters()
        self._notify_status(previous)

    def _notify_status(self, previous: str) -> None:
        if self.on_status_change is not None and self.status != previous:
            self.on_status_change()

    def _fire_interrupt_hooks(self) -> None:
        """触发 interrupt hooks（如杀子进程）。"""
        for hook_id, hook in list(self._interrupt_hooks.items()):
            try:
                hook()
            except Exception as e:
                log.error(f"interrupt hook {hook_id} failed: {e}")

    async def _run(self) -> None:
        """主循环：持续 drain inbox 并处理。

        循环**不因单轮失败退出**（本轮以 error 上报后继续消费下一条）；错误
        上报走 `best_effort` 窗口，报告动作不会把本循环掀翻（#187）——万一
        仍然逃出去，`_on_worker_done` 的通用续期会重建消费者。
        """
        while True:
            try:
                completed = await self._loop.run_turn()
                if completed and self._dream is not None:
                    self._dream.enter_idle()
            except asyncio.CancelledError:
                raise
            except Exception as e:
                record_error("worker", "turn_crash")
                log.error(f"处理消息失败: {e}")
                with self._sink.best_effort():
                    self._sink.error(f"处理消息失败：异常：{e}")
                    self._sink.done()

    def _bind_tools(self, tools: list[Tool]) -> dict[str, Tool]:
        from wing.tool_registry import index_tools_by_llm_name

        bound_map = index_tools_by_llm_name(tools)
        for tool in tools:
            if not tool.inject_agent_param:
                continue

            original_fn = tool.function
            inject_name = tool.inject_agent_param

            async def wrapper(
                *args: Any,
                _agent: WingAgent = self,
                _fn: Callable = original_fn,
                _name: str = inject_name,  # type: ignore[assignment]
                **kwargs: Any,
            ) -> Any:
                kwargs[_name] = _agent
                return (
                    await _fn(*args, **kwargs)
                    if inspect.iscoroutinefunction(_fn)
                    else _fn(*args, **kwargs)
                )

            functools.update_wrapper(wrapper, original_fn)

            bound_tool = tool.model_copy(
                update={
                    "function": wrapper,
                    "inject_agent_param": None,
                }
            )
            bound_map[tool.effective_llm_name] = bound_tool

        return bound_map
