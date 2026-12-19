# wing/aside/runner.py
"""AsideRunner —— 恰好一次模型调用，**没有写能力**。

依赖集刻意只有：provider（共享实例，无状态）· model 名 · RequestOptions · 冻结的
RequestSnapshot · spec · 一个正文增量回调。没有 ContextManager、没有 TrackedList、
没有 SessionStore、没有 ToolExecutor、没有 Inbox、没有 turn accumulator——于是「落盘 /
执行工具 / 进下一轮 / 改状态」在依赖图里**不可表达**（零副作用是结构性保证）。

不复用 `ReActLoop._call_llm`：那条路径绑定 sink 事件、中断补提交、无效轮重试与
accumulator 投影——那是 turn 机器，复用它等于把旁路拖进 turn 生命周期。这里宁可少量
重复（~40 行流消费），不要错误抽象。
"""

from __future__ import annotations

import time
from collections.abc import Callable
from dataclasses import replace
from typing import TYPE_CHECKING

from wing.provider.base import StreamAccumulator
from wing.schema import ContentBlock, LLMUsage, Message

from .spec import (
    DELTA_REASONING,
    DELTA_TEXT,
    PURPOSE_DREAM,
    AsideEmpty,
    AsideProtocolError,
    AsideResult,
    AsideSpec,
    DeltaKind,
)

if TYPE_CHECKING:
    from wing.context.snapshot import RequestSnapshot
    from wing.provider.base import ModelProvider, RequestOptions


class AsideRunner:
    """一次旁路调用：输入是冻结快照 + 一条尾消息，输出是一个值。"""

    async def run(
        self,
        snapshot: "RequestSnapshot",
        spec: AsideSpec,
        *,
        model: str,
        provider: ModelProvider,
        options: "RequestOptions | None" = None,
        stream: bool = True,
        on_delta: Callable[[DeltaKind, str], None] | None = None,
    ) -> AsideResult:
        """发起一次流式调用并组装结果。

        - 请求体 = 快照前缀 + ``spec.tail``（唯一差异），工具**保留完整声明集**
          （那是前缀身份的一部分，删工具 = 碎缓存）；工具调用永不执行。
        - 正文以最终 chunk 的权威 `content_blocks` 为准；增量（正文与 reasoning 各走
          各的 `kind`）只喂 ``on_delta``（卡片观感），不参与结果组装。
        - `stop_reason` 任一带非 None 的帧都取值、usage 取**最后一个**非零帧（最终帧是
          权威值）——与主路径的 `Message.usage` / turn 账同口径（`react_loop._call_llm`
          取 `last_usage`）。已知差异：主路径给**账本**记的是**第一个**非零帧
          （`observed` 守卫，一次调用只记一次账）；上游多帧报 usage 时两边的 prompt /
          cached 可能来自不同帧。标准协议一次调用只有一条非零 usage 帧，因此今天无差。
        - 无权威块数组 → :class:`AsideProtocolError`；正文为空 → :class:`AsideEmpty`
          （只有工具调用时文案点名被尝试的工具）。

        Args:
            stream: 是否流式——必须与主调用一致（I1 把 ``stream`` 列进"必须相同"的
                集合，所以它由调用方按会话事实传入，机制不写死）。
            on_delta: 增量回调 ``(kind, text)``，`kind ∈ {"text", "reasoning"}`
                （``aside_delta``）。reasoning 让等待答案的卡片有东西可显示；
                两条流的权威副本都在终局的 ``aside_done`` 里。
        """
        call_options = (
            replace(options, cache_parts=snapshot.cache_parts)
            if options is not None and snapshot.cache_parts
            else options
        )
        started = time.monotonic()
        content_blocks: list[ContentBlock] | None = None
        last_usage: LLMUsage | None = None
        stop_reason: str | None = None
        accumulator = StreamAccumulator() if spec.purpose == PURPOSE_DREAM else None
        tool_attempted = False

        async for chunk in provider.generate(
            messages=snapshot.extend(spec.tail),
            model=model,
            tools=list(snapshot.tools),
            stream=stream,
            options=call_options,
            accumulator=accumulator,
        ):
            if on_delta is not None:
                # reasoning 与正文分开流：卡片在答案到达前显示最近两行思考。
                if chunk.reasoning_content:
                    on_delta(DELTA_REASONING, chunk.reasoning_content)
                if chunk.content:
                    on_delta(DELTA_TEXT, chunk.content)
            if accumulator is not None and (chunk.tool_calls or chunk.tool_call_deltas):
                tool_attempted = True
            if chunk.usage.stop_reason is not None:
                stop_reason = chunk.usage.stop_reason
            if chunk.usage.prompt_tokens or chunk.usage.completion_tokens:
                last_usage = chunk.usage
            if chunk.content_blocks is not None:
                content_blocks = chunk.content_blocks

        if content_blocks is None:
            raise AsideProtocolError(
                "provider did not emit authoritative content_blocks "
                "(stream ended without a complete block array)"
            )

        message = Message(
            role="assistant",
            content_blocks=content_blocks,
            usage=last_usage,
            stop_reason=stop_reason,
        )
        content = message.content or ""
        tool_calls = message.tool_calls or []
        tools_ignored = tuple(call.name for call in tool_calls)
        if (
            accumulator is not None
            and not tools_ignored
            and (tool_attempted or provider.unfinished_tool_calls(accumulator))
        ):
            raise AsideProtocolError("model attempted an unfinished tool call")
        if not content.strip():
            if tools_ignored:
                raise AsideEmpty(
                    "model returned no text; it attempted tool calls "
                    f"({', '.join(tools_ignored)}) which aside never executes"
                )
            raise AsideEmpty("model returned no text")

        return AsideResult(
            purpose=spec.purpose,
            content=content,
            reasoning_content=message.reasoning_content,
            usage=last_usage or LLMUsage(),
            stop_reason=stop_reason,
            tools_ignored=tools_ignored,
            cache=None,
            model=model,
            provider=getattr(provider, "name", ""),
            duration_ms=int((time.monotonic() - started) * 1000),
        )


__all__ = ["AsideRunner"]
