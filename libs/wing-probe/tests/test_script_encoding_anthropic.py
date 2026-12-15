"""Anthropic 编码器对账（剧本 → ``/v1/messages`` 帧与响应体）。

与 ``test_script_encoding.py``（OpenAI 侧）同构：独立解析器把字节流解析回事件，
逐字段核对块序、usage 口径、噪声块与签名。另外覆盖非流式 ``message`` 响应
（压缩调用在 Anthropic 协议下的形态）。
"""

import json

import httpx
import pytest
from _fake_provider import request_body, running_provider

from wing_probe.provider.script import Script, ToolCall, Turn, Usage
from wing_probe.provider.sse import (
    SSEFrame,
    anthropic_message_response,
    anthropic_stream_frames,
)

MODEL = "probe/anthropic-unit"
MESSAGE_ID = "msg-probe-0"


def parse_events(payload: bytes) -> list[tuple[str, dict]]:
    """把 Anthropic SSE 载荷解析回 ``(event, data)`` 序列（独立于产品实现）。

    只收 JSON 对象载荷帧：剧本噪声（注释行 / 非 JSON / 无冒号行）按协议被跳过——
    这正是被断言的行为，不能让它把解析器搞崩。
    """
    events: list[tuple[str, dict]] = []
    for raw in payload.decode("utf-8").split("\n\n"):
        if not raw.strip():
            continue
        event_name = ""
        data_lines: list[str] = []
        for line in raw.split("\n"):
            if line.startswith("event: "):
                event_name = line[len("event: ") :]
            elif line.startswith("data: "):
                data_lines.append(line[len("data: ") :])
        if not data_lines:
            continue
        try:
            data = json.loads("\n".join(data_lines))
        except ValueError:
            continue
        if not isinstance(data, dict):
            continue
        events.append((event_name, data))
    return events


def encode(turn: Turn, *, turn_index: int = 0) -> tuple[bytes, list[tuple[str, dict]]]:
    frames = anthropic_stream_frames(
        turn, turn_index=turn_index, model=MODEL, message_id=MESSAGE_ID
    )
    payload = b"".join(frame.encode() for frame in frames)
    return payload, parse_events(payload)


def blocks_of(events: list[tuple[str, dict]]) -> list[dict]:
    """按 index 归并出的块（``type`` + 累计文本/参数 + 签名）。"""
    by_index: dict[int, dict] = {}
    for name, data in events:
        index = int(data.get("index", 0))
        if name == "content_block_start":
            block = dict(data["content_block"])
            if block["type"] == "text":
                block.setdefault("text", "")
            by_index[index] = block
        elif name == "content_block_delta":
            block = by_index[index]
            delta = data["delta"]
            kind = delta["type"]
            if kind == "text_delta":
                block["text"] = block.get("text", "") + delta["text"]
            elif kind == "thinking_delta":
                block["thinking"] = block.get("thinking", "") + delta["thinking"]
            elif kind == "signature_delta":
                block["signature"] = block.get("signature", "") + delta["signature"]
            elif kind == "input_json_delta":
                block["partial_json"] = (
                    block.get("partial_json", "") + delta["partial_json"]
                )
    return [by_index[index] for index in sorted(by_index)]


def test_usage_reports_non_cached_input_in_anthropic_terms() -> None:
    """``prompt_tokens`` 是总输入；Anthropic 的 ``input_tokens`` 只放非缓存部分。"""
    usage = Usage(
        prompt_tokens=100,
        completion_tokens=7,
        cached_tokens=60,
        cache_creation_tokens=10,
    )
    assert usage.to_anthropic_wire() == {
        "input_tokens": 30,
        "output_tokens": 7,
        "cache_read_input_tokens": 60,
        "cache_creation_input_tokens": 10,
    }
    # OpenAI 载荷口径不变（总输入 + cached 明细）
    assert usage.to_wire()["prompt_tokens"] == 100
    assert usage.to_wire()["prompt_tokens_details"] == {"cached_tokens": 60}


def test_usage_rejects_more_cached_tokens_than_input() -> None:
    with pytest.raises(ValueError, match="exceed prompt tokens"):
        Usage(prompt_tokens=3, cached_tokens=2, cache_creation_tokens=2)


def test_usage_without_cache_omits_cache_fields() -> None:
    assert Usage(prompt_tokens=5, completion_tokens=2).to_anthropic_wire() == {
        "input_tokens": 5,
        "output_tokens": 2,
    }


def test_message_start_and_delta_frame_shape() -> None:
    _, events = encode(
        Turn.of(text="hi", usage=Usage(prompt_tokens=9, completion_tokens=3))
    )
    names = [name for name, _ in events]
    assert names[0] == "message_start"
    assert names[-3:] == ["content_block_stop", "message_delta", "message_stop"]
    # 事件名与载荷的 type 逐帧一致（协议要求）
    assert all(data["type"] == name for name, data in events)

    start = events[0][1]["message"]
    assert start["id"] == MESSAGE_ID
    assert start["role"] == "assistant"
    assert start["model"] == MODEL
    assert start["content"] == []
    assert start["usage"] == {"input_tokens": 9, "output_tokens": 0}

    delta = events[-2][1]
    assert delta["delta"] == {"stop_reason": "end_turn"}
    # 官方版本：message_delta 只给 output_tokens
    assert delta["usage"] == {"output_tokens": 3}


def test_usage_in_delta_moves_the_whole_usage_to_message_delta() -> None:
    """代理风格：完整 usage 只在 ``message_delta``，头帧只留最小字段。

    这条与 ``test_message_start_and_delta_frame_shape`` 互补——两种下发位置各断言
    一次，产品任一条读取分支被删掉都会在对应那一支变红。
    """
    _, events = encode(
        Turn.of(
            text="hi",
            usage=Usage(
                prompt_tokens=100,
                completion_tokens=3,
                cached_tokens=40,
                cache_creation_tokens=5,
            ),
            usage_in_delta=True,
        )
    )
    assert events[0][1]["message"]["usage"] == {"output_tokens": 0}
    delta = events[-2][1]
    assert delta["usage"] == {
        "input_tokens": 55,
        "output_tokens": 3,
        "cache_read_input_tokens": 40,
        "cache_creation_input_tokens": 5,
    }


def test_thinking_block_carries_signature_delta() -> None:
    _, events = encode(
        Turn.of(thinking="想一想", text="答", thinking_signature="sig-abc", chunk=2)
    )
    blocks = blocks_of(events)
    assert [block["type"] for block in blocks] == ["thinking", "text"]
    thinking = blocks[0]
    assert thinking["thinking"] == "想一想"
    assert thinking["signature"] == "sig-abc"
    # signature 只在 thinking 块的 stop 之前出现（块内事件）
    names = [name for name, _ in events]
    stop_index = names.index("content_block_stop")
    sig_index = next(
        index
        for index, (name, data) in enumerate(events)
        if name == "content_block_delta" and data["delta"]["type"] == "signature_delta"
    )
    assert sig_index == stop_index - 1


def test_redacted_thinking_block_precedes_thinking() -> None:
    _, events = encode(
        Turn.of(
            redacted_thinking="ENCRYPTED-PAYLOAD",
            thinking="内省",
            text="答案",
        )
    )
    blocks = blocks_of(events)
    assert [block["type"] for block in blocks] == [
        "redacted_thinking",
        "thinking",
        "text",
    ]
    assert blocks[0]["data"] == "ENCRYPTED-PAYLOAD"
    assert blocks[0].get("thinking") is None
    # 无 delta 的块：起止事件相邻
    names = [name for name, _ in events]
    assert names[1] == "content_block_start"
    assert names[2] == "content_block_stop"


def test_tool_use_block_streams_input_json_deltas() -> None:
    _, events = encode(
        Turn.of(
            tool_calls=[ToolCall("Bash", {"command": "ls"}, cut=4)],
            finish="tool_calls",
        )
    )
    blocks = blocks_of(events)
    assert len(blocks) == 1
    tool = blocks[0]
    assert tool["type"] == "tool_use"
    assert tool["name"] == "Bash"
    assert tool["id"] == "call_0_0"
    assert json.loads(tool["partial_json"]) == {"command": "ls"}
    assert events[-2][1]["delta"] == {"stop_reason": "tool_use"}


def test_finish_reason_maps_to_anthropic_stop_reason() -> None:
    assert encode(Turn.of(text="x", finish="length"))[1][-2][1]["delta"] == {
        "stop_reason": "max_tokens"
    }
    assert encode(Turn.of(text="x", finish="stop_sequence"))[1][-2][1]["delta"] == {
        "stop_reason": "stop_sequence"
    }


def test_truncated_turn_omits_message_stop() -> None:
    _, events = encode(Turn.of(text="x", truncated=True))
    assert [name for name, _ in events][-1] == "content_block_stop"


def test_noise_after_first_content_lands_behind_the_first_delta() -> None:
    """``noise_after="first_content"``：噪声落在首个内容帧之后（半截内容形态）。"""
    payload, events = encode(
        Turn.of(text="abc", chunk=1, noise=(": late\n\n",), noise_after="first_content")
    )
    text = payload.decode("utf-8")
    events_names = [name for name, _ in events]
    assert ": late" in text
    assert text.index('"text_delta"') < text.index(": late"), text
    assert text.index(": late") < text.index("content_block_stop"), text
    assert events_names[0] == "message_start"


def test_noise_after_first_content_requires_a_content_frame() -> None:
    turn = Turn.of(noise=(": late\n\n",), noise_after="first_content")
    with pytest.raises(ValueError, match="requires a content frame"):
        encode(turn)


def test_noise_block_must_be_a_complete_sse_block() -> None:
    with pytest.raises(ValueError, match="complete SSE block"):
        Turn.of(text="x", noise=(": no trailing blank line",))
    with pytest.raises(ValueError, match="noise_after"):
        Turn.of(text="x", noise=(), noise_after="middle")


def test_noise_blocks_are_written_verbatim_after_the_first_frame() -> None:
    noise = (
        ": keep-alive\n\n",
        "data: {not json\n\n",
        "data\n\n",
        'data: {"type":"unknown_event"}\n\n',
    )
    payload, events = encode(Turn.of(text="ok", noise=noise))
    text = payload.decode("utf-8")
    for block in noise:
        assert block in text
    # 噪声不是 data: 载荷帧 ⇒ 解析器看不到它，正文与块序都完整
    assert [name for name, _ in events][0] == "message_start"
    assert blocks_of(events)[0]["text"] == "ok"
    # message_start 之后紧接噪声块
    assert text.index(": keep-alive") < text.index("content_block_start")


def test_noise_is_empty_by_default() -> None:
    """未声明噪声时帧序与「本来就没有噪声这回事」逐帧相同。"""
    with_noise = anthropic_stream_frames(
        Turn.of(text="ok"), turn_index=0, model=MODEL, message_id=MESSAGE_ID
    )
    plain = anthropic_stream_frames(
        Turn.of(text="ok", noise=()), turn_index=0, model=MODEL, message_id=MESSAGE_ID
    )
    assert [frame.text for frame in with_noise] == [frame.text for frame in plain]
    assert not any(frame.raw is not None for frame in with_noise)


def test_raw_frame_cannot_carry_a_payload() -> None:
    with pytest.raises(ValueError, match="cannot carry a data payload"):
        SSEFrame(data={"type": "x"}, raw="data: {}\n\n")
    with pytest.raises(ValueError, match="unknown frame kind"):
        SSEFrame(data=None, kind="noise")


def test_turn_validation_for_anthropic_knobs() -> None:
    with pytest.raises(ValueError, match="thinking_signature needs"):
        Turn.of(text="x", thinking_signature="sig")
    with pytest.raises(ValueError, match="raw SSE text blocks"):
        Turn.of(text="x", noise=(1,))  # ty: ignore[invalid-argument-type]


def test_turn_describe_mentions_anthropic_knobs() -> None:
    described = Turn.of(
        thinking="t",
        thinking_signature="sig",
        redacted_thinking="blob",
        usage_in_delta=True,
        noise=(": x\n\n",),
    ).describe()
    assert "signature='sig'" in described
    assert "redacted_thinking='blob'" in described
    assert "usage_in_delta" in described
    assert "noise=" in described


def test_non_streaming_message_response_carries_blocks_and_usage() -> None:
    payload = anthropic_message_response(
        Turn.of(
            redacted_thinking="blob",
            thinking="内省",
            thinking_signature="sig",
            text="完成",
            usage=Usage(prompt_tokens=12, completion_tokens=4, cached_tokens=2),
        ),
        turn_index=0,
        model=MODEL,
        message_id=MESSAGE_ID,
    )
    assert payload["type"] == "message"
    assert payload["role"] == "assistant"
    assert payload["stop_reason"] == "end_turn"
    assert payload["stop_sequence"] is None
    assert payload["content"] == [
        {"type": "redacted_thinking", "data": "blob"},
        {"type": "thinking", "thinking": "内省", "signature": "sig"},
        {"type": "text", "text": "完成"},
    ]
    assert payload["usage"] == {
        "input_tokens": 10,
        "output_tokens": 4,
        "cache_read_input_tokens": 2,
    }


def test_non_streaming_message_response_parses_tool_input() -> None:
    payload = anthropic_message_response(
        Turn.of(tool_calls=[ToolCall("Bash", {"command": "ls"}, cut=3)]),
        turn_index=2,
        model=MODEL,
        message_id=MESSAGE_ID,
    )
    assert payload["stop_reason"] == "tool_use"
    assert payload["content"] == [
        {
            "type": "tool_use",
            "id": "call_2_0",
            "name": "Bash",
            "input": {"command": "ls"},
        }
    ]
    assert "thinking" not in json.dumps(payload["content"])


def test_non_streaming_message_response_tolerates_malformed_arguments() -> None:
    """坏参数在非流式路径上不炸（input 退化为空对象）。"""
    payload = anthropic_message_response(
        Turn.of(tool_calls=[ToolCall("Bash", "{oops")]),
        turn_index=0,
        model=MODEL,
        message_id=MESSAGE_ID,
    )
    assert payload["content"][0]["input"] == {}


def test_tool_use_without_id_omits_the_field_on_both_paths() -> None:
    """``omit_id``：流式块起点与非流式 ``tool_use`` 都不带 ``id``。"""
    turn = Turn.of(tool_calls=[ToolCall("Bash", {"command": "ls"}, omit_id=True)])
    payload = anthropic_message_response(
        turn, turn_index=0, model=MODEL, message_id=MESSAGE_ID
    )
    assert payload["content"] == [
        {"type": "tool_use", "name": "Bash", "input": {"command": "ls"}}
    ]

    frames = anthropic_stream_frames(
        turn, turn_index=0, model=MODEL, message_id=MESSAGE_ID
    )
    starts = [
        frame.data["content_block"]
        for frame in frames
        if frame.data is not None
        and frame.data["type"] == "content_block_start"
        and frame.data["content_block"]["type"] == "tool_use"
    ]
    assert len(starts) == 1
    assert "id" not in starts[0]
    assert starts[0]["name"] == "Bash"


@pytest.mark.asyncio
async def test_server_answers_anthropic_non_streaming_call() -> None:
    async with running_provider() as provider:
        provider.register(MODEL, Script(Turn.of(text="<summary/>")))
        async with httpx.AsyncClient(
            base_url=provider.url, timeout=10.0, trust_env=False
        ) as client:
            response = await client.post(
                "/v1/messages", json=request_body(MODEL, stream=False)
            )
            assert response.status_code == 200
            payload = response.json()
            assert payload["type"] == "message"
            assert payload["content"] == [{"type": "text", "text": "<summary/>"}]
            assert payload["usage"] == {"input_tokens": 0, "output_tokens": 0}
        logged = provider.requests.get(MODEL)
        assert logged.stream is False
        assert logged.path == "/v1/messages"


@pytest.mark.asyncio
async def test_server_streams_anthropic_thinking_and_noise() -> None:
    async with running_provider() as provider:
        provider.register(
            MODEL,
            Script(
                Turn.of(
                    thinking="内省",
                    text="答",
                    thinking_signature="sig",
                    noise=('event: error\ndata: {"type":"ping"}\n\n',),
                )
            ),
        )
        async with httpx.AsyncClient(
            base_url=provider.url, timeout=10.0, trust_env=False
        ) as client:
            response = await client.post("/v1/messages", json=request_body(MODEL))
            assert response.status_code == 200
            assert "event: error" in response.text
            events = parse_events(response.content)
        blocks = blocks_of(events)
        assert blocks[0]["thinking"] == "内省"
        assert blocks[0]["signature"] == "sig"
        assert blocks[1]["text"] == "答"
