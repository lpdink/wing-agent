# wing/provider/openai/provider.py
"""OpenAI 兼容协议 Provider — 基于 httpx 实现。

实现按子包内三层切分：请求期消息序列化在 ``serialize``，流状态与处理器在
``stream``；本模块承载 provider 对象（生命周期 / 公共 API / 状态 / 请求构造 / 泵）。
"""

from __future__ import annotations

import copy

import time
from typing import TYPE_CHECKING, Any, AsyncIterator

import httpx

from wing.common.logger import log
from wing.config import get_headers
from wing.provider.assembler import ResponseAssembler
from wing.provider.events import (
    BlockFinished,
    BlockStarted,
    GenerationFinished,
    TextDelta,
    ToolArgumentsDelta,
    UsageSnapshot,
)
from wing.provider.base import (
    ModelProvider,
    PendingToolView,
    RequestOptions,
    StreamAccumulator,
    configured_thinking,
    pending_views,
)
from wing.provider.openai.serialize import _SerializeMixin
from wing.provider.openai.stream import _OAIStreamState, _StreamMixin
from wing.provider.transport import (
    STREAM_IDLE_TIMEOUT,
    await_post,
    make_http_limits,
    make_http_timeout,
    open_stream,
    parse_json_event,
    parse_sse_stream,
    payload_error_snippet,
)
from wing.schema import (
    CachePart,
    LLMResponse,
    Message,
    Tool,
)
from wing.schema.cache import SYSTEM_WIRE, tools_label

if TYPE_CHECKING:
    from wing.config import ProviderConfig


def _usage_of(usage_data: dict) -> tuple[int, int, int]:
    """OpenAI usage 载荷 → ``(prompt_tokens, completion_tokens, cached_tokens)``。

    非流式响应与流内 usage chunk 都走这里：同一个解包写两遍时，新增一个 usage
    维度必然会漏一处。
    """
    return (
        usage_data.get("prompt_tokens", 0),
        usage_data.get("completion_tokens", 0),
        (usage_data.get("prompt_tokens_details", {}) or {}).get("cached_tokens", 0)
        or 0,
    )


class OpenAICompatProvider(_SerializeMixin, _StreamMixin, ModelProvider):
    """OpenAI 兼容协议 provider（httpx 实现）。

    无状态：实例只含配置与连接池；会话级参数（session id / 会话媒体 / 开关）
    经 `generate(..., options=RequestOptions)` 注入（见 ModelProvider）。
    """

    def __init__(self, config: ProviderConfig) -> None:
        super().__init__()
        self._config = config
        self.base_url = config.api_url
        self.timeout_first_chunk = config.timeout_first_chunk
        self.timeout_total = config.timeout_total
        self.explicit_cache_mode = config.explicit_cache_mode
        # 深拷贝：配置里的 extra_body 是共享只读源——任何路径都不得写穿它。
        self._extra_body: dict = copy.deepcopy(config.extra_body)
        # enable_thinking / preserve_thinking 默认随每个请求发送（用户 extra_body 的显式值优先）。preserve_thinking 尤为
        # 关键——缺它则多轮工具回合间 thinking 被服务端剥离。会话级覆盖在请求期经 options 注入。
        self._extra_body.setdefault("enable_thinking", True)
        self._extra_body.setdefault("preserve_thinking", True)

        headers = get_headers()
        headers["Authorization"] = f"Bearer {config.api_key}"
        headers["Content-Type"] = "application/json"

        limits = make_http_limits(config.max_connections)
        # 缺省（None）不传 limits——沿用 httpx 默认池（契约见 make_http_limits）。
        limits_kwargs: dict[str, Any] = {} if limits is None else {"limits": limits}
        self._client = httpx.AsyncClient(
            base_url=self.base_url,
            headers=headers,
            timeout=make_http_timeout(),
            **limits_kwargs,
        )
        log.info(f"OpenAICompatProvider initialized: {self.base_url}")

    # ─── Public API ───────────────────────────────────────────────

    async def _generate(
        self,
        messages: list[Message],
        model: str,
        tools: list[Tool] | None = None,
        stream: bool = False,
        accumulator: StreamAccumulator | None = None,
        options: RequestOptions | None = None,
    ) -> AsyncIterator[LLMResponse]:
        options = options or RequestOptions()
        log.info(
            f"[BEGIN] openai_compat call {model} with {len(messages)} stream:{stream}"
        )
        body = self._build_body(messages, model, tools, stream, options)

        if stream:
            async for item in self._generate_stream(body, model, accumulator):
                yield item
        else:
            async for item in self._generate_sync(body, model, accumulator):
                yield item

    def create_accumulator(self) -> StreamAccumulator:
        return StreamAccumulator()

    def snapshot_blocks(self, accumulator: StreamAccumulator | None) -> list | None:
        """从累积状态提取已生成块——中断补提交路径。

        已终结的 tool call（finish_reason=tool_calls 时解析入 final_tool_calls）
        保留；仍在 pending（参数流未完成）的调用丢弃——半截参数不可解析。
        状态从未填充（流未开始/非流式）返回 None。
        """
        state = accumulator.state if accumulator is not None else None
        if not isinstance(state, _OAIStreamState):
            return None
        if state.assembler is not None:
            return state.assembler.snapshot_blocks()
        if not (
            state.reasoning_chunks or state.content_chunks or state.final_tool_calls
        ):
            return None
        return self._build_content_blocks(
            "".join(state.reasoning_chunks) or None,
            "".join(state.content_chunks) or None,
            state.final_tool_calls,
        )

    def pending_tool_calls(
        self, accumulator: StreamAccumulator | None
    ) -> list[PendingToolView]:
        """未终结 tool 调用投影——数据源 `state.pending`。

        与 `snapshot_blocks` 判定互斥：snapshot 只取 `final_tool_calls`
        （finish_reason=tool_calls 时解析入列并 clear pending），仍在 `pending`
        中的即未终结调用。投影本体见 :func:`wing.provider.base.pending_views`。
        截断检测走 `unfinished_tool_calls()`（不做 id 过滤的计数口径）。
        """
        state = accumulator.state if accumulator is not None else None
        if not isinstance(state, _OAIStreamState):
            return []
        if state.assembler is not None:
            return state.assembler.pending_tool_calls()
        return pending_views(state.pending)

    def unfinished_tool_calls(self, accumulator: StreamAccumulator | None) -> int:
        """未终结 tool call 计数——截断检测；含无 id 的半截调用（无盲区）。"""
        state = accumulator.state if accumulator is not None else None
        if not isinstance(state, _OAIStreamState):
            return 0
        if state.assembler is not None:
            return state.assembler.unfinished_tool_calls()
        return len(state.pending)

    async def _close_transport(self) -> None:
        await self._client.aclose()

    @property
    def thinking(self) -> bool:
        """thinking 的**配置基线**——extra_body 的 enable_thinking 派生值。

        会话级覆盖（options.thinking）优先于此值；本 property 是「无覆盖时
        请求会带什么」的口径（会话侧生效值 = 覆盖 ?? 基线，见
        `WingAgent.thinking`）。
        """
        return configured_thinking("openai", self._extra_body)

    # ─── Request Building ─────────────────────────────────────────

    def _build_body(
        self,
        messages: list[Message],
        model: str,
        tools: list[Tool] | None,
        stream: bool,
        options: RequestOptions | None = None,
    ) -> dict:
        options = options or RequestOptions()
        # 缓存探针：只在开启时收集分段（关闭 = 零额外计算，body 逐字节不变）。cache_control 的断点标记打在最后一帧上
        # ——history 段取打标记**之前**的序列化形态（标记每轮都在移动，计入会让内容没变的相邻两次调用在末段对不上）。
        history_parts: list[CachePart] | None = (
            [] if options.cache_probe is not None else None
        )
        openai_messages = self._serialize_messages(
            messages, model, options, history_parts
        )
        if self.explicit_cache_mode:
            self._apply_cache_control(openai_messages)

        body: dict = {
            "model": model,
            "messages": openai_messages,
            "stream": stream,
        }
        tool_parts: list[CachePart] = []
        if tools:
            body["tools"] = [t.to_openai() for t in tools]
            if history_parts is not None:
                for declared in body["tools"]:
                    part = self.probe_part(
                        tools_label(declared.get("function", {}).get("name", "")),
                        declared,
                    )
                    if part is not None:
                        tool_parts.append(part)
        if stream:
            body["stream_options"] = {"include_usage": True}

        # 会话级 thinking 覆盖：只改 per-request 视图，绝不写穿共享 extra_body。
        extra_body = self._extra_body
        if options.thinking is not None:
            extra_body = {**self._extra_body, "enable_thinking": options.thinking}
        for k, v in extra_body.items():
            if k not in body:
                body[k] = v

        effort = (
            options.reasoning_effort
            if options.reasoning_effort is not None
            else self._config.reasoning_effort
        )
        if effort:
            body["reasoning_effort"] = effort

        # prompt_cache_key（显式缓存模式）：key 来自调用方注入的会话 id（option 缺省即不下发）。已知限制：key 是
        # **本会话**的 session id——fork 出的子会话用自己的 id，若上游按 key 隔离缓存，父→子无法复用同一前缀。
        if self.explicit_cache_mode and options.session_id:
            body["prompt_cache_key"] = options.session_id

        # 分段写进探针：顺序 = tokenize 顺序（system 块 → tools → messages），
        # 其中 system:wire 紧跟 CM 侧段落封口——放末尾会让 history 增长时前缀关系
        # 恒不成立（每次调用都判 prefix_broken）。
        if options.cache_probe is not None:
            wire_part = self.probe_part(
                SYSTEM_WIRE,
                [
                    message
                    for message in body["messages"]
                    if message.get("role") == "system"
                ],
            )
            self.publish_cache_segments(
                options,
                (
                    *options.cache_parts,
                    *([wire_part] if wire_part is not None else []),
                    *tool_parts,
                    *(history_parts or []),
                ),
            )

        return body

    # ─── Non-streaming ────────────────────────────────────────────

    async def _generate_sync(
        self,
        body: dict,
        model: str,
        accumulator: StreamAccumulator | None = None,
    ) -> AsyncIterator[LLMResponse]:
        t0 = time.monotonic()
        resp = await await_post(
            lambda: self._client.post("/chat/completions", json=body),
            self.timeout_total,
        )

        request_id = resp.headers.get("x-request-id", "")
        data = resp.json()
        elapsed = time.monotonic() - t0
        log.info("[DONE] openai_compat sync call")

        choices = data.get("choices") or []
        choice = choices[0] if choices else {}
        message = choice.get("message") or {}
        if not message:
            log.warning(
                f"openai_compat response carries no message "
                f"(request_id={request_id}, choices={len(choices)}, "
                f"keys={sorted(data)}){payload_error_snippet(data)}"
            )

        assembler = ResponseAssembler(model=model, request_id=request_id)
        if accumulator is not None:
            state = _OAIStreamState(assembler=assembler)
            accumulator.state = state

        events = self._sync_events(data, choice, message, request_id)
        assembler.consume(events)
        completion_tokens = _usage_of(data.get("usage") or {})[1]
        yield assembler.finish(
            first_chunk_rt_ms=elapsed * 1000,
            tokens_per_sec=completion_tokens / elapsed if elapsed > 0 else 0.0,
        )

    @staticmethod
    def _sync_events(data: dict, choice: dict, message: dict, request_id: str) -> list:
        events = []
        reasoning = message.get("reasoning_content")
        content = message.get("content")
        if reasoning:
            events.extend(
                (
                    BlockStarted(index=0, kind="thinking"),
                    TextDelta(0, reasoning, "thinking"),
                )
            )
        if content:
            events.extend(
                (BlockStarted(index=1, kind="text"), TextDelta(1, content, "text"))
            )

        for tool_index, tool_call in enumerate(
            message.get("tool_calls") or [], start=2
        ):
            function = tool_call.get("function") or {}
            events.append(
                BlockStarted(
                    index=tool_index,
                    kind="tool_use",
                    tool_id=tool_call.get("id") or "",
                    tool_name=function.get("name") or "",
                )
            )
            arguments = function.get("arguments") or ""
            if arguments:
                events.append(ToolArgumentsDelta(tool_index, arguments))
            events.append(BlockFinished(tool_index))

        usage_data = data.get("usage") or {}
        prompt_tokens, completion_tokens, cached_tokens = _usage_of(usage_data)
        events.append(
            UsageSnapshot(
                prompt_tokens=prompt_tokens,
                completion_tokens=completion_tokens,
                cached_tokens=cached_tokens,
                request_id=request_id,
            )
        )
        events.append(
            GenerationFinished(
                stop_reason=choice.get("finish_reason"),
                empty=not bool(message),
            )
        )
        return events

    # ─── Streaming ────────────────────────────────────────────────

    async def _generate_stream(
        self, body: dict, model: str, accumulator: StreamAccumulator | None = None
    ) -> AsyncIterator[LLMResponse]:
        t0 = time.monotonic()
        req = self._client.build_request("POST", "/chat/completions", json=body)
        resp = await open_stream(self._client, req, self.timeout_first_chunk)

        request_id = resp.headers.get("x-request-id", "")
        header_rt_ms = (time.monotonic() - t0) * 1000
        log.info("[DONE] openai_compat response header received")

        assembler = ResponseAssembler(model=model, request_id=request_id)
        state = _OAIStreamState(assembler=assembler)
        if accumulator is not None:
            accumulator.state = state

        def ttft_ms() -> float:
            if state.first_token_ts is None:
                return header_rt_ms
            return (state.first_token_ts - t0) * 1000

        try:
            async for event in parse_sse_stream(
                resp.aiter_text(),
                timeout=STREAM_IDLE_TIMEOUT,
                context=f"openai_compat {model}",
            ):
                chunk = parse_json_event(event)
                if chunk is None:
                    continue

                choices = chunk.get("choices") or []
                choice = choices[0] if choices else None
                delta = choice.get("delta", {}) if choice else {}
                reasoning = delta.get("reasoning_content")
                content = delta.get("content")
                tool_events = self._stream_events(choice, reasoning, content)

                if reasoning or content or delta.get("tool_calls"):
                    if state.first_token_ts is None:
                        state.first_token_ts = time.monotonic()

                completion_tokens = 0
                if "usage" in chunk:
                    usage_data = chunk.get("usage") or {}
                    prompt_tokens, completion_tokens, cached_tokens = _usage_of(
                        usage_data
                    )
                    tool_events.append(
                        UsageSnapshot(
                            prompt_tokens=prompt_tokens,
                            completion_tokens=completion_tokens,
                            cached_tokens=cached_tokens,
                            request_id=request_id,
                        )
                    )
                if choice is not None and choice.get("finish_reason") == "tool_calls":
                    for index in self._tool_indexes(choice, state):
                        tool_events.append(BlockFinished(index))
                if choice is not None and choice.get("finish_reason") is not None:
                    tool_events.append(GenerationFinished(choice.get("finish_reason")))

                decode_tps = 0.0
                if completion_tokens > 0 and state.first_token_ts is not None:
                    decode_elapsed = time.monotonic() - state.first_token_ts
                    if decode_elapsed > 0:
                        decode_tps = completion_tokens / decode_elapsed
                response = assembler.consume(
                    tool_events,
                    first_chunk_rt_ms=ttft_ms(),
                    tokens_per_sec=decode_tps,
                )
                self._sync_compat_state(state, assembler)
                if response is not None:
                    yield response

            assembler.consume([GenerationFinished()])
            yield assembler.finish(
                first_chunk_rt_ms=ttft_ms(),
                include_usage=False,
                include_flat=False,
            )
            self._sync_compat_state(state, assembler)
        finally:
            await resp.aclose()

    @staticmethod
    def _stream_events(
        choice: dict | None, reasoning: str | None, content: str | None
    ) -> list:
        events = []
        if reasoning:
            events.extend(
                (
                    BlockStarted(index=0, kind="thinking"),
                    TextDelta(0, reasoning, "thinking"),
                )
            )
        if content:
            events.extend(
                (BlockStarted(index=1, kind="text"), TextDelta(1, content, "text"))
            )
        for tool_call in (choice or {}).get("delta", {}).get("tool_calls") or []:
            tool_index = tool_call.get("index", 0) + 2
            function = tool_call.get("function") or {}
            events.append(
                BlockStarted(
                    index=tool_index,
                    kind="tool_use",
                    tool_id=tool_call.get("id") or "",
                    tool_name=function.get("name") or "",
                )
            )
            arguments = function.get("arguments") or ""
            if arguments:
                events.append(ToolArgumentsDelta(tool_index, arguments))
        return events

    @staticmethod
    def _tool_indexes(choice: dict, state: _OAIStreamState) -> list[int]:
        indexes = {
            index + 2
            for index in (
                tc.get("index", 0)
                for tc in choice.get("delta", {}).get("tool_calls") or []
            )
        }
        if state.assembler is not None:
            indexes.update(state.assembler.unfinished_tool_indexes())
        return sorted(indexes)

    @staticmethod
    def _sync_compat_state(
        state: _OAIStreamState, assembler: ResponseAssembler
    ) -> None:
        reasoning, content, final_tools, pending = assembler.compatibility_state()
        state.reasoning_chunks = reasoning
        state.content_chunks = content
        state.stop_reason = assembler.stop_reason
        state.final_tool_calls = final_tools
        state.pending = pending
