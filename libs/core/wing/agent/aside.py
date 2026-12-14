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
from collections.abc import Callable
from dataclasses import replace
from typing import TYPE_CHECKING

from wing.aside import (
    AsideInterrupted,
    AsideResult,
    AsideRunner,
    AsideSpec,
    ledger_purpose,
)
from wing.common.logger import log
from wing.event import (
    AsideDeltaEvent,
    AsideDoneEvent,
    AsideFailedEvent,
    AsideStartedEvent,
)
from wing.request_context import reset_request_context, set_request_context

if TYPE_CHECKING:
    from wing.agent.event_sink import AgentEventSink
    from wing.context import ContextManager
    from wing.context.snapshot import RequestSnapshot
    from wing.event import WingEvent
    from wing.provider.base import ModelProvider, RequestOptions
    from wing.schema import CacheObservation, CacheProbe

_CANCEL_WAIT_SECONDS = 5.0
"""取消在飞旁路时的单次有界等待（收口绝不被旁路拖死）。"""

_INTERRUPTED_MESSAGE = "interrupted"


class AsideChannel:
    """一个会话的旁路调用面（事件 + 账本 + 并发 + 取消）。"""

    def __init__(
        self,
        *,
        session_id: str,
        context_manager: "ContextManager",
        sink: "AgentEventSink",
        model: Callable[[], str],
        provider: Callable[[], "ModelProvider"],
        options: Callable[[], "RequestOptions"],
        closing: Callable[[], bool],
    ) -> None:
        """
        Args:
            session_id: 会话标识（事件与账本归因）。
            context_manager: 只用到它的只读面——`snapshot()`（前缀快照）与
                `observe_cache_call()`（账本归因）。
            sink: 事件出口（旁路事件一律 `persist=False`，走 best-effort 窗口）。
            model / provider / options: 零参 callable——调用**入口**取一次快照，
                之后与会话后续变化无关。
            closing: 会话是否正在拆解（拆解后受理的旁路无处可去）。
        """
        self._session_id = session_id
        self._cm = context_manager
        self._sink = sink
        self._model = model
        self._provider = provider
        self._options = options
        self._closing = closing
        self._tasks: dict[str, asyncio.Task[AsideResult]] = {}

    @property
    def running(self) -> bool:
        """是否有旁路在飞（逐出 / 归档的钉住条件）。"""
        return bool(self._tasks)

    async def run(self, spec: AsideSpec, request_id: str | None = None) -> AsideResult:
        """发起一次旁路调用并等待结果。

        入口同步取 `options / snapshot / provider / model`（无 await）——快照是冻结
        的：之后主链怎么变都与本次调用无关。

        Raises:
            AsideInterrupted: 子任务被外部取消（interrupt / shutdown）。
            AsideError: 上游失败 / 空响应 / 流未闭合（调用方映射 500）。
            SessionBusyError: 会话正在拆解。
        """
        if self._closing():
            from wing.agent.core import SessionBusyError

            raise SessionBusyError("session is shutting down")
        aside_id = request_id or uuid.uuid4().hex
        options = self._options()
        snapshot = self._cm.snapshot(options)
        model = self._model()
        provider = self._provider()

        task = asyncio.create_task(
            self._run(
                aside_id,
                snapshot,
                spec,
                options=options,
                model=model,
                provider=provider,
            )
        )
        self._tasks[aside_id] = task
        task.add_done_callback(lambda done: self._forget(aside_id, done))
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

    async def cancel_all(self) -> None:
        """取消全部在飞旁路（interrupt / shutdown 的收口点）。

        有界等待（≤ ``_CANCEL_WAIT_SECONDS``）：超时只打 WARNING 就放手——收口绝不
        因为旁路不响应而无限期持锁 / 阻塞拆解。被取消的那一侧会自行发
        `aside_failed(message="interrupted")`。
        """
        tasks = [task for task in self._tasks.values() if not task.done()]
        if not tasks:
            return
        for task in tasks:
            task.cancel()
        done, pending = await asyncio.wait(tasks, timeout=_CANCEL_WAIT_SECONDS)
        if pending:
            log.warning(
                f"aside: {len(pending)} task(s) still running "
                f"{_CANCEL_WAIT_SECONDS:g}s after cancel "
                f"(session={self._session_id}); leaving them behind"
            )

    # ── 内部 ────────────────────────────────────────────────

    def _forget(self, aside_id: str, task: asyncio.Task[AsideResult]) -> None:
        """终局摘除登记（同一 id 被新 task 复用时不动新条目）。"""
        if self._tasks.get(aside_id) is task:
            del self._tasks[aside_id]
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
        provider: "ModelProvider",
    ) -> AsideResult:
        """旁路本体（独立 task：interrupt / shutdown 取消的是它，不是调用方协程）。"""
        token = set_request_context(request_id=aside_id, session_id=self._session_id)
        try:
            self._emit(AsideStartedEvent(purpose=spec.purpose))
            try:
                result = await AsideRunner().run(
                    snapshot,
                    spec,
                    model=model,
                    provider=provider,
                    options=options,
                    on_text=lambda text: self._emit(
                        AsideDeltaEvent(purpose=spec.purpose, content=text)
                    ),
                )
            except asyncio.CancelledError:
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

            result = replace(
                result,
                cache=await self._record_cache_call(
                    result, spec.purpose, options.cache_probe
                ),
            )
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
            return result
        finally:
            reset_request_context(token)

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
        event.session_id = self._session_id
        with self._sink.best_effort():
            self._sink.emit(event)


__all__ = ["AsideChannel"]
