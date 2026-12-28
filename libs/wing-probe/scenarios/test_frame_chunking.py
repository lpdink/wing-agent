"""大帧切分端到端场景：> 8 MiB 出站事件 → `_chunk` 信封 → 客户端逐字节还原。

背景：客户端单帧上限是 16 MiB，而事件载荷
可以更大（`sync_session` 实测 22 MB）。上界由**发送方**保证——超过软上限（8 MiB）的
序列化载荷在唯一 wire 出口（`GatewayServer._on_event` → `_send_frames`）按 UTF-8 边界
切成 N 帧信封，客户端读任务内合并还原，应用层零感知。

本场景用最省力形态构造 > 8 MiB 的**真实事件**：剧本让模型吐一段约 8.5 MiB 的 assistant
文本。`assistant_turn`（携带全文 content_blocks）与 `turn_result`（`result` 字段）的
序列化载荷都超过软上限，必须真的走切分分支。断言锚在两面：

- **应用层**：重组后的 `assistant_turn` 事件 `frames > 1`，文本与剧本**完全相等**
  （含一小段 CJK——非 ASCII 经 `\\uXXXX` 转义入帧后仍逐字符还原）；
- **原始帧层**：同一事件的 `_chunk` 信封同 id、index 连续、count 自洽，`data` 按序
  拼接 == 事件的原始载荷（逐字节）；每个信封帧 ≤ 8 MiB 软上限；帧日志无丢帧。

为什么能抓住回归：把切分关掉（`build_frames` 直通）时载荷仍在 16 MiB 以下——客户端
不会死，但 `frames == 1`、信封为零，第一条断言立即红。这正是"静默退化"（协议上限被
绕过但没人发现）的可观测面。
"""

from __future__ import annotations

import asyncio
import json

import pytest
from _metrics_helpers import delta, scrape_metrics
from websockets.asyncio.client import connect
from websockets.exceptions import ConnectionClosed

from wing_probe import (
    ChunkEnvelope,
    Driver,
    DriverHttpError,
    Frame,
    GatewayWS,
    Probe,
    Turn,
    parse_envelope,
    ws_url,
)
from wing_probe.driver import ChunkLimits, Delivery

MODEL = "probe/frame-chunking"
PEER_MODEL = "probe/frame-chunking-peer"

#: 网关侧的软上限（`gateway/frames.py::SOFT_LIMIT_BYTES`）——线上契约，文档化。
SOFT_LIMIT_BYTES = 8 * 1024 * 1024

#: 目标文本体量（> 软上限：触发切分，又 < 16 MiB 客户端上限：直通时客户端不会死）。
TEXT_TARGET_BYTES = 8 * 1024 * 1024 + 512 * 1024

#: ASCII 周期块——主体必须是纯 ASCII：`GatewayServer._on_event` 用
#: `json.dumps(wire_dump(event))`（默认 `ensure_ascii=True`）序列化，非 ASCII 会
#: 变成 `\uXXXX`（6 字节/字符），帧字节数被放大；而帧日志上限 32 MiB。
BLOCK = "abcdefghijklmnop"

#: CJK 段（体量压小）：证明非 ASCII 内容经转义 + 分片重组后不丢不坏；同时避免
#: 把帧日志推过 32 MiB 上限（本场景总帧字节 ≈ 3 × 8.9 MiB）。
CJK_SEGMENT = "帧" * 1024

#: 尾部哨兵：即使逐字符相等断言被改弱，也能证明"最后一段没被截掉"。
TAIL_MARKER = '\n<probe-frame-chunking-end path="C:\\tmp"/>'

#: 剧本全文（确定性构造：块重复到目标体量，再补 CJK 段与哨兵）。
LONG_TEXT = BLOCK * (TEXT_TARGET_BYTES // len(BLOCK)) + CJK_SEGMENT + TAIL_MARKER

#: SSE 分片粒度（字符数）——把 8.5 MiB 控制成约百个 delta 帧，而不是一行 8.5 MiB。
SSE_CHUNK_CHARS = 64 * 1024

#: 帧日志上限是 32 MiB（`watch/timeline.py`）；本场景总帧字节 ≈ 3 × 8.9 MiB，确定不丢帧。
FRAME_LOG_BYTES = 32 * 1024 * 1024


def _event_frames(probe: Probe, of_type: str) -> list[tuple[Frame, ChunkEnvelope]]:
    found: list[tuple[Frame, ChunkEnvelope]] = []
    for frame in probe.frames:
        if not frame.chunk:
            continue
        envelope = parse_envelope(frame.text)
        if envelope is not None and envelope.of_type == of_type:
            found.append((frame, envelope))
    return found


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.timeout(180)
@pytest.mark.asyncio
async def test_oversized_event_is_chunked_and_reassembled(probe: Probe) -> None:
    """8.5 MiB assistant_turn → `_chunk` 多帧 → 客户端重组后与剧本逐字节一致。"""
    text_bytes = len(LONG_TEXT.encode("utf-8"))
    assert text_bytes > SOFT_LIMIT_BYTES, (
        f"fixture 必须先越过软上限（{text_bytes} <= {SOFT_LIMIT_BYTES}）"
    )

    probe.register(MODEL, Turn.of(text=LONG_TEXT, chunk=SSE_CHUNK_CHARS))
    http = probe.driver_required.http
    before = await scrape_metrics(http)
    session = await probe.session(model=MODEL)

    result = await session.chat("emit the long text", within=90)
    assert result.data["subtype"] == "success", result.data
    session.watch.assert_never("error")

    # ── 应用层：重组后的事件 ────────────────────────────────
    turns = session.watch.events(type="assistant_turn")
    assert len(turns) == 1, [event.type for event in session.watch.events()]
    event = turns[0]
    assert event.frames > 1, (
        f"载荷 {len(event.raw.encode('utf-8'))} 字节仍单帧到达——切分分支没有被走到"
    )
    assert len(event.raw.encode("utf-8")) > SOFT_LIMIT_BYTES, len(event.raw)
    blocks = event.data["content_blocks"]
    texts = [block["text"] for block in blocks if block["type"] == "text"]
    assert len(texts) == 1, blocks
    assert texts[0] == LONG_TEXT, (
        f"重组后的文本必须与剧本逐字符一致（长度 {len(texts[0])} vs {len(LONG_TEXT)}）"
    )
    assert texts[0].endswith(TAIL_MARKER), texts[0][-80:]

    # ── 原始帧层：`_chunk` 信封自洽 + 逐字节拼接 ─────────────
    frames = _event_frames(probe, "assistant_turn")
    assert len(frames) >= 2, (
        f"原始帧日志里 assistant_turn 的信封帧只有 {len(frames)} 条"
    )
    assert probe.driver_required.frames.dropped == 0, (
        "帧日志发生丢弃（容量上限被突破）——信封断言的前提不成立；"
        f"总上限 {FRAME_LOG_BYTES} bytes / 512 frames"
    )
    envelopes = [envelope for _, envelope in frames]
    count = envelopes[0].count
    assert count == len(envelopes), (count, len(envelopes))
    assert event.frames == count, (event.frames, count)
    assert len({envelope.id for envelope in envelopes}) == 1, envelopes
    assert [envelope.index for envelope in envelopes] == list(range(count)), envelopes
    assert "".join(envelope.data for envelope in envelopes) == event.raw, (
        "信封 data 按序拼接必须与事件的原始载荷逐字节相等"
    )
    result_frames = _event_frames(probe, "turn_result")
    assert len(result_frames) == result.frames > 1
    result_envelopes = [envelope for _, envelope in result_frames]
    assert {envelope.id for envelope in result_envelopes}.isdisjoint({envelopes[0].id})
    assert "".join(envelope.data for envelope in result_envelopes) == result.raw
    assert result.data["result"] == LONG_TEXT
    assert frames[-1][0].at <= result_frames[0][0].at
    await session.watch.expect("done")
    after = await scrape_metrics(http)
    assert delta(before, after, "wing_ws_delivery_seconds_count") == len(
        session.timeline
    )
    assert delta(before, after, "wing_ws_delivery_seconds_sum") > 0

    for frame, envelope in frames + result_frames:
        size = len(frame.text.encode("utf-8"))
        assert size <= SOFT_LIMIT_BYTES, (envelope.of_type, envelope.index, size)

    # ── 落盘：全文进入 assistant 消息（重组的另一份独立证据） ──
    assistant = [
        message
        for message in probe.history(session).messages()
        if message["role"] == "assistant"
    ]
    assert len(assistant) == 1, probe.history(session).messages()
    assert assistant[0]["content"] == LONG_TEXT, len(assistant[0]["content"])


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.timeout(45)
@pytest.mark.asyncio
async def test_oversized_replay_can_be_skipped_on_reconnect(probe: Probe) -> None:
    probe.register(MODEL, Turn.of(text=LONG_TEXT, chunk=SSE_CHUNK_CHARS))
    session = await probe.session(model=MODEL)
    await session.chat("write a long answer", within=30)
    limits = ChunkLimits(max_buffered_bytes=SOFT_LIMIT_BYTES)

    original = await Driver.connect(probe.env, limits=limits)
    try:
        await original.attach(session.session_id)
        assert await original.websocket.wait_closed(timeout=10)
        assert "chunk reassembly buffer exceeded" in (
            original.websocket.close_reason or ""
        )
    finally:
        await original.close()

    reconnected = await Driver.connect(probe.env, limits=limits)
    try:
        live = await reconnected.attach(session.session_id, subscribe=False)
        reply = await reconnected.http.request(
            "POST",
            "/api/session/subscribe",
            body={"session_id": session.session_id, "replay": False},
            headers={"X-Client-Id": reconnected.client_id},
        )
        assert reply == {"ok": True}
        await live.watch.expect("session_init")
        await live.watch.expect("context_stats")

        await session.driver.http.request(
            "POST",
            "/api/session/update",
            body={"session_id": session.session_id, "title": "Live after reconnect"},
        )
        event = await live.watch.expect("session_state_changed")
        assert event.data["title"] == "Live after reconnect"
        assert event.data["session_id"] == session.session_id
        live.watch.assert_never("sync_session")
        assert not any(frame.chunk for frame in reconnected.frames.frames)
        assert not reconnected.websocket.closed
    finally:
        await reconnected.close()


@pytest.mark.probe_env(models=[MODEL, PEER_MODEL])
@pytest.mark.timeout(60)
@pytest.mark.asyncio
async def test_slow_connection_is_recycled_while_live_streams_continue(
    probe: Probe,
) -> None:
    left_text = "左🙂0123456789" * 30
    right_text = "右🌙9876543210" * 30
    probe.register(
        MODEL,
        Turn.of(text=LONG_TEXT, chunk=SSE_CHUNK_CHARS),
        Turn.of(text=left_text, chunk=3, delay=0.001),
    )
    probe.register(PEER_MODEL, Turn.of(text=right_text, chunk=3, delay=0.001))
    seed = await probe.session(model=MODEL)
    await seed.chat("seed a large replay")
    left = await probe.session(model=MODEL)
    right = await probe.session(model=PEER_MODEL)
    http = probe.driver_required.http
    url = f"{ws_url(probe.env.gateway_url)}?client_id=slow-probe"

    async with connect(
        url, proxy=None, compression=None, max_size=None, close_timeout=2
    ) as slow:
        assert json.loads(await slow.recv())["client_id"] == "slow-probe"
        transport = slow.transport
        # Pause application reads while leaving the negotiated TCP window intact
        # so the client can drain the in-flight frame and observe the close.
        transport.pause_reading()
        try:
            backlog = "wing_ws_send_backlog_max_bytes"
            await http.subscribe(seed.session_id, "slow-probe")
            initial_backlog = (await scrape_metrics(http)).value(backlog)
            assert initial_backlog > SOFT_LIMIT_BYTES
            replay_queued = asyncio.Event()
            continue_flood = asyncio.Event()

            async def flood_replays() -> None:
                # Leave room below 128 MiB until both live streams make progress.
                for index in range(20):
                    try:
                        await http.subscribe(seed.session_id, "slow-probe")
                    except DriverHttpError as err:
                        assert err.status == 400
                        assert err.call.response["detail"] == "client not connected"
                        return
                    replay_queued.set()
                    if index == 3:
                        await continue_flood.wait()

            async with asyncio.TaskGroup() as tasks:
                with (
                    probe.provider.hold_first_content(MODEL) as left_ready,
                    probe.provider.hold_first_content(PEER_MODEL) as right_ready,
                ):
                    left_id = await left.send("start the first stream")
                    right_id = await right.send("start the second stream")
                    async with asyncio.timeout(5):
                        await asyncio.gather(left_ready.wait(), right_ready.wait())
                        flood = tasks.create_task(flood_replays())
                        await replay_queued.wait()
                        pressure = await scrape_metrics(http)
                    assert pressure.value(backlog) >= initial_backlog + SOFT_LIMIT_BYTES

                # Provider output is released only after a new replay grows the queue.
                async with asyncio.timeout(5):
                    health, _, _ = await asyncio.gather(
                        http.health(),
                        left.watch.expect("text", where={"request_id": left_id}),
                        right.watch.expect("text", where={"request_id": right_id}),
                    )
                    assert health["status"] == "ok"
                    assert (await scrape_metrics(http)).value(backlog) > initial_backlog
                assert not flood.done()
                continue_flood.set()
            metrics = await scrape_metrics(http)
            assert (
                metrics.value(
                    "wing_ws_clients_recycled_total", reason="backlog_exceeded"
                )
                == 1
            )
        finally:
            transport.resume_reading()

        async with asyncio.timeout(10):
            with pytest.raises(ConnectionClosed) as closed:
                while True:
                    await slow.recv()
        assert closed.value.rcvd is not None
        assert closed.value.rcvd.code == 1013
        assert closed.value.rcvd.reason == "slow consumer"

    for session, request_id, text in (
        (left, left_id, left_text),
        (right, right_id, right_text),
    ):
        result = await session.watch.expect(
            "turn_result", where={"request_id": request_id}
        )
        assert result.data.get("result") == text, result.data
        assert [
            event.data["content"]
            for event in session.watch.events("text")
            if event.data["request_id"] == request_id
        ] == [text[start : start + 3] for start in range(0, len(text), 3)]
        session.watch.assert_never("error")

    await http.unsubscribe(seed.session_id, probe.driver_required.client_id)
    assert (await http.release_session(seed.session_id))["released"] is True

    ready = asyncio.Event()

    def receive(
        session_id: str | None, event_type: str, data: dict, delivery: Delivery
    ) -> None:
        if event_type == "session_init" and session_id == left.session_id:
            ready.set()

    reconnected = await GatewayWS.connect(url, handler=receive)
    try:
        reply = await http.request(
            "POST",
            "/api/session/subscribe",
            body={"session_id": left.session_id, "replay": False},
            headers={"X-Client-Id": reconnected.client_id},
        )
        assert reply == {"ok": True}
        await asyncio.wait_for(ready.wait(), timeout=5)
    finally:
        await reconnected.close()
