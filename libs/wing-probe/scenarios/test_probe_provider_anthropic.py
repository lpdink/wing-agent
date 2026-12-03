"""Anthropic 协议的整机场景：thinking 回放、usage 口径、覆盖开关、中断投影、压缩。

被守的契约（全部经**公开 HTTP / WS** 断言，不 import wing）：

- **thinking 块逐字回放**：``signature_delta`` 累积成块签名，下一条 assistant 消息
  的 ``thinking`` 块带**同一个** signature；``redacted_thinking`` 作为不透明黑盒
  原样回放；空白 thinking 块（零信息）不进权威块数组。
- **usage 口径**：Anthropic 的 ``input_tokens`` 只是非缓存部分，
  ``llm_call_metrics.prompt_tokens`` 必须是**总输入**（含 cache_read 与
  cache_creation）——两条 usage 下发位置（``message_start`` / 代理风格的
  ``message_delta``）都成立。
- **会话级 thinking 覆盖**：``POST /api/session/update {thinking}`` 改的是
  per-request 视图——``anthropic-beta`` 头与 ``thinking`` 键跟着变，
  ``budget_tokens`` 在关闭时从请求体剥离、再启用时原样恢复（配置未被写穿）。
- **中断投影**：tool 参数流中打断时，已终结的正文块提交、半截 tool 块剔除；
  打断前加入的订阅者看到半截参数（活工具卡）。
- **压缩走非流式**：Anthropic 协议下压缩调用是 ``stream=false`` 的
  ``/v1/messages``，响应的块数组被解析成摘要。
"""

from __future__ import annotations

import asyncio
import base64
import hashlib
import json
import struct
import time
import zlib
from collections.abc import AsyncGenerator, Mapping
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Any

import pytest

from wing_probe import Driver, Probe, Session, ToolCall, Turn, Usage, message_semantics

#: 协议旋钮：整套场景都跑 Anthropic 协议（base_url 由 ProbeEnv 指向假 Provider 根）。
ANTHROPIC = {"protocol": "anthropic"}

THINKING_MODEL = "probe/anthropic-thinking"
USAGE_MODEL = "probe/anthropic-usage"
TRUNCATED_MODEL = "probe/anthropic-truncated"
OVERRIDE_MODEL = "probe/anthropic-override"
INTERRUPT_MODEL = "probe/anthropic-interrupt"
COMPACT_MODEL = "probe/anthropic-compact"
CACHE_MODEL = "probe/anthropic-cache-mode"
NOISE_MODEL = "probe/anthropic-noise"
MEDIA_NAME = "probe/anthropic-media"
MEDIA_MODEL: dict[str, Any] = {
    "name": MEDIA_NAME,
    "capabilities": {"vision": True},
}

SIGNATURE = "sig-probe-1"
REDACTED = "ENCRYPTED-PAYLOAD-probe"
FOLLOWUP_GUIDE = "Images read by the preceding tool results are attached below."

#: 配置基线的 thinking：enabled + 用户预算（会话级覆盖不得写穿它）。
THINKING_EXTRA = {"thinking": {"type": "enabled", "budget_tokens": 2048}}
BETA_HEADER = "interleaved-thinking-2025-05-14"


# ── 助手（本文件自足） ────────────────────────────────────────────


def png(width: int = 2, height: int = 2, *, tint: int = 0xE0) -> bytes:
    """合法的最小 PNG（8-bit RGB、真 IDAT/IEND 与 CRC）。"""

    def chunk(tag: bytes, payload: bytes) -> bytes:
        body = tag + payload
        return (
            struct.pack(">I", len(payload)) + body + struct.pack(">I", zlib.crc32(body))
        )

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    pixels = bytes((tint, 0x40, 0x80))
    raw = b"".join(b"\x00" + pixels * width for _ in range(height))
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(raw, 1))
        + chunk(b"IEND", b"")
    )


def write_image(probe: Probe, name: str, data: bytes) -> Path:
    path = probe.workspace / name
    path.write_bytes(data)
    return path


def message_content(message: Mapping[str, Any]) -> list[dict[str, Any]]:
    """请求体里一条消息的 content 块数组（字符串形态归一成单文本块）。"""
    content = message.get("content")
    if isinstance(content, str):
        return [{"type": "text", "text": content}] if content else []
    return [part for part in content or [] if isinstance(part, dict)]


def assistant_wire(probe: Probe, model: str, index: int) -> list[dict[str, Any]]:
    """某次请求体里最后一条 assistant 消息的 content 块数组。"""
    body = probe.request(model, index).body
    messages = body["messages"]
    assistant = [message for message in messages if message["role"] == "assistant"]
    assert assistant, body
    return message_content(assistant[-1])


def image_source(payload: bytes) -> dict[str, Any]:
    return {
        "type": "base64",
        "media_type": "image/png",
        "data": base64.b64encode(payload).decode("ascii"),
    }


def media_id(payload: bytes) -> str:
    return hashlib.sha256(payload).hexdigest()


async def wait_idle(session: Session, *, timeout: float = 10.0) -> str:
    """轮询到会话回到 idle。"""
    deadline = time.monotonic() + timeout
    status = ""
    while time.monotonic() < deadline:
        status = str((await session.info()).get("status"))
        if status == "idle":
            return status
        await asyncio.sleep(0.05)
    raise AssertionError(
        f"session did not return to idle within {timeout}s: {status!r}"
    )


@asynccontextmanager
async def midjoin(
    probe: Probe, session_id: str
) -> AsyncGenerator[dict[str, Any], None]:
    """第二个 client 中途订阅，产出它收到的 ``sync_session`` 快照。"""
    other = await Driver.connect(probe.env)
    try:
        joined = await other.attach(session_id)
        sync = await joined.watch.expect("sync_session", within=5.0)
        yield dict(sync.data)
    finally:
        await other.close()


# ── thinking 块回放 ──────────────────────────────────────────────


@pytest.mark.probe_env(models=[THINKING_MODEL], provider_extra=ANTHROPIC)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_thinking_signature_round_trips_verbatim(probe: Probe) -> None:
    """``signature_delta`` → 块签名 → 下一次请求体逐字回放（击穿 cache 的那类回归）。"""
    probe.register(
        THINKING_MODEL,
        Turn.of(
            thinking="先想一步",
            thinking_signature=SIGNATURE,
            text="answer one",
            usage=Usage(prompt_tokens=40, completion_tokens=5),
        ),
        Turn.of(text="answer two"),
    )
    session = await probe.session(model=THINKING_MODEL, yolo=True)

    first = await session.chat("go")
    assert first.data["subtype"] == "success", first.data
    session.watch.assert_never("error")

    # ① 落盘：assistant 块数组里 thinking 块带同一份签名（推理正文也原样）。
    assistant = [
        message
        for message in probe.history(session).messages()
        if message["role"] == "assistant"
    ][0]
    blocks = message_semantics(assistant)["content_blocks"]
    assert [block["type"] for block in blocks] == ["thinking", "text"], blocks
    assert blocks[0]["thinking"] == "先想一步", blocks[0]
    assert blocks[0]["signature"] == SIGNATURE, blocks[0]

    # ② 下一轮请求体：thinking 块逐字回放（一个字节都不改），且排在 text 之前。
    await session.chat("again")
    replayed = assistant_wire(probe, THINKING_MODEL, 1)
    assert replayed == [
        {"type": "thinking", "thinking": "先想一步", "signature": SIGNATURE},
        {"type": "text", "text": "answer one"},
    ], replayed
    # 首轮请求里没有 assistant 消息（新会话）；正文块只带一条 user 文本。
    first_messages = probe.request(THINKING_MODEL, 0).body["messages"]
    assert [message["role"] for message in first_messages] == ["user"]
    assert message_content(first_messages[0])[0]["text"] == "go"


@pytest.mark.probe_env(models=[THINKING_MODEL], provider_extra=ANTHROPIC)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_redacted_thinking_replays_as_opaque_block(probe: Probe) -> None:
    """加密推理块：不解析、不降级为 text，原样回放 ``redacted_thinking``。"""
    probe.register(
        THINKING_MODEL,
        Turn.of(redacted_thinking=REDACTED, text="redacted round"),
        Turn.of(text="done"),
    )
    session = await probe.session(model=THINKING_MODEL)

    await session.chat("go")
    assistant = [
        message
        for message in probe.history(session).messages()
        if message["role"] == "assistant"
    ][0]
    blocks = message_semantics(assistant)["content_blocks"]
    assert blocks[0]["type"] == "thinking", blocks
    assert blocks[0]["redacted"] is True, blocks[0]
    assert blocks[0]["signature"] == REDACTED, blocks[0]
    # redacted 块的推理正文不参与派生 reasoning_content（不可解析的 payload）
    assert message_semantics(assistant)["reasoning_content"] is None, assistant

    await session.chat("again")
    assert assistant_wire(probe, THINKING_MODEL, 1) == [
        {"type": "redacted_thinking", "data": REDACTED},
        {"type": "text", "text": "redacted round"},
    ]


@pytest.mark.probe_env(models=[THINKING_MODEL], provider_extra=ANTHROPIC)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_whitespace_thinking_block_is_dropped(probe: Probe) -> None:
    """零信息块（空白 thinking、无签名）：不进权威块数组，也不进下一次请求。"""
    probe.register(
        THINKING_MODEL,
        Turn.of(thinking="   ", text="visible"),
        Turn.of(text="done"),
    )
    session = await probe.session(model=THINKING_MODEL)

    await session.chat("go")
    assistant = [
        message
        for message in probe.history(session).messages()
        if message["role"] == "assistant"
    ][0]
    blocks = message_semantics(assistant)["content_blocks"]
    assert [block["type"] for block in blocks] == ["text"], blocks

    await session.chat("again")
    assert assistant_wire(probe, THINKING_MODEL, 1) == [
        {"type": "text", "text": "visible"}
    ]


# ── usage 口径 ──────────────────────────────────────────────────


@pytest.mark.parametrize("usage_in_delta", [False, True])
@pytest.mark.probe_env(models=[USAGE_MODEL], provider_extra=ANTHROPIC)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_prompt_tokens_include_cache_parts(
    probe: Probe, usage_in_delta: bool
) -> None:
    """``prompt_tokens`` = 总输入（含 cache_read / cache_creation），两处 usage 同口径。

    参数化：``usage_in_delta=False`` 是官方形态（完整 usage 在 ``message_start``），
    ``True`` 是代理形态（``message_delta`` 也带 input 与缓存两项）。
    """
    probe.register(
        USAGE_MODEL,
        Turn.of(
            text="usage",
            usage=Usage(
                prompt_tokens=100,
                completion_tokens=7,
                cached_tokens=60,
                cache_creation_tokens=10,
            ),
            usage_in_delta=usage_in_delta,
        ),
    )
    session = await probe.session(model=USAGE_MODEL)

    await session.chat("go")
    metrics = session.watch.events("llm_call_metrics")
    assert len(metrics) == 1, [event.type for event in session.timeline.all()]
    data = metrics[0].data
    assert data["prompt_tokens"] == 100, data
    assert data["completion_tokens"] == 7, data
    assert data["cached_tokens"] == 60, data
    assert data["stop_reason"] == "end_turn", data
    # 非流式的 usage 帧之外，落盘消息也带同一份账（审计面）
    assistant = [
        message
        for message in probe.history(session).messages()
        if message["role"] == "assistant"
    ][0]
    assert assistant["usage"]["prompt_tokens"] == 100, assistant.get("usage")


# ── 会话级 thinking 覆盖 ────────────────────────────────────────


@pytest.mark.probe_env(
    models=[OVERRIDE_MODEL],
    provider_extra={"protocol": "anthropic", "extra_body": THINKING_EXTRA},
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_session_thinking_override_switches_body_and_header(probe: Probe) -> None:
    """会话级覆盖只改 per-request 视图：预算在关闭时剥离、再启用时恢复。"""
    probe.register(
        OVERRIDE_MODEL,
        Turn.of(text="one"),
        Turn.of(text="two"),
        Turn.of(text="three"),
    )
    session = await probe.session(model=OVERRIDE_MODEL)
    http = probe.driver_required.http

    # ① 配置基线：thinking enabled + 用户预算；beta 头随请求携带。
    await session.chat("baseline")
    assert probe.request(OVERRIDE_MODEL, 0).body["thinking"] == {
        "type": "enabled",
        "budget_tokens": 2048,
    }
    assert probe.request(OVERRIDE_MODEL, 0).headers["anthropic-beta"] == BETA_HEADER
    assert (await session.info())["thinking"] is True

    # ② 会话级关闭：body 只留 type=disabled（budget 被剥离），beta 头消失。
    await http.request(
        "POST",
        "/api/session/update",
        body={"session_id": session.session_id, "thinking": False},
    )
    assert (await session.info())["thinking"] is False
    await session.chat("no thinking")
    assert probe.request(OVERRIDE_MODEL, 1).body["thinking"] == {"type": "disabled"}
    assert "anthropic-beta" not in probe.request(OVERRIDE_MODEL, 1).headers

    # ③ 再启用：用户原预算**原样恢复**（覆盖没有写穿 provider 的共享 extra_body）。
    await http.request(
        "POST",
        "/api/session/update",
        body={"session_id": session.session_id, "thinking": True},
    )
    await session.chat("thinking again")
    assert probe.request(OVERRIDE_MODEL, 2).body["thinking"] == {
        "type": "enabled",
        "budget_tokens": 2048,
    }
    assert probe.request(OVERRIDE_MODEL, 2).headers["anthropic-beta"] == BETA_HEADER


# ── 中断投影 ────────────────────────────────────────────────────


@pytest.mark.probe_env(models=[INTERRUPT_MODEL], provider_extra=ANTHROPIC)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_interrupt_mid_tool_args_keeps_text_and_drops_half_call(
    probe: Probe,
) -> None:
    """tool 参数流中打断：正文提交、半截 tool 调用剔除；打断前订阅者看到半截参数。"""
    command = "printf interrupted-tool-args > never.txt"
    probe.register(
        INTERRUPT_MODEL,
        Turn.of(
            text="checking",
            tool_calls=[ToolCall("Bash", {"command": command}, cut=[6, 20])],
            delay=0.08,
        ),
        Turn.of(text="after interrupt"),
    )
    session = await probe.session(model=INTERRUPT_MODEL, yolo=True)

    await session.send("start")
    await session.watch.expect("tool_call_stream", within=15)
    # ① 打断前的中途订阅：活工具卡的素材（原始参数片段，后端不解析）。
    async with midjoin(probe, session.session_id) as snapshot:
        pending = snapshot.get("uncommitted_tools") or []
        assert [entry["tool_name"] for entry in pending] == ["Bash"], snapshot
        assert pending[0]["args_fragment"].startswith('{"comm'), pending[0]
        # 已终结的正文块已可见（快照与中断补提交同源）
        assert snapshot.get("uncommitted") is not None, snapshot

    response = await session.interrupt()
    assert response.get("ok") is True, response
    await session.watch.expect("interrupted", within=15)
    assert await wait_idle(session) == "idle"

    # ② 落盘：assistant 只有正文块，半截 tool_use 不在链上（配对不变量由 teardown 复验）。
    view = probe.history(session)
    assistant = [
        message for message in view.messages() if message["role"] == "assistant"
    ][0]
    blocks = message_semantics(assistant)["content_blocks"]
    assert [block["type"] for block in blocks] == ["text"], blocks
    assert blocks[0]["text"] == "checking", blocks[0]
    assert message_semantics(assistant)["tool_calls"] is None, assistant

    # ③ 被切断的 tool call 从未执行：workspace 无副作用，且会话可继续。
    probe.files.assert_missing("never.txt")
    assert (await session.chat("continue")).data["result"] == "after interrupt"
    # 下一轮请求里没有半截 tool_use（块参数不合法会 400）
    replayed = assistant_wire(probe, INTERRUPT_MODEL, 1)
    assert replayed == [{"type": "text", "text": "checking"}], replayed


# ── 截断轮 ──────────────────────────────────────────────────────


@pytest.mark.probe_env(models=[TRUNCATED_MODEL], provider_extra=ANTHROPIC)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_truncated_tool_stream_retries_and_runs_the_call(probe: Probe) -> None:
    """未收敛的 tool 块（无 message_stop）：判无效轮次 → 续跑 → 补发的调用真实执行。"""
    probe.register(
        TRUNCATED_MODEL,
        Turn.of(
            text="let me check",
            tool_calls=[ToolCall("Bash", {"command": "printf must-not-run > bad.txt"})],
            truncated=True,
        ),
        Turn.of(tool_calls=[ToolCall("Bash", {"command": "printf ok > good.txt"})]),
        Turn.of(text="done"),
    )
    session = await probe.session(model=TRUNCATED_MODEL, yolo=True)

    result = await session.chat("go")
    assert result.data["result"] == "done", result.data
    session.watch.assert_ordered(
        ["notice", "tool_call", "tool_call_result", "turn_result"], since=0
    )
    session.watch.assert_never("error")
    probe.files.assert_missing("bad.txt")
    probe.files.assert_content("good.txt", equals="ok")
    # Anthropic 契约：流没有 message_stop ⇒ 不产出权威块数组（不猜"已生成的内容"），
    # 整轮判无效 → 续跑请求的上下文与首轮**完全一致**（截断内容一个字都不提交）。
    # 这与 OpenAI 路径不同（那边流尾无条件产出块数组、content 会提交），是协议的
    # 显式取舍：没有终结信号时宁可重来。
    retry = probe.context(TRUNCATED_MODEL, 1)
    assert retry.role_sequence() == ["user"], retry.describe()
    assert (
        probe.request(TRUNCATED_MODEL, 1).body["messages"]
        == probe.request(TRUNCATED_MODEL, 0).body["messages"]
    ), retry.describe()


# ── 压缩走非流式 ─────────────────────────────────────────────────


@pytest.mark.probe_env(models=[COMPACT_MODEL], provider_extra=ANTHROPIC)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_compaction_uses_a_non_streaming_messages_call(probe: Probe) -> None:
    """Anthropic 协议下压缩调用是 ``stream=false`` 的 ``/v1/messages``（块数组解析）。"""
    summary = "Task: done. State: compacted. Next: continue."
    probe.register(
        COMPACT_MODEL,
        Turn.of(text="reply one"),
        # 非流式响应带齐四种块（thinking / redacted_thinking / text / tool_use）：
        # 解析器逐个读，摘要正文只取 text，其余块不污染节点也不炸。
        Turn.of(
            redacted_thinking=REDACTED,
            thinking="规划摘要",
            thinking_signature="sig-compact",
            text=f"<summary>{summary}</summary>",
            tool_calls=[ToolCall("Bash", {"command": "must-not-run"})],
            usage=Usage(prompt_tokens=12, completion_tokens=9, cached_tokens=2),
        ),
    )
    session = await probe.session(model=COMPACT_MODEL)
    await session.chat("alpha")

    response = await session.compact()
    # 回执里的两个数字就是压缩调用自己的 usage（Anthropic 非流式响应被解析的
    # 证据）：prompt 12 = input 10 + cache_read 2，completion 9。
    assert response == {"ok": True, "original_tokens": 12, "compressed_tokens": 9}, (
        response
    )
    await session.watch.expect("compact_done", within=15)

    # 压缩调用的线上形态：非流式、打到 /v1/messages、带完整 system + 指令
    compact_request = probe.request(COMPACT_MODEL, 1)
    assert compact_request.stream is False, compact_request.body
    assert compact_request.path == "/v1/messages", compact_request.path
    assert all(
        message["role"] != "assistant" or message["content"]
        for message in compact_request.body["messages"]
    ), compact_request.body
    # 压缩后的链：单条摘要节点（正文里带着模型产出的摘要文本）
    view = probe.history(session)
    messages = view.messages()
    assert len(messages) == 1, view.describe()
    assert messages[0]["content"].startswith("[Compact]"), messages[0]
    assert summary in messages[0]["content"], messages[0]
    # 非文本块不进摘要正文，非流式响应里的 tool_use 也不被执行
    assert "规划摘要" not in messages[0]["content"], messages[0]
    assert "must-not-run" not in json.dumps(
        probe.history(session).records, ensure_ascii=False
    )
    probe.files.assert_missing("must-not-run")


# ── 图片投递形态（inline / followup） ────────────────────────────


@pytest.mark.parametrize(
    "delivery",
    [
        pytest.param(
            "inline",
            marks=pytest.mark.probe_env(
                models=[MEDIA_MODEL],
                provider_extra=ANTHROPIC | {"image_delivery": "inline"},
            ),
        ),
        pytest.param(
            "followup",
            marks=pytest.mark.probe_env(
                models=[MEDIA_MODEL],
                provider_extra=ANTHROPIC | {"image_delivery": "followup"},
            ),
        ),
    ],
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_tool_result_image_delivery_shapes(probe: Probe, delivery: str) -> None:
    """tool_result 里的图片：inline 就地内嵌，followup 挂到连续 tool 段之后的 user 消息。"""
    data = png(3, 2, tint=0x33)
    write_image(probe, "pic.png", data)

    probe.register(
        MEDIA_NAME,
        Turn.of(tool_calls=[ToolCall("ReadImage", {"path": "pic.png"})]),
        Turn.of(text="seen"),
    )
    session = await probe.session(model=MEDIA_NAME, tools=["ReadImage"])
    result = await session.chat("look at pic.png")
    assert result.data["subtype"] == "success", result.data

    body = probe.request(MEDIA_NAME, 1).body
    messages = body["messages"]
    # 三段：user 提问 → assistant tool_use → user（tool_result 所在）
    assert [message["role"] for message in messages] == ["user", "assistant", "user"]
    wire = message_content(messages[-1])
    tool_result = wire[0]
    assert tool_result["type"] == "tool_result", wire
    assert tool_result["tool_use_id"] == "call_0_0", tool_result
    envelope = tool_result["content"]

    if delivery == "inline":
        # 图片就地内嵌在 tool_result 的 content 数组里（文本块一字节未改）。
        assert isinstance(envelope, list), tool_result
        assert [part["type"] for part in envelope] == ["text", "image"], envelope
        assert isinstance(envelope[0]["text"], str) and envelope[0]["text"], envelope
        assert envelope[1]["source"] == image_source(data), envelope[1]
        assert len(wire) == 1, wire
        assert FOLLOWUP_GUIDE not in json.dumps(body, ensure_ascii=False)
    else:
        # tool_result 只留文本；引导文案 + 图片追加在**连续 tool 段之后**
        # （与 tool_result 同属一条 user 消息——两条相邻 user 被合并）。
        assert isinstance(envelope, str), tool_result
        assert [part["type"] for part in wire] == ["tool_result", "text", "image"], wire
        assert wire[1]["text"] == FOLLOWUP_GUIDE, wire[1]
        assert wire[2]["source"] == image_source(data), wire[2]

    # 两种形态下历史都只存引用（不落 base64），且引用 id 是内容寻址的 sha256。
    history = probe.history(session)
    tool_records = [
        message for message in history.messages() if message["role"] == "tool"
    ]
    assert len(tool_records) == 1, history.describe()
    assert [ref["id"] for ref in tool_records[0]["media"]] == [media_id(data)]
    assert base64.b64encode(data).decode() not in history.path.read_text(
        encoding="utf-8"
    )


# ── system 段的 wire 形态（显式缓存开关） ────────────────────────


@pytest.mark.parametrize(
    "explicit_cache_mode",
    [
        pytest.param(
            True,
            marks=pytest.mark.probe_env(models=[CACHE_MODEL], provider_extra=ANTHROPIC),
        ),
        pytest.param(
            False,
            marks=pytest.mark.probe_env(
                models=[CACHE_MODEL],
                provider_extra=ANTHROPIC | {"explicit_cache_mode": False},
            ),
        ),
    ],
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_system_block_shape_follows_the_cache_mode(
    probe: Probe, explicit_cache_mode: bool
) -> None:
    """显式缓存模式：system 是带 ``cache_control`` 的块数组；关闭则是裸字符串。"""
    probe.register(CACHE_MODEL, Turn.of(text="ok"))
    session = await probe.session(model=CACHE_MODEL)

    await session.chat("go")
    body = probe.request(CACHE_MODEL, 0).body

    if explicit_cache_mode:
        assert isinstance(body["system"], list), body["system"]
        assert body["system"][0]["type"] == "text", body["system"]
        assert body["system"][0]["cache_control"] == {"type": "ephemeral"}
        # 末条消息的最后一个非图片块同样带标记
        last = message_content(body["messages"][-1])
        assert last[-1].get("cache_control") == {"type": "ephemeral"}, last
    else:
        assert isinstance(body["system"], str), body["system"]
        assert body["system"] == probe.env.system_prompt, body["system"]
        assert "cache_control" not in json.dumps(body, ensure_ascii=False)


# ── 上游协议的越界/多余事件 ──────────────────────────────────────


@pytest.mark.probe_env(models=[NOISE_MODEL], provider_extra=ANTHROPIC)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_bogus_stream_events_do_not_disturb_the_turn(probe: Probe) -> None:
    """未知 delta 类型、不存在的块 index：跳过即可，正文与工具调用都完整。"""
    probe.register(
        NOISE_MODEL,
        Turn.of(
            text="answer",
            tool_calls=[ToolCall("Bash", {"command": "printf noise-ok > noise.txt"})],
            noise=(
                # 未知 delta 类型
                'data: {"type": "content_block_delta", "index": 0,'
                ' "delta": {"type": "bogus_delta"}}\n\n',
                # 不存在的块 index 的参数增量（上游越界）
                'data: {"type": "content_block_delta", "index": 99,'
                ' "delta": {"type": "input_json_delta", "partial_json": "{}"}}\n\n',
            ),
        ),
        Turn.of(text="done"),
    )
    session = await probe.session(model=NOISE_MODEL, yolo=True)

    result = await session.chat("go")

    assert result.data["result"] == "done", result.data
    session.watch.assert_never("error")
    probe.files.assert_content("noise.txt", equals="noise-ok")
    assert probe.requests.count(NOISE_MODEL) == 2, probe.requests.summary()


@pytest.mark.probe_env(models=[NOISE_MODEL], provider_extra=ANTHROPIC)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_tool_call_with_empty_arguments_is_tolerated(probe: Probe) -> None:
    """``input_json_delta`` 空串 / 无参工具：参数解析为空对象，不抛、不吞。"""
    probe.register(
        NOISE_MODEL,
        Turn.of(tool_calls=[ToolCall("Bash", "")]),
        Turn.of(text="recovered"),
    )
    session = await probe.session(model=NOISE_MODEL, yolo=True)

    result = await session.chat("go")

    # 空参数不是"坏 JSON"：工具照常执行，缺参由工具自己报错回灌给模型。
    assert result.data["result"] == "recovered", result.data
    session.watch.assert_never("error")
    calls = session.watch.events("tool_call_result")
    assert len(calls) == 1, [event.type for event in session.timeline.all()]
    assert calls[0].data["tool_success"] is False, calls[0].data
    # 工具没有写任何文件（空参数被 Bash 的校验拦在入口）
    assert probe.files.paths() == [], probe.files.paths()
    # 落盘：参数是空对象（不是 None、不是原始串）
    tool_record = [
        message
        for message in probe.history(session).messages()
        if message["role"] == "tool"
    ][0]
    assert tool_record["content"], tool_record
    assistant = [
        message
        for message in probe.history(session).messages()
        if message["role"] == "assistant"
    ][0]
    assert message_semantics(assistant)["tool_calls"][0]["arguments"] == {}, assistant


# ── 图片字节缺失时的占位 ─────────────────────────────────────────


@pytest.mark.probe_env(models=[MEDIA_MODEL], provider_extra=ANTHROPIC)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_missing_image_bytes_degrade_to_a_placeholder_block(probe: Probe) -> None:
    """媒体对象被删掉后重放：tool_result 文本块之后追加占位文本块（不发空图）。"""
    data = png(2, 2, tint=0x44)
    write_image(probe, "gone.png", data)
    probe.register(
        MEDIA_NAME,
        Turn.of(tool_calls=[ToolCall("ReadImage", {"path": "gone.png"})]),
        Turn.of(text="first ok"),
        Turn.of(text="second ok"),
    )
    session = await probe.session(model=MEDIA_NAME, tools=["ReadImage"])
    await session.chat("look")

    # 删掉会话私有的媒体对象：字节读不出 → 线上退化为占位文本（请求仍必须能发出去）
    objects = list((probe.env.session_dir(session.session_id) / "media").iterdir())
    assert objects, "media object was not written"
    for path in objects:
        path.unlink()

    await session.chat("again")
    body = probe.request(MEDIA_NAME, 2).body
    # 带 tool_result 的那条消息（末条是追加的 user 文本）
    tool_messages = [
        message
        for message in body["messages"]
        if any(part.get("type") == "tool_result" for part in message_content(message))
    ]
    assert len(tool_messages) == 1, json.dumps(body["messages"], ensure_ascii=False)[
        :800
    ]
    wire = message_content(tool_messages[0])
    assert wire[0]["type"] == "tool_result", wire
    parts = wire[0]["content"]
    assert isinstance(parts, list), parts
    assert [part["type"] for part in parts] == ["text", "text"], parts
    assert parts[0]["text"], parts[0]
    assert parts[1]["text"].startswith("(image"), parts[1]
    assert "image" not in [part["type"] for part in parts[1:]], parts
