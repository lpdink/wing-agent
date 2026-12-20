"""共享 Provider 事件收口器。

适配器只搬运协议载荷到内部事件。领域响应、块所有权和工具参数终结全部
在这里完成，因而同步和流式输入使用同一套判据。
"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Iterable

from wing.provider.base import PendingToolView, parse_tool_args, pending_views
from wing.provider.events import (
    BlockFinished,
    BlockStarted,
    GenerationFinished,
    ProviderEvent,
    ProviderFailure,
    TextDelta,
    ThinkingSignatureDelta,
    ToolArgumentsDelta,
    UsageSnapshot,
)
from wing.schema import (
    ContentBlock,
    LLMResponse,
    LLMUsage,
    PendingCall,
    TextBlock,
    ThinkingBlock,
    ToolCall,
    ToolCallDelta,
    ToolUseBlock,
)


@dataclass
class _BlockState:
    kind: str
    tool_id: str = ""
    tool_name: str = ""
    signature: str | None = None
    redacted: bool = False
    text_chunks: list[str] = field(default_factory=list)
    argument_chunks: list[str] = field(default_factory=list)
    emitted_argument_len: int = 0
    finished: bool = False
    parsed_arguments: dict | None = None
    arguments_error: str | None = None
    pending_arguments_cache: str | None = None
    pending_arguments_parts: int = 0

    @property
    def arguments(self) -> str:
        return "".join(self.argument_chunks)

    @property
    def pending_arguments(self) -> str:
        if self.pending_arguments_cache is None or self.pending_arguments_parts != len(
            self.argument_chunks
        ):
            self.pending_arguments_cache = self.arguments
            self.pending_arguments_parts = len(self.argument_chunks)
        return self.pending_arguments_cache


class ProviderAssemblyError(RuntimeError):
    """响应收口器拒绝把失败尝试伪装成成功终帧。"""


class ResponseAssembler:
    """将 Provider 事件转换为 ``LLMResponse`` 和最终 content blocks。"""

    def __init__(self, model: str = "", request_id: str = "") -> None:
        self.model = model
        self.request_id = request_id
        self._blocks: dict[int, _BlockState] = {}
        self._usage = UsageSnapshot(request_id=request_id)
        self._stop_reason: str | None = None
        self._empty = False
        self._tool_attempted = False
        self.first_token_ts: float | None = None
        self._final_tool_calls: list[ToolCall] = []
        self._failure: ProviderFailure | None = None

    @property
    def stop_reason(self) -> str | None:
        return self._stop_reason

    @property
    def usage(self) -> UsageSnapshot:
        return self._usage

    @property
    def failure(self) -> ProviderFailure | None:
        return self._failure

    def consume(
        self,
        events: Iterable[ProviderEvent],
        *,
        first_chunk_rt_ms: float = 0.0,
        tokens_per_sec: float = 0.0,
    ) -> LLMResponse | None:
        """消费一个上游帧对应的事件批次并生成一个增量响应。"""
        content: list[str] = []
        thinking: list[str] = []
        tool_deltas: list[ToolCallDelta] = []
        new_tool_calls: list[ToolCall] = []
        saw_tool = False
        frame_has_usage = False
        should_emit = False

        for event in events:
            if isinstance(event, BlockStarted):
                should_emit = True
                block = self._blocks.get(event.index)
                if block is None:
                    block = _BlockState(
                        kind=event.kind,
                        tool_id=event.tool_id,
                        tool_name=event.tool_name,
                        signature=event.signature,
                        redacted=event.redacted,
                    )
                    self._blocks[event.index] = block
                else:
                    previous_id = block.tool_id
                    if event.tool_id:
                        block.tool_id = event.tool_id
                    if event.tool_name:
                        block.tool_name = event.tool_name
                    if block.tool_id and not previous_id:
                        self._append_tool_delta(block, tool_deltas)
                saw_tool |= event.kind == "tool_use"
                self._tool_attempted |= event.kind == "tool_use"
            elif isinstance(event, TextDelta):
                should_emit = True
                block = self._blocks.setdefault(
                    event.index, _BlockState(kind=event.kind)
                )
                block.text_chunks.append(event.text)
                if event.kind == "thinking":
                    thinking.append(event.text)
                else:
                    content.append(event.text)
            elif isinstance(event, ThinkingSignatureDelta):
                block = self._blocks.get(event.index)
                if block is not None:
                    block.signature = (block.signature or "") + event.signature
            elif isinstance(event, ToolArgumentsDelta):
                should_emit = True
                block = self._blocks.get(event.index)
                if block is None:
                    block = _BlockState(kind="tool_use")
                    self._blocks[event.index] = block
                block.argument_chunks.append(event.arguments)
                saw_tool = True
                self._tool_attempted = True
                self._append_tool_delta(
                    block, tool_deltas, new_fragment=event.arguments
                )
            elif isinstance(event, BlockFinished):
                should_emit = True
                block = self._blocks.get(event.index)
                if block is not None and not block.finished:
                    block.finished = True
                    if block.kind == "tool_use":
                        block.parsed_arguments, block.arguments_error = parse_tool_args(
                            block.arguments
                        )
                        new_tool_calls.append(
                            ToolCall(
                                id=block.tool_id,
                                name=block.tool_name,
                                arguments=block.parsed_arguments,
                                arguments_error=block.arguments_error,
                            )
                        )
                        self._final_tool_calls.append(new_tool_calls[-1])
                        if block.tool_id:
                            self._append_tool_delta(block, tool_deltas, is_final=True)
                        saw_tool = True
            elif isinstance(event, UsageSnapshot):
                should_emit = True
                frame_has_usage = True
                self._usage = event
                if event.request_id:
                    self.request_id = event.request_id
            elif isinstance(event, GenerationFinished):
                if self._stop_reason is None and event.stop_reason is not None:
                    self._stop_reason = event.stop_reason
                self._empty = event.empty
            elif isinstance(event, ProviderFailure):
                self._failure = event
                self.request_id = event.request_id or self.request_id
                should_emit = False
                break

        if not should_emit or self._failure is not None:
            return None
        usage = self._usage_model(
            first_chunk_rt_ms=first_chunk_rt_ms,
            tokens_per_sec=tokens_per_sec,
        )
        if not frame_has_usage:
            usage = usage.model_copy(
                update={
                    "prompt_tokens": 0,
                    "completion_tokens": 0,
                    "cached_tokens": 0,
                }
            )
        return LLMResponse(
            content="".join(content) or None,
            reasoning_content="".join(thinking) or None,
            tool_calls=new_tool_calls or None,
            tool_call_deltas=tool_deltas or None,
            tool_attempted=saw_tool,
            usage=usage,
        )

    def finish(
        self,
        *,
        first_chunk_rt_ms: float = 0.0,
        tokens_per_sec: float = 0.0,
        include_usage: bool = True,
        include_flat: bool = True,
    ) -> LLMResponse:
        """生成唯一的权威终帧，未完成工具不会进入最终结果。"""
        if self._failure is not None:
            raise ProviderAssemblyError(self._failure.message)
        usage = self._usage_model(
            first_chunk_rt_ms=first_chunk_rt_ms,
            tokens_per_sec=tokens_per_sec,
        )
        if not include_usage:
            usage = usage.model_copy(
                update={
                    "prompt_tokens": 0,
                    "completion_tokens": 0,
                    "cached_tokens": 0,
                }
            )
        content_blocks = [] if self._empty else self.content_blocks()
        text = (
            "".join(
                block.text for block in content_blocks if isinstance(block, TextBlock)
            )
            or None
        )
        reasoning = (
            "".join(
                block.thinking
                for block in content_blocks
                if isinstance(block, ThinkingBlock) and not block.redacted
            )
            or None
        )
        return LLMResponse(
            content=text if include_flat else None,
            reasoning_content=reasoning if include_flat else None,
            content_blocks=content_blocks,
            tool_calls=list(self._final_tool_calls)
            if include_flat and self._final_tool_calls
            else None,
            tool_attempted=self._tool_attempted,
            usage=usage,
        )

    def content_blocks(self) -> list[ContentBlock]:
        """从同一份块状态构造已完成工具和文本/思考块。"""
        blocks: list[ContentBlock] = []
        ordered = sorted(
            self._blocks.items(),
            key=lambda item: item[0],
        )
        for _, block in ordered:
            if block.kind == "thinking":
                text = "".join(block.text_chunks)
                if text or block.signature or block.redacted:
                    blocks.append(
                        ThinkingBlock(
                            thinking=text,
                            signature=block.signature,
                            redacted=block.redacted,
                        )
                    )
            elif block.kind == "text":
                text = "".join(block.text_chunks)
                if text:
                    blocks.append(TextBlock(text=text))
            elif block.kind == "tool_use" and block.finished:
                blocks.append(
                    ToolUseBlock(
                        id=block.tool_id,
                        name=block.tool_name,
                        input=block.parsed_arguments or {},
                        input_error=block.arguments_error,
                    )
                )
        return blocks

    def unfinished_tool_indexes(self) -> list[int]:
        return sorted(
            index
            for index, block in self._blocks.items()
            if block.kind == "tool_use" and not block.finished
        )

    def _append_tool_delta(
        self,
        block: _BlockState,
        deltas: list[ToolCallDelta],
        *,
        new_fragment: str | None = None,
        is_final: bool = False,
    ) -> None:
        if not block.tool_id:
            return
        if new_fragment is not None:
            fragment = new_fragment
            block.emitted_argument_len += len(new_fragment)
        else:
            raw = block.arguments
            fragment = raw[block.emitted_argument_len :]
            block.emitted_argument_len = len(raw)
        if fragment or is_final:
            deltas.append(
                ToolCallDelta(
                    id=block.tool_id,
                    name=block.tool_name,
                    args_fragment=fragment,
                    is_final=is_final,
                )
            )

    def pending_tool_calls(self) -> list[PendingToolView]:
        pending: dict[int, PendingCall] = {}
        for index, block in self._blocks.items():
            if block.kind == "tool_use" and not block.finished:
                pending[index] = PendingCall(
                    id=block.tool_id,
                    name=block.tool_name,
                    args_buffer=block.pending_arguments,
                )
        return pending_views(pending)

    def unfinished_tool_calls(self) -> int:
        return sum(
            block.kind == "tool_use" and not block.finished
            for block in self._blocks.values()
        )

    def snapshot_blocks(self) -> list[ContentBlock] | None:
        blocks = self.content_blocks()
        return blocks or None

    def _usage_model(
        self, *, first_chunk_rt_ms: float, tokens_per_sec: float
    ) -> LLMUsage:
        return LLMUsage(
            prompt_tokens=self._usage.prompt_tokens,
            completion_tokens=self._usage.completion_tokens,
            cached_tokens=self._usage.cached_tokens,
            first_chunk_rt_ms=first_chunk_rt_ms,
            tokens_per_sec=tokens_per_sec,
            model=self.model,
            request_id=self.request_id,
            stop_reason=self._stop_reason,
        )
