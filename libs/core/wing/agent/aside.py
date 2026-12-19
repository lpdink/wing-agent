# wing/agent/aside.py
"""AsideChannel — 旁路调用的会话绑定：事件、账本归因、并发 task、生命周期取消。

机制本身**不设并发上限**（`{request_id: task}`，来多少跑多少）：purpose 会分叉
（btw / dream / predict），显式限流是产品策略而不是机制语义——需要串行的消费者自己
在调用侧串行。

旁路不走 inbox：inbox 是主 turn 的串行输入队列，进去就等于排在 turn 后面（违背
「飞行中可用」）或变成一条用户消息（违背零痕迹）。它在 agent 上另开 task。

零副作用仍然是结构性的：本类只持有 `ContextManager` 的**只读面**（`snapshot` /
`observe_cache_call`）与事件出口；真正发起调用的 `AsideRunner` 连这些都没有。
"""

from __future__ import annotations

import asyncio
import uuid
from collections.abc import Callable, Iterable
from dataclasses import replace
from typing import TYPE_CHECKING

from wing.aside import (
    PURPOSE_BTW,
    PURPOSE_DREAM,
    AsideInterrupted,
    AsideResult,
    AsideRunner,
    AsideSpec,
    ledger_purpose,
)
from wing.common.logger import log
from wing.common.utils import InvalidInputError
from wing.event import (
    AsideDeltaEvent,
    AsideDoneEvent,
    AsideFailedEvent,
    AsideStartedEvent,
    NoticeEvent,
)
from wing.request_context import reset_request_context, set_request_context
from wing.telemetry import registry

if TYPE_CHECKING:
    from wing.agent.event_sink import AgentEventSink
    from wing.context import ContextManager
    from wing.context.snapshot import RequestSnapshot
    from wing.event import WingEvent
    from wing.provider.base import ModelProvider, RequestOptions
    from wing.schema import CacheObservation, CacheProbe

_CANCEL_WAIT_SECONDS = 5.0
"""取消在飞旁路时的单次有界等待（收口绝不被旁路拖死）。"""

_CANCEL_ATTEMPTS = 3
"""取消重投次数。单次 ``cancel()`` 可能被吸收（CPython 明言 "we may have to cancel it
again later"）——与 worker 的收口阶梯同一个理由，见 `wing.agent.core._INTERRUPT_MAX_CANCELS`。
"""

_INTERRUPTED_MESSAGE = "interrupted"

_ASIDE_STARTED = registry.counter(
    "wing_aside_started_total", "Aside generations started", ("purpose",)
)
_ASIDE_FINISHED = registry.counter(
    "wing_aside_finished_total", "Aside generation outcomes", ("purpose", "outcome")
)
for _purpose in (PURPOSE_BTW, PURPOSE_DREAM, "other"):
    _ASIDE_STARTED.inc(0, purpose=_purpose)
    for _outcome in ("success", "error", "cancelled"):
        _ASIDE_FINISHED.inc(0, purpose=_purpose, outcome=_outcome)


class AsideChannel:
    """一个会话的旁路调用面（事件 + 账本 + 并发 + 取消）。"""

    def __init__(
        self,
        *,
        session_id: str,
        context_manager: "ContextManager",
        sink: "AgentEventSink",
        model: Callable[[], str],
        provider_name: Callable[[], str],
        provider: Callable[[str], "ModelProvider"],
        options: Callable[[], "RequestOptions"],
        stream: Callable[[], bool],
        closing: Callable[[], bool],
    ) -> None:
        """
        Args:
            session_id: 会话标识（事件与账本归因）。
            context_manager: 只用到它的只读面——`snapshot()`（前缀快照）与
                `observe_cache_call()`（账本归因）。
            sink: 事件出口（旁路事件一律 `persist=False`，走 best-effort 窗口）。
            model / options: 零参 callable——调用**入口**取一次（快照要用它算分段），
                之后与会话后续变化无关。
            provider_name: 在同步入口冻结的 provider 名称，与 model 属于同一快照。
            provider: 按冻结名称在发送前解析共享池实例，兼容 provider reload。
            stream: 主调用是否流式——I1 要求旁路的 stream 与主调用相同，所以它跟着
                会话走，而不是机制写死。
            closing: 会话是否正在拆解（拆解后受理的旁路无处可去）。
        """
        self._session_id = session_id
        self._cm = context_manager
        self._sink = sink
        self._model = model
        self._provider_name = provider_name
        self._provider = provider
        self._options = options
        self._stream = stream
        self._closing = closing
        self._tasks: dict[str, asyncio.Task[AsideResult]] = {}
        self._cancellations: dict[asyncio.Task[AsideResult], asyncio.Task[None]] = {}
        self._discarded: set[asyncio.Task[AsideResult]] = set()

    @property
    def running(self) -> bool:
        """是否有旁路在飞（逐出 / 归档的钉住条件）。"""
        return bool(self._tasks)

    async def run(self, spec: AsideSpec, request_id: str | None = None) -> AsideResult:
        """发起一次旁路调用并等待结果。

        入口同步冻结选项、请求前缀、模型、provider 名称和 stream。
        子任务在发起调用前解析冻结名称指向的共享实例。

        Raises:
            AsideInterrupted: 子任务被外部取消（interrupt / shutdown）。
            AsideError: 上游失败 / 空响应 / 流未闭合（调用方映射 500）。
            SessionBusyError: 会话正在拆解。
            InvalidInputError: ``request_id`` 与另一条在飞旁路相同（身份冲突 → 400）。
        """
        aside_id = request_id or uuid.uuid4().hex
        task = self.start(spec, aside_id)
        try:
            return await task
        except asyncio.CancelledError:
            current = asyncio.current_task()
            if current is None or current.cancelling() == 0:
                # 子任务被外部取消（interrupt / shutdown），本协程自身没被取消。
                raise AsideInterrupted(_INTERRUPTED_MESSAGE) from None
            # 调用方自己被取消（客户端断连）：连带收掉子任务再走。
            await self._cancel(aside_id)
            raise

    def start(self, spec: AsideSpec, aside_id: str) -> asyncio.Task[AsideResult]:
        """Freeze and register a generation synchronously for callers that own its deadline."""
        if self._closing():
            from wing.agent.core import SessionBusyError

            raise SessionBusyError("session is shutting down")
        if aside_id in self._tasks:
            # 同一个 id 不能代表两条在飞请求：覆盖登记会让前一条脱离取消面
            # （`cancel_all` / 逐出海枯），它的答案也没人认领。
            raise InvalidInputError("request_id already in flight for an aside")
        options = self._options()
        snapshot = self._cm.snapshot(options)
        model = self._model()
        provider_name = self._provider_name()
        stream = self._stream()

        task = asyncio.create_task(
            self._run(
                aside_id,
                snapshot,
                spec,
                options=options,
                model=model,
                provider_name=provider_name,
                stream=stream,
            )
        )
        self._tasks[aside_id] = task
        task.add_done_callback(lambda done: self._forget(aside_id, done))
        return task

    def cancel_in_background(
        self, task: asyncio.Task[AsideResult]
    ) -> asyncio.Task[None]:
        if not task.done():
            self._discarded.add(task)
        if (cleanup := self._cancellations.get(task)) is None:
            cleanup = asyncio.create_task(self._cancel_with_retries((task,)))
            self._cancellations[task] = cleanup
            cleanup.add_done_callback(
                lambda done: self._forget_cancellation(task, done)
            )
        return cleanup

    def _forget_cancellation(
        self, generation: asyncio.Task[AsideResult], cleanup: asyncio.Task[None]
    ) -> None:
        del self._cancellations[generation]
        if not cleanup.cancelled() and (error := cleanup.exception()) is not None:
            log.error(
                f"aside: cancellation cleanup failed (session={self._session_id})",
                exc_info=error,
            )

    async def cancel_all(self) -> None:
        """取消全部在飞旁路（interrupt / shutdown 的收口点）。

        与 worker / 手动压缩同款的**取消阶梯**：单次 `cancel()` 可能被吸收，所以重投
        到 task 真的终局；每轮等待都有界（``_CANCEL_WAIT_SECONDS`` ×
        ``_CANCEL_ATTEMPTS`` 封顶）。被取消的那一侧自行发
        `aside_failed(message="interrupted")`（模型调用已完成的那一侧改为正常返回 +
        `aside_done`——答案已经在手里，不该丢）。

        阶梯耗尽仍有 task 在跑时不阻塞收口，但**不留静默**：打 WARNING 并广播一条
        warning 级 `notice`（会话作用域）。此时 `running` 仍为 True——那是诚实状态
        （真的还有一次模型调用在飞），逐出因此继续被钉住，由用户可见的信号解释原因。
        """
        await self._cancel_with_retries(self._tasks.values(), skip_background=True)
        if self._cancellations:
            await asyncio.wait(tuple(self._cancellations.values()))

    async def _cancel_with_retries(
        self,
        candidates: Iterable[asyncio.Task[AsideResult]],
        *,
        skip_background: bool = False,
    ) -> None:
        pending: set[asyncio.Task[AsideResult]] = set()
        for attempt in range(1, _CANCEL_ATTEMPTS + 1):
            tasks = [
                task
                for task in candidates
                if not task.done()
                and not (skip_background and task in self._cancellations)
            ]
            if not tasks:
                return
            for task in tasks:
                task.cancel()
            _, pending = await asyncio.wait(tasks, timeout=_CANCEL_WAIT_SECONDS)
            if not pending:
                return
            if attempt < _CANCEL_ATTEMPTS:
                log.warning(
                    f"aside: {len(pending)} task(s) still running "
                    f"{_CANCEL_WAIT_SECONDS:g}s after cancel #{attempt}; "
                    f"cancelling again (session={self._session_id})"
                )
        log.warning(
            f"aside: {len(pending)} task(s) survived {_CANCEL_ATTEMPTS} cancels "
            f"(session={self._session_id}); leaving them behind"
        )
        self._emit(
            NoticeEvent(
                level="warning",
                message=(
                    "旁路调用未在取消阶梯内终止（保留在飞）：会话在它结束前不可逐出；"
                    "如卡住可再次打断"
                ),
            )
        )

    # ── 内部 ────────────────────────────────────────────────

    def _forget(self, aside_id: str, task: asyncio.Task[AsideResult]) -> None:
        """终局摘除登记（同一 id 被新 task 复用时不动新条目）。"""
        if self._tasks.get(aside_id) is task:
            del self._tasks[aside_id]
        self._discarded.discard(task)
        # 取回异常：调用方可能已被取消（无人 await），不取会以
        # "Task exception was never retrieved" 落到日志里。
        if not task.cancelled():
            task.exception()

    async def _cancel(self, aside_id: str) -> None:
        task = self._tasks.get(aside_id)
        if task is None or task.done():
            return
        task.cancel()
        await asyncio.wait({task}, timeout=_CANCEL_WAIT_SECONDS)

    async def _run(
        self,
        aside_id: str,
        snapshot: "RequestSnapshot",
        spec: AsideSpec,
        *,
        options: "RequestOptions",
        model: str,
        provider_name: str,
        stream: bool,
    ) -> AsideResult:
        """旁路本体（独立 task：interrupt / shutdown 取消的是它，不是调用方协程）。

        事件面恰好一条终局：模型调用没跑完 → `aside_failed`；跑完了 → `aside_done`
        （即使此刻被取消——答案已经在手里，账本写不完不该让它消失）。

        provider 实例在**紧贴发起调用**处解析：晚解析纪律（与 `react_loop.py`
        的同一条约束）——「解析 → 首次迭代」之间没有 await，reload 换新不会被误判成
        "实例已关闭"。
        """
        token = set_request_context(request_id=aside_id, session_id=self._session_id)
        purpose = (
            spec.purpose if spec.purpose in (PURPOSE_BTW, PURPOSE_DREAM) else "other"
        )
        outcome = "error"
        _ASIDE_STARTED.inc(purpose=purpose)
        try:
            self._emit(AsideStartedEvent(purpose=spec.purpose))
            try:
                provider = self._provider(provider_name)
                result = await AsideRunner().run(
                    snapshot,
                    spec,
                    model=model,
                    provider=provider,
                    options=options,
                    stream=stream,
                    on_delta=lambda kind, text: self._emit(
                        AsideDeltaEvent(purpose=spec.purpose, kind=kind, content=text)
                    ),
                )
            except asyncio.CancelledError:
                outcome = "cancelled"
                self._emit(
                    AsideFailedEvent(purpose=spec.purpose, message=_INTERRUPTED_MESSAGE)
                )
                raise
            except Exception as e:
                self._emit(
                    AsideFailedEvent(
                        purpose=spec.purpose, message=str(e) or type(e).__name__
                    )
                )
                raise

            # 模型调用已经完成。从这里起取消只切断账本等待（线程池里的 SQLite）：
            # 答案已在手里，丢掉它就成了"静默空答案"。
            # A discarded generation can outlive the gateway's shutdown budget.
            if asyncio.current_task() not in self._discarded:
                cache = await self._record_cache_call_safely(result, spec, options)
                result = replace(result, cache=cache)
            self._emit(
                AsideDoneEvent(
                    purpose=result.purpose,
                    content=result.content,
                    reasoning_content=result.reasoning_content,
                    stop_reason=result.stop_reason,
                    prompt_tokens=result.usage.prompt_tokens,
                    completion_tokens=result.usage.completion_tokens,
                    cached_tokens=result.usage.cached_tokens,
                    tools_ignored=list(result.tools_ignored),
                    cache_expected_tokens=(
                        result.cache.expected if result.cache is not None else None
                    ),
                    cache_verdict=(
                        result.cache.verdict if result.cache is not None else ""
                    ),
                    duration_ms=result.duration_ms,
                    model=result.model,
                )
            )
            outcome = "success"
            return result
        finally:
            _ASIDE_FINISHED.inc(purpose=purpose, outcome=outcome)
            reset_request_context(token)

    async def _record_cache_call_safely(
        self, result: AsideResult, spec: AsideSpec, options: "RequestOptions"
    ) -> "CacheObservation | None":
        """账本归因（best-effort）：被取消时放弃这笔记录，**不**放弃已经拿到的答案。

        这是一个真实的 await 点（线程池里的 SQLite）。interrupt / shutdown 的取消
        正好落在这里时，若让它穿出去，事件面就会停在 `aside_started` + 若干
        `aside_delta`——一条永不终结的侧问卡片。答案已经拿到，取消只该让它少一行诊断
        账，不该让它变成失败。
        """
        try:
            return await self._record_cache_call(
                result, spec.purpose, options.cache_probe
            )
        except asyncio.CancelledError:
            log.info(
                f"aside: cache ledger write cancelled "
                f"(session={self._session_id}); answer kept, attribution dropped"
            )
            return None

    async def _record_cache_call(
        self, result: AsideResult, purpose: str, probe: CacheProbe | None
    ) -> "CacheObservation | None":
        """把本次旁路记进缓存账本（`advance_head=False`：叶子不推进 head）。

        best-effort：`observe_cache_call` 永不抛（记账失败只 WARN + 返回 None）。
        """
        return await self._cm.observe_cache_call(
            probe,
            purpose=ledger_purpose(purpose),
            model=result.model,
            provider=result.provider,
            prompt=result.usage.prompt_tokens,
            cached=result.usage.cached_tokens,
            advance_head=False,
        )

    def _emit(self, event: "WingEvent") -> None:
        """旁路事件统一发射口：best-effort（上报面不得掀翻调用）。"""
        if event.session_id is None:
            event.session_id = self._session_id
        with self._sink.best_effort():
            self._sink.emit(event)


__all__ = ["AsideChannel"]
