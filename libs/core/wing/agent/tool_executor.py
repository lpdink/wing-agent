# wing/agent/tool_executor.py
"""ToolExecutor — 工具并发执行 + 中断收尸。

职责：
- 并发调度多个 tool call（asyncio.gather）
- 中断时收拢每个 call 的最终结果（真实或合成），保证上下文不悬空
- 单工具执行：非法参数短路 → hook → 参数过滤 → 调用 → 截断
- 事件通过 AgentEventSink 发射
"""

from __future__ import annotations

import asyncio
import inspect
import os
import time
from pathlib import Path
from collections.abc import Generator
from typing import Literal
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass, replace
from functools import partial

from wing.common.logger import log
from wing.config import get_config, get_wing_home
from wing.event import NoticeEvent, ToolExecutionTiming
from wing.hooks import hooks
from wing.schema import MediaRef, Message, Tool, ToolCall, ToolError, ToolOutput
from wing.spill import truncate_with_spill
from wing.telemetry.errors import record_error

from .event_sink import AgentEventSink, ToolExecutionCompletion
from .tool_context import (
    ToolExecutionOrigin,
    _tool_execution_measurement,
    _tool_execution_origin,
    _tool_interruption_hint,
)

# 当前正在执行的工具调用 id。execute() 为每个工具任务设置（gather 各 task
# 的 context 相互隔离），ask_feedback() 据此把 AskEvent 与 feedback waiter 关联。
_current_tool_call_id: ContextVar[str | None] = ContextVar(
    "current_tool_call_id", default=None
)


@dataclass
class _ToolExecutionClock:
    started_at: float
    timeout_secs: float | None
    duration_ms: int | None = None

    def elapsed_ms(self) -> int:
        return int((time.monotonic() - self.started_at) * 1000)

    def snapshot(self) -> ToolExecutionTiming:
        duration = self.duration_ms
        return ToolExecutionTiming(
            elapsed_ms=self.elapsed_ms() if duration is None else duration,
            running=duration is None,
            timeout_secs=self.timeout_secs,
        )


@dataclass(frozen=True)
class _ToolCallOutcome:
    """一次工具调用的判定结果：正文、成功位、执行位和媒体引用。"""

    content: str
    success: bool
    media: list[MediaRef] | None = None
    executed: bool = True
    duration_ms: int | None = None


# 被打断的未完成工具调用写入的统一结果内容。
INTERRUPTED_RESULT = "Tool call interrupted by user."

# 取消处理路径中等待工具 task 收尸的超时（秒）。
_INTERRUPT_GATHER_TIMEOUT = 5.0


def _execution_barrier(name: str) -> None:
    """Pause at an opt-in crash barrier used by the real gateway probe."""
    if os.environ.get("WING_TOOL_EXECUTION_BARRIER") != name:
        return
    root = Path(os.environ["WING_TOOL_EXECUTION_BARRIER_DIR"])
    root.mkdir(parents=True, exist_ok=True)
    (root / "entered").write_text(name, encoding="utf-8")
    release = root / "release"
    while not release.exists():
        time.sleep(0.01)


def _completion_outcome(
    outcome: _ToolCallOutcome,
) -> Literal["success", "error", "interrupted", "not_executed"]:
    if not outcome.executed:
        return "not_executed"
    if outcome.success:
        return "success"
    return "error"


def current_tool_call_id() -> str | None:
    """当前执行上下文的工具调用 id（不在工具执行中时为 None）。

    工具据此把派生事件（如 DiffContentEvent）关联回自身的 ToolCall，
    使前端在并发乱序场景下仍能把事件锚定到正确的 ToolCall cell。
    """
    return _current_tool_call_id.get()


class InterruptedToolResults(Exception):
    """execute() 被中断：携带每个 call 的最终结果（真实或合成）。

    worker 被取消时，execute() 不让 CancelledError 直接逃逸——那样本轮
    工具结果全部丢失，assistant 消息的 tool_calls 将悬空。它收拢每个
    call 的最终结果并向调用方抛此异常：调用方沿正常路径提交本轮消息，
    然后再重新抛出原始 CancelledError 让 worker 终止。
    """

    def __init__(
        self, results: list[Message], original: asyncio.CancelledError
    ) -> None:
        self.results = results
        self.original = original
        super().__init__("tool execution interrupted")


class ToolExecutor:
    """工具并发执行器。"""

    def __init__(self, sink: AgentEventSink) -> None:
        self._sink = sink
        self._tools: dict[str, Tool] = {}
        self._tool_clocks: dict[str, _ToolExecutionClock] = {}
        self._finished_facts: list[ToolExecutionCompletion] = []

    def take_finished_facts(self) -> list[ToolExecutionCompletion]:
        """Transfer outcomes that become durable after tool messages commit."""
        facts = self._finished_facts
        self._finished_facts = []
        return facts

    def tool_execution_timings(self) -> dict[str, ToolExecutionTiming]:
        return {
            call_id: clock.snapshot() for call_id, clock in self._tool_clocks.items()
        }

    @contextmanager
    def _measure_tool_execution(
        self, clocks: dict[str, _ToolExecutionClock], call_id: str, timeout: float
    ) -> Generator[None, None, None]:
        if clocks is not self._tool_clocks:
            yield
            return

        # Tool arguments arrive from JSON without coercion against annotations.
        budget = timeout if isinstance(timeout, (int, float)) else None
        clock = clocks[call_id] = _ToolExecutionClock(time.monotonic(), budget)
        self._sink.tool_execution_timing(call_id, clock.snapshot())
        # A normal return or a wait timeout reaches a known measurement boundary.
        completed = True
        try:
            yield
        except BaseException as error:
            completed = isinstance(error, TimeoutError)
            raise
        finally:
            if (
                completed
                and clocks is self._tool_clocks
                and clocks.get(call_id) is clock
            ):
                clock.duration_ms = clock.elapsed_ms()
                self._sink.tool_execution_timing(call_id, clock.snapshot())

    def set_tools(self, tools: dict[str, Tool]) -> None:
        self._tools = tools

    async def execute(
        self,
        pending_tool_calls: list[ToolCall],
        model: str,
        *,
        workspace: str | None = None,
        durable_lifecycle: bool = False,
    ) -> list[Message]:
        """并发执行所有 tool calls，返回对应的 tool 消息列表。

        model 和 workspace 取自发起调用的轮次。中断时抛 InterruptedToolResults。
        正常 ReAct 轮次通过 durable_lifecycle 开启持久事实边界。
        """
        log.info(f"exec_tool_calls: executing {len(pending_tool_calls)} tool calls")
        origin = ToolExecutionOrigin(model_name=model, workspace=workspace)

        # Batch-local ownership keeps late cancellation cleanup off the next batch's map.
        clocks: dict[str, _ToolExecutionClock] = {}
        self._tool_clocks = clocks
        self._finished_facts = []

        interruption_hints: dict[int, tuple[str, float]] = {}

        if durable_lifecycle:
            try:
                _execution_barrier("before_started")
                self._sink.tool_execution_started(pending_tool_calls)
            except BaseException:
                clocks.clear()
                if self._tool_clocks is clocks:
                    self._tool_clocks = {}
                raise
            _execution_barrier("after_started_fsync")
        for tc in pending_tool_calls:
            self._sink.tool_started(tc)

        async def _exec_one(index: int, tc: ToolCall) -> Message:
            def register_hint(hint: str) -> None:
                interruption_hints[index] = (hint, time.monotonic())

            call_id = tc.id
            log.info(f"exec_tool_calls: executing tool '{tc.name}' with id={call_id}")
            token = _current_tool_call_id.set(call_id)
            origin_token = _tool_execution_origin.set(origin)
            hint_token = _tool_interruption_hint.set(register_hint)
            try:
                outcome = await self._execute_one(tc, model, clocks)
                # 截断只作用文本信封——media 是引用元数据（字节在存储层），
                # 截断它没有任何意义。
                outcome = replace(outcome, content=_maybe_truncate(outcome.content))
            except Exception as e:
                log.error(f"exec_tool_calls: unexpected error in tool '{tc.name}': {e}")
                outcome = _ToolCallOutcome(
                    content=f"Error executing tool '{tc.name}': {e}",
                    success=False,
                    executed=True,
                )
            finally:
                clocks.pop(call_id, None)
                _tool_interruption_hint.reset(hint_token)
                _tool_execution_origin.reset(origin_token)
                _current_tool_call_id.reset(token)
            if durable_lifecycle:
                self._finished_facts.append(
                    ToolExecutionCompletion(
                        tool_call_id=call_id,
                        outcome=_completion_outcome(outcome),
                        duration_ms=outcome.duration_ms,
                    )
                )
            # media 为空时置 None：无媒体消息的落盘记录与引入 media 之前完全一致。
            return Message(
                role="tool",
                tool_call_id=tc.id,
                content=outcome.content,
                media=outcome.media or None,
                tool_success=outcome.success,
            )

        tasks = [
            asyncio.create_task(_exec_one(index, tc))
            for index, tc in enumerate(pending_tool_calls)
        ]
        try:
            return list(await asyncio.gather(*tasks))
        except asyncio.CancelledError as cancel_err:
            interrupted_at = time.monotonic()
            for task in tasks:
                task.cancel()
            try:
                raw = await asyncio.wait_for(
                    asyncio.gather(*tasks, return_exceptions=True),
                    timeout=_INTERRUPT_GATHER_TIMEOUT,
                )
            except asyncio.TimeoutError:
                log.warning(
                    "exec_tool_calls: gather timed out during interrupt cleanup; "
                    "forcing remaining tasks"
                )
                raw = []
                for task in tasks:
                    task.cancel()
                    if (
                        task.done()
                        and not task.cancelled()
                        and task.exception() is None
                    ):
                        raw.append(task.result())
                    else:
                        raw.append(None)

            results: list[Message] = []
            for index, (tc, item) in enumerate(
                zip(pending_tool_calls, raw, strict=True)
            ):
                if isinstance(item, Message):
                    results.append(item)
                    continue
                content = INTERRUPTED_RESULT
                duration_ms = None
                if (hint := interruption_hints.get(index)) is not None:
                    instruction, started_at = hint
                    content = f"{instruction}\n{INTERRUPTED_RESULT}"
                    duration_ms = int((interrupted_at - started_at) * 1000)
                    with self._sink.best_effort():
                        self._sink.emit(
                            NoticeEvent(level="warning", message=instruction)
                        )
                results.append(
                    Message(
                        role="tool",
                        tool_call_id=tc.id,
                        content=content,
                        tool_success=False,
                    )
                )
                self._sink.tool_finished(
                    tc,
                    content,
                    success=False,
                    model=model,
                    duration_ms=duration_ms,
                    interrupted=True,
                )
                if durable_lifecycle:
                    self._finished_facts.append(
                        ToolExecutionCompletion(
                            tool_call_id=tc.id,
                            outcome="interrupted",
                            duration_ms=duration_ms,
                        )
                    )

            synthesized = sum(1 for item in raw if not isinstance(item, Message))
            log.info(f"exec_tool_calls: interrupted ({synthesized} synthesized)")
            raise InterruptedToolResults(results, original=cancel_err) from None
        finally:
            clocks.clear()
            if self._tool_clocks is clocks:
                self._tool_clocks = {}

    async def _execute_one(
        self, tc: ToolCall, model: str, clocks: dict[str, _ToolExecutionClock]
    ) -> _ToolCallOutcome:
        """执行单个工具调用：非法参数短路 → hook → 参数过滤 → 调用。

        工具可返回 ``str``（存量，零改动）或 ``ToolOutput``（文本 + 媒体
        引用）。``after_tool_call`` hook 只接收/改写文本，media 原样透传。
        返回的 ``_ToolCallOutcome`` 是这次调用的判定结果（正文截断由调用方施加）。

        每个终态都把实测时长（毫秒）交给 tool_finished——会话用量账本据此
        累计工具总时长；**没有真正执行**的两条短路（参数非法 / 未知工具）
        交 ``duration_ms=None``（账本按「不是一次执行」处理），中断合成的
        结果由 execute() 直接发射、不经这里，同样不会被记成一次执行。
        """
        call_id = tc.id
        started = time.monotonic()

        def finish(
            content: str,
            *,
            success: bool,
            media: list[MediaRef] | None = None,
            executed: bool = True,
        ) -> _ToolCallOutcome:
            """发射工具终态事件，并把同一判定打包给调用方（落盘用）。"""
            duration_ms = int((time.monotonic() - started) * 1000) if executed else None
            self._sink.tool_finished(
                tc,
                content,
                success=success,
                model=model,
                media=media,
                duration_ms=duration_ms,
            )
            return _ToolCallOutcome(
                content=content,
                success=success,
                media=media,
                executed=executed,
                duration_ms=duration_ms,
            )

        # 参数 JSON 解析失败（provider 已容错并置 arguments_error）：不执行工具，把错误现场作为结果回灌给模型
        # 自纠——与 unknown-tool 同级的正常失败路径，MUST NOT 抛异常（抛了会触发整轮重试，丢弃本轮
        # thinking/content/tool call）。
        if tc.arguments_error:
            result = (
                f"Error: tool call '{tc.name}' was NOT executed — the arguments "
                f"you generated are invalid.\n{tc.arguments_error}\n"
                f"Please re-issue the tool call with corrected arguments."
            )
            record_error("tool", "invalid_args")
            return finish(result, success=False, executed=False)

        tool = self._tools.get(tc.name)
        if not tool:
            result = (
                f"Error: unknown tool: {tc.name}, "
                f"or you don't have permission to use it."
            )
            record_error("tool", "unknown_tool")
            return finish(result, success=False, executed=False)

        try:
            modified_tc = await hooks.invoke_async("before_tool_call", tc)
            if modified_tc is not None:
                tc = modified_tc

            if tool.strict_args:
                allowed = {param.name for param in tool.params}
                if unknown := tc.arguments.keys() - allowed:
                    record_error("tool", "error")
                    fields = ", ".join(param.name for param in tool.params)
                    return finish(
                        f"Unknown argument {min(unknown)!r} for {tool.effective_llm_name}. Use only {fields}.",
                        success=False,
                        executed=False,
                    )

            # 参数过滤：远程工具（VAR_KEYWORD）全量透传
            sig = inspect.signature(tool.function)
            has_var_keyword = any(
                p.kind is inspect.Parameter.VAR_KEYWORD for p in sig.parameters.values()
            )
            if has_var_keyword:
                call_args = dict(tc.arguments)
            else:
                actual_params = set(sig.parameters.keys())
                call_args = {
                    k: v for k, v in tc.arguments.items() if k in actual_params
                }

            measurement_token = _tool_execution_measurement.set(
                partial(self._measure_tool_execution, clocks, call_id)
            )
            try:
                result = (
                    await tool.function(**call_args)
                    if inspect.iscoroutinefunction(tool.function)
                    else tool.function(**call_args)
                )
            finally:
                _tool_execution_measurement.reset(measurement_token)
            if isinstance(result, ToolOutput):
                content = result.content
                media = list(result.media)
            else:
                content = str(result)
                media = []

            # hook 只见文本——media 是引用元数据，hook 无权改写
            modified_result = await hooks.invoke_async(
                "after_tool_call",
                content,
                tool_name=tc.name,
                tool_args=tc.arguments,
                tool_call_id=tc.id,
            )
            if modified_result is not None:
                content = modified_result

            return finish(content, success=True, media=media)
        except ToolError as e:
            record_error("tool", "error")
            return finish(str(e), success=False)
        except Exception as e:
            record_error("tool", "exception")
            return finish(f"Error executing tool '{tc.name}': {e}", success=False)


def _maybe_truncate(result: str) -> str:
    """Truncate tool result if it exceeds configured threshold.

    Full result is spilled to a file (see ``wing.spill``) so the agent can read
    it back via the Read tool if needed.
    """
    cfg = get_config().tool_result_truncate
    if cfg.max_length is None or cfg.max_length < 0:
        return result
    return truncate_with_spill(
        result,
        max_length=cfg.max_length,
        keep_chars=cfg.keep_chars,
        wing_home=get_wing_home(),
    )
