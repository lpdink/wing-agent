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
from wing.provider.base import (
    ModelProvider,
    PendingToolView,
    RequestOptions,
    StreamAccumulator,
    configured_thinking,
    parse_tool_args,
    pending_views,
)
from wing.provider.openai.serialize import _SerializeMixin
from wing.provider.openai.stream import _OAIStreamState, _StreamMixin
from wing.provider.transport import (
    STREAM_IDLE_TIMEOUT,
    ProviderStreamError,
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
    LLMUsage,
    Message,
    Tool,
    ToolCall,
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
            async for item in self._generate_sync(body, model):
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
        return pending_views(state.pending)

    def unfinished_tool_calls(self, accumulator: StreamAccumulator | None) -> int:
        """未终结 tool call 计数——截断检测；含无 id 的半截调用（无盲区）。"""
        state = accumulator.state if accumulator is not None else None
        if not isinstance(state, _OAIStreamState):
            return 0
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
        self, body: dict, model: str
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
        # 空 choices / 缺 message 折成空响应——与 Anthropic 侧 `content: []` 同判据。不抛：这类响应本来就没有内容可
        # 交付，而抛异常会被 `with_retry(retry_on=None)` 当成抖动重投 10 次（压缩一次 40 万 token 起）。但错误体会被
        # 整条丢掉，留一行带 request_id 的日志当现场。
        choice = choices[0] if choices else {}
        message = choice.get("message") or {}
        if not message:
            log.warning(
                f"openai_compat response carries no message "
                f"(request_id={request_id}, choices={len(choices)}, "
                f"keys={sorted(data)}){payload_error_snippet(data)}"
            )
        # 缺字段 / 显式 null 折成空串与空对象，不在解析里抛（与流式路径同一条判据）。
        tool_calls: list[ToolCall] = []
        for tc in message.get("tool_calls") or []:
            function = tc.get("function") or {}
            args, args_error = parse_tool_args(function.get("arguments") or "")
            tool_calls.append(
                ToolCall(
                    id=tc.get("id") or "",
                    name=function.get("name") or "",
                    arguments=args,
                    arguments_error=args_error,
                )
            )

        prompt_tokens, completion_tokens, cached_tokens = _usage_of(
            data.get("usage") or {}
        )

        yield LLMResponse(
            content=message.get("content"),
            reasoning_content=message.get("reasoning_content"),
            tool_calls=tool_calls or None,
            tool_attempted=bool(message.get("function_call")),
            content_blocks=self._build_content_blocks(
                message.get("reasoning_content"), message.get("content"), tool_calls
            ),
            usage=LLMUsage(
                prompt_tokens=prompt_tokens,
                completion_tokens=completion_tokens,
                cached_tokens=cached_tokens,
                # 非流式没有逐 token 时序：首 token RT 不可知，退化为整个请求耗时
                first_chunk_rt_ms=elapsed * 1000,
                tokens_per_sec=completion_tokens / elapsed if elapsed > 0 else 0.0,
                model=model,
                request_id=request_id,
                stop_reason=choice.get("finish_reason"),
            ),
        )

    # ─── Streaming ────────────────────────────────────────────────

    async def _generate_stream(
        self, body: dict, model: str, accumulator: StreamAccumulator | None = None
    ) -> AsyncIterator[LLMResponse]:
        t0 = time.monotonic()
        req = self._client.build_request("POST", "/chat/completions", json=body)
        resp = await open_stream(self._client, req, self.timeout_first_chunk)

        request_id = resp.headers.get("x-request-id", "")
        # 响应头到达时刻（首包 RT）——只是首 token RT 的兜底：本地/自建服务端
        # 常常先把流打开（头 + 空 role 帧）再排队/预填充，头到得早不说明有生成。
        header_rt_ms = (time.monotonic() - t0) * 1000
        log.info("[DONE] openai_compat response header received")

        # 累积状态装入 caller 持有的容器（每次尝试重置——重试重传时
        # 快照只反映当前尝试，与消费者看到的内容一致）
        state = _OAIStreamState()
        if accumulator is not None:
            accumulator.state = state

        def ttft_ms() -> float:
            """首 token RT：请求发出 → 首个正文/思考/tool 增量到达。

            流内尚未产出任何生成（空响应 / 立即失败）时退回首包 RT——一个
            下界，不代表完整等待（空流可以持续任意久）。
            """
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

                error = chunk.get("error")
                if error is not None or chunk.get("type") == "error":
                    # 重试退避期间若被打断，不能从快照补提交已失败的正文。
                    if accumulator is not None:
                        accumulator.state = None
                    if error is not None and not isinstance(error, dict):
                        chunk["error"] = {"message": str(error)}
                    raise ProviderStreamError(chunk)

                choices = chunk.get("choices") or []
                choice = choices[0] if choices else None
                delta = choice.get("delta", {}) if choice else {}

                # Usage（通常在最后一个 chunk）
                prompt_tokens, completion_tokens, cached_tokens = _usage_of(
                    chunk.get("usage") or {}
                )

                reasoning = delta.get("reasoning_content")
                content = delta.get("content")

                if reasoning:
                    state.reasoning_chunks.append(reasoning)
                if content:
                    state.content_chunks.append(content)

                # 正文 / 思考 / tool 参数增量都是模型解码产出，都要打点：纯 tool call 响应缺了 tool 分支，decode TPS
                # 恒为 0。按原始 delta 判断而非解析产物（首片可能只带 id / name）；该时刻同时是首 token RT 的计时点。
                if state.first_token_ts is None and (
                    content or reasoning or delta.get("tool_calls")
                ):
                    state.first_token_ts = time.monotonic()

                # 终止原因（stop / length / tool_calls）——首个非空值生效
                if state.stop_reason is None and choice is not None:
                    state.stop_reason = choice.get("finish_reason")

                tcs, deltas = (
                    self._process_tool_deltas(choice, state.pending)
                    if choice
                    else (None, None)
                )
                if tcs:
                    state.final_tool_calls.extend(tcs)

                decode_tps = 0.0
                if completion_tokens > 0 and state.first_token_ts is not None:
                    decode_elapsed = time.monotonic() - state.first_token_ts
                    if decode_elapsed > 0:
                        decode_tps = completion_tokens / decode_elapsed

                chunk_usage = LLMUsage(
                    prompt_tokens=prompt_tokens,
                    completion_tokens=completion_tokens,
                    cached_tokens=cached_tokens,
                    first_chunk_rt_ms=ttft_ms(),
                    tokens_per_sec=decode_tps,
                    model=model,
                    request_id=request_id,
                    # 此刻已知的终止原因（标准帧序下 usage 帧在 finish_reason 之后到达）：带上它直播路径才看得到
                    # length ≠ stop。帧序反了也不丢——终结帧永远携带权威值，取值侧按帧全量捕获。
                    stop_reason=state.stop_reason,
                )

                yield LLMResponse(
                    content=content,
                    reasoning_content=reasoning,
                    tool_calls=tcs,
                    tool_call_deltas=deltas,
                    tool_attempted=bool(
                        delta.get("tool_calls") or delta.get("function_call")
                    ),
                    usage=chunk_usage,
                )

            # 流结束：产出权威 content_blocks（ReActLoop 以此为 Message 唯一组装依据）。usage 只带零 token 元
            # 信息——非零 usage 已由带内 usage chunk 触发过 metrics 发射，此处再附着会造成 token 双计。
            # stop_reason 随最终 usage 传导（截断审计：length ≠ stop）。
            yield LLMResponse(
                content_blocks=self._build_content_blocks(
                    "".join(state.reasoning_chunks) or None,
                    "".join(state.content_chunks) or None,
                    state.final_tool_calls,
                ),
                usage=LLMUsage(
                    first_chunk_rt_ms=ttft_ms(),
                    model=model,
                    request_id=request_id,
                    stop_reason=state.stop_reason,
                ),
            )
        finally:
            await resp.aclose()
