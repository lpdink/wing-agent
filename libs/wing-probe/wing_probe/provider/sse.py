"""SSE 编码器 —— 剧本 Turn → OpenAI 兼容及 Anthropic 帧。

刻意不依赖 wing 侧的 SSE 实现：这是"外来生产者"的独立实现，帧形态按公开
协议（``data: {chunk}\\n\\n`` 帧 + ``data: [DONE]`` 终止；``choices[0].delta``
携带 ``content`` / ``reasoning_content`` / ``tool_calls[]`` 增量；末帧带
``usage``）写死，漂移以"场景全红"暴露。

每帧带一个**通道标记**（``SSEFrame.kind``，闭合词表见 :data:`FRAME_KINDS`）：它说明这一帧
会变成客户端的哪条 delta 通道，与帧内容一起在组装时确定（不解析载荷反推）。

分片与延迟：``Turn.chunk`` 决定 thinking / text 的分片粒度；``ToolCall.cut``
决定参数 JSON 的切断点；``Turn.delay`` 是**除首帧外**每帧前的等待秒数
（由 server 逐帧 sleep）；``Turn.first_delay`` 给定则取代**首个内容帧**上的
``delay``（撑开「首帧未到」的窗口，其余帧仍按 ``delay`` 的节奏）。非流式响应
（压缩调用）没有分片，整段等待取 ``first_delay``（缺省回落到 ``delay``）。
"""

from __future__ import annotations

import json
from collections.abc import Sequence
from dataclasses import dataclass
from typing import Any

from wing_probe.provider.script import Turn, Usage, resolve_call_id

SSE_CONTENT_TYPE = "text/event-stream; charset=utf-8"
DONE_TEXT = "data: [DONE]\n\n"

#: 帧的通道标记（闭合词表）：这一帧会变成客户端的哪条 delta 通道。
#:
#: - ``content``：正文增量（``delta.content``）→ 客户端 ``text`` 事件；
#: - ``thinking``：推理增量（``delta.reasoning_content``）→ 客户端 ``reasoning`` 事件；
#: - ``tool_call``：工具参数增量（``delta.tool_calls[]``）→ 客户端 ``tool_call_stream`` 事件；
#: - ``meta``：不携带增量（role 空帧 / finish_reason 帧 / usage 帧 / ``[DONE]``）→ 无 delta 事件。
FRAME_KINDS = frozenset({"content", "thinking", "tool_call", "meta"})


@dataclass(frozen=True)
class SSEFrame:
    """一个 SSE 帧：``data: {json}``、终止帧 ``data: [DONE]``，或原样文本 ``raw``。

    ``raw`` 是剧本噪声（``Turn.noise``）的载体：一段原样写出的字节（注释行 /
    非 JSON 载荷 / 无冒号行 / 未知事件类型 / 流中 error 事件）。字节里**可以**
    含 ``data:`` 行（那是最常见的噪声形态），但本帧**不携带解析后的载荷**
    （``data`` 为 None），因此不进发射时刻账本——账本只数 ``data:`` 对象帧
    （见 :class:`wing_probe.provider.server.FrameEmit`）。
    """

    data: dict[str, Any] | None
    delay: float = 0.0
    kind: str = "meta"
    """通道标记（:data:`FRAME_KINDS` 之一）。"""
    event: str | None = None
    raw: str | None = None
    """原样文本（非 ``data:`` 载荷帧时使用；与 ``data`` 互斥）。"""

    def __post_init__(self) -> None:
        if self.kind not in FRAME_KINDS:
            raise ValueError(
                f"unknown frame kind {self.kind!r}; expected one of {sorted(FRAME_KINDS)}"
            )
        if self.raw is not None and self.data is not None:
            raise ValueError("SSEFrame.raw cannot carry a data payload")

    @property
    def text(self) -> str:
        if self.raw is not None:
            return self.raw
        if self.data is None:
            return DONE_TEXT
        prefix = f"event: {self.event}\n" if self.event else ""
        return f"{prefix}data: {json.dumps(self.data, ensure_ascii=False)}\n\n"

    def encode(self) -> bytes:
        return self.text.encode("utf-8")


def done_frame() -> SSEFrame:
    """``data: [DONE]`` 终止帧。"""
    return SSEFrame(data=None)


def noise_frames(blocks: Sequence[str]) -> list[SSEFrame]:
    """噪声块 → 原样帧（``Turn.noise``；空 = 无帧，既有剧本逐字节不变）。"""
    return [SSEFrame(data=None, kind="meta", raw=block) for block in blocks]


def with_noise(frames: list[SSEFrame], turn: Turn) -> list[SSEFrame]:
    """把剧本噪声插进帧序（``Turn.noise_after`` 决定哨所）。

    ``first_frame``（默认）落在首帧之后：响应头与流都已开始；``first_content``
    落在首个内容帧之后——「已经吐了一部分再出错/再插入杂音」的形态，否则
    「半截内容不得提交」这类断言没有素材。既有剧本 noise 为空 ⇒ 帧序逐字节不变。
    """
    if not turn.noise:
        return frames
    noise = noise_frames(turn.noise)
    if turn.noise_after == "first_content":
        index = next(
            (
                i
                for i, frame in enumerate(frames)
                if frame.kind in ("content", "thinking", "tool_call")
            ),
            None,
        )
        if index is None:
            raise ValueError("Turn.noise_after=first_content requires a content frame")
        frames[index + 1 : index + 1] = noise
        return frames
    frames[1:1] = noise
    return frames


def chunk_payload(
    *,
    completion_id: str,
    created: int,
    model: str,
    delta: dict[str, Any] | None = None,
    finish_reason: str | None = None,
    usage: Usage | None = None,
) -> dict[str, Any]:
    """一个 ``chat.completion.chunk`` 载荷。

    带 usage 的帧按协议给 ``choices: []``（usage 与选择无关）。
    """
    payload: dict[str, Any] = {
        "id": completion_id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [],
    }
    if usage is not None:
        payload["usage"] = usage.to_wire()
    else:
        payload["choices"] = [
            {"index": 0, "delta": dict(delta or {}), "finish_reason": finish_reason}
        ]
    return payload


def frame_delay(turn: Turn, index: int) -> float:
    """第 ``index`` 个载荷帧之前的等待秒数。

    首帧不等待（服务端要尽快把响应头交出去）；``first_delay`` 给定时取代
    第 1 帧——**首个内容帧**——上的 ``delay``，其余帧仍按 ``delay`` 的节奏。
    窗口撑开与流式节奏因此可以各自表达，不会互相放大。
    """
    if index == 0:
        return 0.0
    if index == 1 and turn.first_delay is not None:
        return turn.first_delay
    return turn.delay


def stream_frames(
    turn: Turn,
    *,
    turn_index: int,
    model: str,
    completion_id: str,
    created: int,
) -> list[SSEFrame]:
    """一轮的完整 SSE 帧序列（含 usage 末帧与 ``[DONE]``）。

    帧序：role 空帧 → thinking 分片 → text 分片 → tool_calls 增量分片
    → finish_reason 帧（``turn.truncated`` 时跳过——流被上游切断，无终结
    信号）→ usage 帧 → ``[DONE]``。

    逐帧等待见 :func:`frame_delay`（``first_delay`` 落在首个内容帧上）。每帧的
    ``kind`` 在这里一并确定（见 :data:`FRAME_KINDS`）。
    """
    payloads: list[tuple[str, dict[str, Any]]] = [
        (
            "meta",
            chunk_payload(
                completion_id=completion_id,
                created=created,
                model=model,
                delta={"role": "assistant", "content": ""},
            ),
        )
    ]
    for piece in turn.reasoning_chunks():
        payloads.append(
            (
                "thinking",
                chunk_payload(
                    completion_id=completion_id,
                    created=created,
                    model=model,
                    delta={"reasoning_content": piece},
                ),
            )
        )
    for piece in turn.content_chunks():
        payloads.append(
            (
                "content",
                chunk_payload(
                    completion_id=completion_id,
                    created=created,
                    model=model,
                    delta={"content": piece},
                ),
            )
        )
    for call_index, call in enumerate(turn.tool_calls):
        call_id = resolve_call_id(call, turn_index=turn_index, call_index=call_index)
        for piece_index, piece in enumerate(call.argument_chunks()):
            entry: dict[str, Any] = {
                "index": call_index,
                "function": {"arguments": piece},
            }
            if piece_index == 0:
                # 首片携带 id / type / name；后续片只有 index + arguments 增量。
                if not call.omit_id:
                    entry["id"] = call_id
                entry["type"] = "function"
                entry["function"]["name"] = call.name
            payloads.append(
                (
                    "tool_call",
                    chunk_payload(
                        completion_id=completion_id,
                        created=created,
                        model=model,
                        delta={"tool_calls": [entry]},
                    ),
                )
            )
    if not turn.truncated:
        payloads.append(
            (
                "meta",
                chunk_payload(
                    completion_id=completion_id,
                    created=created,
                    model=model,
                    delta={},
                    finish_reason=turn.finish_reason,
                ),
            )
        )
    payloads.append(
        (
            "meta",
            chunk_payload(
                completion_id=completion_id,
                created=created,
                model=model,
                usage=turn.resolved_usage,
            ),
        )
    )

    frames = [
        SSEFrame(data=payload, delay=frame_delay(turn, index), kind=kind)
        for index, (kind, payload) in enumerate(payloads)
    ]
    frames = with_noise(frames, turn)
    frames.append(SSEFrame(data=None, delay=turn.delay))
    return frames


def encode_turn_stream(
    turn: Turn,
    *,
    turn_index: int,
    model: str,
    completion_id: str,
    created: int,
) -> bytes:
    """一轮的完整流式字节载荷（含 ``[DONE]``）——离线对账 / 自测用。"""
    return b"".join(
        frame.encode()
        for frame in stream_frames(
            turn,
            turn_index=turn_index,
            model=model,
            completion_id=completion_id,
            created=created,
        )
    )


def tool_calls_wire(turn: Turn, *, turn_index: int) -> list[dict[str, Any]]:
    """非流式 ``message.tool_calls``（完整参数——切断只影响流式分帧）。"""
    wire: list[dict[str, Any]] = []
    for index, call in enumerate(turn.tool_calls):
        entry: dict[str, Any] = {}
        if not call.omit_id:
            entry["id"] = resolve_call_id(call, turn_index=turn_index, call_index=index)
        entry["type"] = "function"
        entry["function"] = {"name": call.name, "arguments": call.argument_text}
        wire.append(entry)
    return wire


def anthropic_stream_frames(
    turn: Turn, *, turn_index: int, model: str, message_id: str
) -> list[SSEFrame]:
    """Encode scripted thinking / text / tool calls for the Anthropic Messages stream.

    块序与官方一致：``message_start``（带 usage）→ 可选的 ``redacted_thinking``
    块（只有块起点/终点，无 delta）→ ``thinking`` 块（可带 ``signature_delta``）
    → ``text`` 块 → 每工具一 ``tool_use`` 块（``input_json_delta`` 分片）
    → ``message_delta``（usage 与 ``stop_reason``）→ ``message_stop``。
    剧本噪声块（``Turn.noise``）插在 ``message_start`` 之后。
    """
    usage = turn.resolved_usage
    events: list[tuple[str, dict[str, Any]]] = []

    def add(event: str, *, kind: str = "meta", **fields: Any) -> None:
        events.append((kind, {"type": event, **fields}))

    add(
        "message_start",
        message={
            "id": message_id,
            "type": "message",
            "role": "assistant",
            "model": model,
            "content": [],
            # ``usage_in_delta`` = 代理形态：完整 usage **只**随 message_delta 下发，
            # 头帧只留最小字段（官方形态反之）。两种形态都能得到同一份总账，因此
            # 场景必须分别断言——否则删掉一条读取分支不会有任何测试变红。
            "usage": (
                {"output_tokens": 0}
                if turn.usage_in_delta
                else {**usage.to_anthropic_wire(), "output_tokens": 0}
            ),
        },
    )
    index = 0
    if turn.redacted_thinking is not None:
        # 加密推理块：不透明黑盒（无 delta，payload 在块起点给出）。
        add(
            "content_block_start",
            index=index,
            content_block={"type": "redacted_thinking", "data": turn.redacted_thinking},
        )
        add("content_block_stop", index=index)
        index += 1
    for block_type, chunks in (
        ("thinking", turn.reasoning_chunks()),
        ("text", turn.content_chunks()),
    ):
        if chunks:
            add(
                "content_block_start",
                index=index,
                content_block={"type": block_type, block_type: ""},
            )
            for chunk in chunks:
                add(
                    "content_block_delta",
                    kind="content" if block_type == "text" else "thinking",
                    index=index,
                    delta={"type": f"{block_type}_delta", block_type: chunk},
                )
            if block_type == "thinking" and turn.thinking_signature is not None:
                add(
                    "content_block_delta",
                    index=index,
                    delta={
                        "type": "signature_delta",
                        "signature": turn.thinking_signature,
                    },
                )
            add("content_block_stop", index=index)
            index += 1
    for call_index, call in enumerate(turn.tool_calls):
        start_block: dict[str, Any] = {
            "type": "tool_use",
            "input": {},
            "name": call.name,
        }
        if not call.omit_id:
            start_block["id"] = resolve_call_id(
                call, turn_index=turn_index, call_index=call_index
            )
        add(
            "content_block_start",
            index=index,
            content_block=start_block,
        )
        for chunk in call.argument_chunks():
            add(
                "content_block_delta",
                kind="tool_call",
                index=index,
                delta={"type": "input_json_delta", "partial_json": chunk},
            )
        add("content_block_stop", index=index)
        index += 1
    if not turn.truncated:
        stop_reason = {
            "tool_calls": "tool_use",
            "stop": "end_turn",
            "length": "max_tokens",
        }.get(turn.finish_reason, turn.finish_reason)
        delta_usage: dict[str, Any] = {"output_tokens": usage.completion_tokens}
        if turn.usage_in_delta:
            # 代理风格：input 与缓存两项也随 message_delta 下发（官方版本只给
            # output_tokens，完整 usage 在 message_start）。
            delta_usage = {**usage.to_anthropic_wire()}
        add(
            "message_delta",
            delta={"stop_reason": stop_reason},
            usage=delta_usage,
        )
        add("message_stop")
    frames = [
        SSEFrame(
            data=data, delay=frame_delay(turn, index), kind=kind, event=data["type"]
        )
        for index, (kind, data) in enumerate(events)
    ]
    return with_noise(frames, turn)


def completion_response(
    turn: Turn,
    *,
    turn_index: int,
    model: str,
    completion_id: str,
    created: int,
) -> dict[str, Any]:
    """非流式 ``chat.completion`` 响应（压缩调用走这条路）。"""
    message: dict[str, Any] = {"role": "assistant", "content": turn.text or ""}
    if turn.thinking is not None:
        message["reasoning_content"] = turn.thinking
    if turn.tool_calls:
        message["tool_calls"] = tool_calls_wire(turn, turn_index=turn_index)
    return {
        "id": completion_id,
        "object": "chat.completion",
        "created": created,
        "model": model,
        "choices": [
            {
                "index": 0,
                "message": message,
                "finish_reason": turn.finish_reason,
            }
        ],
        "usage": turn.resolved_usage.to_wire(),
    }


def anthropic_message_response(
    turn: Turn, *, turn_index: int, model: str, message_id: str
) -> dict[str, Any]:
    """非流式 ``message`` 响应（Anthropic Messages API；压缩调用走这条路）。

    块数组与流式路径同形（thinking / redacted_thinking / text / tool_use），
    ``stop_reason`` 按协议词表映射，usage 用 Anthropic 口径（``input_tokens``
    只是非缓存部分）。
    """
    usage = turn.resolved_usage
    content: list[dict[str, Any]] = []
    if turn.redacted_thinking is not None:
        content.append({"type": "redacted_thinking", "data": turn.redacted_thinking})
    if turn.thinking is not None:
        content.append(
            {
                "type": "thinking",
                "thinking": turn.thinking,
                "signature": turn.thinking_signature or "",
            }
        )
    if turn.text:
        content.append({"type": "text", "text": turn.text})
    for call_index, call in enumerate(turn.tool_calls):
        try:
            parsed = json.loads(call.argument_text)
        except ValueError:
            parsed = {}
        block: dict[str, Any] = {"type": "tool_use"}
        if not call.omit_id:
            block["id"] = resolve_call_id(
                call, turn_index=turn_index, call_index=call_index
            )
        block["name"] = call.name
        block["input"] = parsed if isinstance(parsed, dict) else {}
        content.append(block)
    stop_reason = {
        "tool_calls": "tool_use",
        "stop": "end_turn",
        "length": "max_tokens",
    }.get(turn.finish_reason, turn.finish_reason)
    return {
        "id": message_id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": None,
        "usage": usage.to_anthropic_wire(),
    }


__all__ = [
    "DONE_TEXT",
    "FRAME_KINDS",
    "SSE_CONTENT_TYPE",
    "SSEFrame",
    "anthropic_message_response",
    "anthropic_stream_frames",
    "chunk_payload",
    "completion_response",
    "done_frame",
    "encode_turn_stream",
    "frame_delay",
    "stream_frames",
    "tool_calls_wire",
]
