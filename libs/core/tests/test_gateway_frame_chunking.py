"""网关 WS 帧切分契约：软上限切分 / 硬上限丢弃 / 信封 / 帧顺序。

背景（2026-09-13 实测）：客户端单帧上限 16 MiB（tungstenite 默认，不动），而
`sync_session` 载荷可达 22,151,988 B → 读任务死亡 → 重连重同步再死，会话在 TUI
里永久打不开。上界必须由发送方保证：超过软上限（8 MiB）的载荷切分为 N 帧，
每帧 ≤ 软上限；仍超硬上限（16 MiB）的帧被拦截丢弃 + 一行 WARN。

本文件钉死：
- 切分边界（恰好 ≤ 软上限 / 略超 / 多字节字符边界 / 帧数最小化）；
- 信封形状稳定（六字段、index 连续、同一事件共享 id、of_type 正确）；
- 同一事件的帧在一个发送任务内按序发出（`_send_frames`），全局与定向同路径；
- 硬上限丢弃 + 恰一行 WARN，其余帧照常投递；写失败/超时后剩余帧不再尝试；
- 小事件路径与既有一致（单帧、内容逐字节不变）。
"""

from __future__ import annotations

import asyncio
import json
from datetime import UTC, datetime
from typing import cast
from unittest.mock import AsyncMock, MagicMock, patch

import pytest
from _support import REPO_ROOT, gateway_auth_config, reset_event_bus, wait_until_async
from fastapi import WebSocket
from wing.config import ApiKeyEntry
from wing.event import (
    ErrorEvent,
    EventTarget,
    NoticeEvent,
    SyncSessionEvent,
    UserMessageCommittedEvent,
    UserMessageQueuedEvent,
    wire_dump,
)
from wing.event_bus import event_bus
from wing.gateway.frames import (
    HARD_LIMIT_BYTES,
    SOFT_LIMIT_BYTES,
    build_frames,
)
from wing.request_context import (
    get_request_context,
    reset_request_context,
    set_request_context,
)

SESSION = "test-session"
_SYNC_SESSION_WIRE_FIXTURE = (
    REPO_ROOT / "crates/wing/tests/fixtures/sync_session_chunked.jsonl"
)


def _as_ws(obj: object) -> WebSocket:
    """测试替身冒充 `WebSocket`（运行时是鸭子类型，类型上显式断言）。"""
    return cast("WebSocket", obj)


def _make_server():
    """造一个 GatewayServer（WingRuntime / load_config 都 mock 掉）。"""
    with (
        patch("wing.gateway.server.WingRuntime") as MockRuntime,
        patch("wing.gateway.server.load_config") as mock_load_config,
    ):
        MockRuntime.return_value = MagicMock()
        mock_load_config.return_value = gateway_auth_config(
            keys=[ApiKeyEntry(key="k", role="admin")]
        )
        from wing.gateway.server import GatewayServer

        return GatewayServer()


@pytest.fixture(autouse=True)
def clean_event_bus():
    reset_event_bus()
    yield
    reset_event_bus()


class _RecordingWs:
    """记录所有出网文本的客户端替身。"""

    def __init__(self, *, fail_after: int | None = None) -> None:
        self.sent: list[str] = []
        self.close_calls: list[tuple[int, str]] = []
        self._fail_after = fail_after

    async def send_text(self, data: str) -> None:
        if self._fail_after is not None and len(self.sent) >= self._fail_after:
            raise RuntimeError(
                "Unexpected ASGI message 'websocket.send', after sending 'websocket.close'"
            )
        self.sent.append(data)

    async def close(self, code: int = 1000, reason: str = "") -> None:
        self.close_calls.append((code, reason))


class _HangingWs:
    """第一帧就永不返回（慢/死消费者）。"""

    def __init__(self) -> None:
        self.sent: list[str] = []

    async def send_text(self, data: str) -> None:
        await asyncio.Event().wait()

    async def close(self, code: int = 1000, reason: str = "") -> None:
        pass


def _register(server, ws, client_id: str = "client-1") -> None:
    server.clients[client_id] = ws
    server.ws_to_clients[ws] = client_id


def _notice(message: str) -> NoticeEvent:
    """带 global target 的事件（EventBus 投递时才注入 target）。"""
    return NoticeEvent(message=message, target=EventTarget(scope="global"))


def _payload_of(message: str) -> str:
    return json.dumps(wire_dump(_notice(message)))


def _sync_session_wire_sample() -> bytes:
    """生成 Rust 重组测试消费的 JSONL：首行为事件原文，其余为分片原文。

    网关出口用 `json.dumps(wire_dump(event))` 和 `build_frames`。这里将软限缩到
    240 B，使小样本也触发该出口的切分逻辑。8/16 MiB 真实边界由专门用例验证。
    从仓库根目录运行 `uv run python libs/core/tests/test_gateway_frame_chunking.py`
    可用同一路径再生成样本。
    """
    event = SyncSessionEvent(
        pending_user_messages=[],
        session_id="wire-fixture",
        status="idle",
        created_at=datetime(2026, 9, 13, tzinfo=UTC),
        request_id="wire-req",
        uuid="wire-uuid",
        messages=[
            {"role": "assistant", "content": '中🙂 "quote" \\ path', "uuid": None}
        ],
    )
    payload = json.dumps(wire_dump(event))
    with (
        patch("wing.gateway.frames.SOFT_LIMIT_BYTES", 240),
        patch("wing.gateway.frames._chunk_ids", iter((42,))),
    ):
        frames = build_frames(payload, event.type)
    assert len(frames) > 1
    return ("\n".join([payload, *(frame.text for frame in frames)]) + "\n").encode(
        "utf-8"
    )


# ============================================================
# 纯函数：切分边界
# ============================================================


class TestBuildFrames:
    def test_small_payload_is_single_frame(self):
        payload = _payload_of("hello")
        frames = build_frames(payload, "notice")
        assert len(frames) == 1
        assert frames[0].text == payload, "小载荷必须原样单帧（不包装）"
        assert frames[0].size == len(payload.encode("utf-8"))

    def test_exact_soft_limit_is_single_frame(self):
        payload = "x" * SOFT_LIMIT_BYTES
        frames = build_frames(payload, "sync_session")
        assert len(frames) == 1, "恰好等于软上限不切分"
        assert frames[0].text == payload

    def test_one_byte_over_soft_limit_splits(self):
        payload = "x" * (SOFT_LIMIT_BYTES + 1)
        frames = build_frames(payload, "sync_session")
        assert len(frames) == 2
        for frame in frames:
            assert frame.size == len(frame.text.encode("utf-8")) <= SOFT_LIMIT_BYTES
        envelopes = [json.loads(f.text) for f in frames]
        assert [set(e) for e in envelopes] == [
            {"type", "id", "index", "count", "of_type", "data"}
        ] * 2
        assert {e["type"] for e in envelopes} == {"_chunk"}
        assert {e["of_type"] for e in envelopes} == {"sync_session"}
        assert [e["index"] for e in envelopes] == [0, 1]
        assert {e["count"] for e in envelopes} == {2}
        assert len({e["id"] for e in envelopes}) == 1, "同一事件共享 id"
        assert "".join(e["data"] for e in envelopes) == payload

    def test_frames_are_within_soft_limit_and_full(self, monkeypatch):
        soft = 1024
        monkeypatch.setattr("wing.gateway.frames.SOFT_LIMIT_BYTES", soft)
        payload = "x" * (soft * 5 // 2)
        frames = build_frames(payload, "notice")
        assert len(frames) == 3
        for frame in frames:
            assert frame.size <= soft
            assert frame.size == len(frame.text.encode("utf-8")), "size 必须精确"
        for frame in frames[:-1]:
            assert frame.size >= soft - 1, f"帧太短，浪费帧数：{frame.size}"
        envelopes = [json.loads(f.text) for f in frames]
        assert {e["count"] for e in envelopes} == {3}
        assert [e["index"] for e in envelopes] == [0, 1, 2]
        assert "".join(e["data"] for e in envelopes) == payload

    @pytest.mark.parametrize("unit", ["中", "🙂"])
    def test_multibyte_boundary_never_splits_a_character(self, unit: str, monkeypatch):
        soft = 1025
        monkeypatch.setattr("wing.gateway.frames.SOFT_LIMIT_BYTES", soft)
        monkeypatch.setattr("wing.gateway.frames._chunk_ids", iter((42,)))
        payload = unit * 512
        frames = build_frames(payload, "sync_session")
        assert len(frames) >= 2
        assert 0 < soft - frames[0].size < len(unit.encode("utf-8"))
        for frame in frames:
            assert frame.size == len(frame.text.encode("utf-8")) <= soft
        assert "".join(json.loads(f.text)["data"] for f in frames) == payload

    def test_escaping_is_accounted_for(self, monkeypatch):
        soft = 1024
        monkeypatch.setattr("wing.gateway.frames.SOFT_LIMIT_BYTES", soft)
        payload = '"\\' * 768
        frames = build_frames(payload, "sync_session")
        assert len(frames) == 4
        for frame in frames:
            assert frame.size == len(frame.text.encode("utf-8")) <= soft
        assert frames[0].size >= soft - 1, "转义预算算错会浪费一半帧"
        assert "".join(json.loads(f.text)["data"] for f in frames) == payload

    def test_raw_control_characters_still_respect_the_limit(self, monkeypatch):
        """裸控制字符不会出现在 `json.dumps` 的输出里，计长时必须走精确测量。"""
        soft = 1024
        monkeypatch.setattr("wing.gateway.frames.SOFT_LIMIT_BYTES", soft)
        payload = 'a\u0001b\\c"d' * 256
        frames = build_frames(payload, "sync_session")
        assert len(frames) >= 2
        for frame in frames:
            assert frame.size == len(frame.text.encode("utf-8")) <= soft
        assert "".join(json.loads(f.text)["data"] for f in frames) == payload

    @pytest.mark.parametrize(
        "pieces",
        [
            ["a" * 43 + '"', "\\" + "b" * 44, "b" * 46, "b" * 45],
            ["中" * 15] * 3 + ['中\n\x00"\\' + "🙂" * 7, "🙂" * 5],
            ["a" * 45 + "\x7f", "b" * 46, "b" * 46, "b" * 8],
        ],
        ids=["ascii-escapes-across-cut", "utf8-and-controls", "del"],
    )
    def test_frames_keep_exact_cuts_and_json_escaping(self, pieces, monkeypatch):
        """固定基线切点，切分策略有意调整时需同步更新预期。"""
        soft = 128
        monkeypatch.setattr("wing.gateway.frames.SOFT_LIMIT_BYTES", soft)
        monkeypatch.setattr("wing.gateway.frames._chunk_ids", iter((42,)))
        frames = build_frames("".join(pieces), "sync_session")

        assert [json.loads(frame.text)["data"] for frame in frames] == pieces
        for frame, piece in zip(frames, pieces, strict=True):
            assert frame.text.endswith(
                f',"data":{json.dumps(piece, ensure_ascii=False)}}}'
            )
            assert frame.size == len(frame.text.encode("utf-8")) <= soft

    def test_chunk_ids_are_not_reused_across_events(self, monkeypatch):
        soft = 1024
        monkeypatch.setattr("wing.gateway.frames.SOFT_LIMIT_BYTES", soft)
        payload = "x" * (soft + 1)
        first = {json.loads(f.text)["id"] for f in build_frames(payload, "notice")}
        second = {json.loads(f.text)["id"] for f in build_frames(payload, "notice")}
        assert len(first) == len(second) == 1
        assert first.isdisjoint(second)

    def test_sync_session_wire_fixture(self):
        assert _SYNC_SESSION_WIRE_FIXTURE.read_bytes() == _sync_session_wire_sample()

    def test_limits_are_constants(self):
        assert SOFT_LIMIT_BYTES == 8 * 1024 * 1024
        assert HARD_LIMIT_BYTES == 16 * 1024 * 1024, (
            "硬上限必须等于客户端 tungstenite 默认 max_frame_size"
        )


# ============================================================
# 网关投递：顺序 / 全局与定向 / 硬上限丢弃 / 回收后停止
# ============================================================


@pytest.mark.asyncio
class TestChunkedDelivery:
    async def test_oversized_event_is_sent_as_ordered_frames(self, monkeypatch):
        monkeypatch.setattr("wing.gateway.frames.SOFT_LIMIT_BYTES", 512)
        server = _make_server()
        stub = _RecordingWs()
        ws = _as_ws(stub)
        _register(server, ws)

        event = _notice("x" * 2000)
        payload = json.dumps(wire_dump(event))
        server._on_event(event)
        await wait_until_async(lambda: len(stub.sent) >= 2, msg="超限载荷必须切分")
        envelopes = [json.loads(t) for t in stub.sent]
        assert [e["index"] for e in envelopes] == list(range(len(envelopes)))
        assert {e["id"] for e in envelopes} == {envelopes[0]["id"]}
        assert "".join(e["data"] for e in envelopes) == payload

    async def test_adjacent_chunked_input_events_are_sent_contiguously(
        self, monkeypatch
    ):
        monkeypatch.setattr("wing.gateway.frames.SOFT_LIMIT_BYTES", 512)
        server = _make_server()
        stub = _RecordingWs()
        _register(server, _as_ws(stub))
        text = "x" * 2000
        queued = UserMessageQueuedEvent(
            origin_request_id="request",
            content=text,
            media=[],
            target=EventTarget(scope="global"),
        )
        committed = UserMessageCommittedEvent(
            message_uuid="message",
            origin_request_ids=["request"],
            content=text,
            media=[],
            target=EventTarget(scope="global"),
        )
        server._on_event(queued)
        server._on_event(committed)
        counts = [
            len(build_frames(json.dumps(wire_dump(event)), event.type))
            for event in (queued, committed)
        ]
        assert min(counts) > 1
        await wait_until_async(lambda: len(stub.sent) == sum(counts))
        events = [json.loads(frame)["of_type"] for frame in stub.sent]
        assert events == [queued.type] * counts[0] + [committed.type] * counts[1]

    async def test_global_and_client_scope_share_the_path(self, monkeypatch):
        monkeypatch.setattr("wing.gateway.frames.SOFT_LIMIT_BYTES", 512)
        # 两个独立网关：一个走 global 广播，一个走 client 定向（避免互相干扰）。
        global_server, client_server = _make_server(), _make_server()
        global_stub, client_stub = _RecordingWs(), _RecordingWs()
        _register(global_server, _as_ws(global_stub), "global-client")
        _register(client_server, _as_ws(client_stub), "client-client")

        payload = "x" * 2000
        # 两条路径必须产出同一批帧：把 wire 形状钉成同一份（事件元数据会带上
        # 各自的时间戳 / request_id，否则无法逐帧对比）。
        monkeypatch.setattr(
            "wing.gateway.server.wire_dump",
            lambda _event: {"type": "notice", "message": payload},
        )
        global_server._on_event(_notice(payload))
        client_server._on_event(
            NoticeEvent(
                message=payload,
                target=EventTarget(scope="client", client_ids=["client-client"]),
            )
        )
        await wait_until_async(
            lambda: len(global_stub.sent) >= 2 and len(client_stub.sent) >= 2,
            msg="两条投递路径都必须切分",
        )

        def shape(sent: list[str]) -> list[dict]:
            # `id` 按事件生成，逐事件不同；其余帧形状必须一致。
            return [{k: v for k, v in json.loads(t).items() if k != "id"} for t in sent]

        assert len(global_stub.sent) == len(client_stub.sent) >= 2
        assert shape(global_stub.sent) == shape(client_stub.sent), (
            "两条投递路径必须同帧同序"
        )

    async def test_oversized_frame_is_dropped_with_one_warning(self, monkeypatch):
        """硬上限是最终契约：仍超限的帧被拦截（每帧恰一行 WARN），其余帧照常投递。"""
        soft, hard = 300, 250
        monkeypatch.setattr("wing.gateway.frames.SOFT_LIMIT_BYTES", soft)
        monkeypatch.setattr("wing.gateway.server.HARD_LIMIT_BYTES", hard)
        server = _make_server()
        stub = _RecordingWs()
        _register(server, _as_ws(stub), "drop-client")

        event = _notice("x" * 2000)
        frames = build_frames(json.dumps(wire_dump(event)), "notice")
        oversized = [f for f in frames if f.size > hard]
        deliverable = [f for f in frames if f.size <= hard]
        assert oversized and deliverable, "本用例要求混合：部分帧超限、部分不超"

        with (
            patch.object(server, "_send_text", new_callable=AsyncMock) as spy,
            patch("wing.gateway.server.log") as mock_log,
        ):
            server._on_event(event)
            await wait_until_async(
                lambda: spy.await_count == len(deliverable),
                msg="不超限的帧必须照常投递",
            )
        assert mock_log.warning.call_count == len(oversized), "每帧丢弃恰一行 WARN"
        messages = [c.args[0] for c in mock_log.warning.call_args_list]
        for message in messages:
            assert "drop-client" in message, message
            assert "notice" in message, message
            assert str(hard) in message, message
        assert set(messages) == {
            f"Dropping oversized frame for client drop-client: "
            f"type=notice size={f.size} > {hard}"
            for f in oversized
        }, "WARN 必须含廉价上下文（谁 / 类型 / 多大 / 阈值）"

    async def test_frames_within_hard_limit_are_sent(self, monkeypatch):
        """对照：把硬上限设得足够大时同一事件的切分帧全部送达。"""
        monkeypatch.setattr("wing.gateway.frames.SOFT_LIMIT_BYTES", 300)
        server = _make_server()
        stub = _RecordingWs()
        _register(server, _as_ws(stub))

        server._on_event(_notice("x" * 2000))
        await wait_until_async(
            lambda: len(stub.sent) >= 2, msg="超限载荷必须切分成多帧"
        )

    async def test_send_failure_stops_remaining_frames(self, monkeypatch):
        monkeypatch.setattr("wing.gateway.frames.SOFT_LIMIT_BYTES", 300)
        server = _make_server()
        stub = _RecordingWs(fail_after=1)
        ws = _as_ws(stub)
        _register(server, ws, "dead-client")
        event_bus.route_attach("dead-client", SESSION)

        server._on_event(_notice("x" * 2000))
        await wait_until_async(
            lambda: "dead-client" not in server.clients, msg="写失败必须回收客户端"
        )

        assert len(stub.sent) == 1, "第 1 帧失败后必须停止剩余帧"

    @pytest.mark.timeout(10)
    async def test_write_timeout_stops_remaining_frames(self, monkeypatch):
        monkeypatch.setattr("wing.gateway.frames.SOFT_LIMIT_BYTES", 300)
        monkeypatch.setattr("wing.gateway.server.WRITE_TIMEOUT_SECONDS", 0.05)
        server = _make_server()
        ws = _as_ws(_HangingWs())
        _register(server, ws, "slow-client")
        event_bus.route_attach("slow-client", SESSION)

        server._on_event(_notice("x" * 2000))
        await wait_until_async(
            lambda: "slow-client" not in server.clients, msg="写超时必须回收客户端"
        )

        assert "slow-client" not in event_bus.routing_table

    async def test_first_event_is_subject_to_backlog_limit(self, monkeypatch):
        monkeypatch.setattr("wing.gateway.server.MAX_PENDING_EVENT_BYTES", 600)
        server = _make_server()
        ws = _RecordingWs()
        _register(server, _as_ws(ws))
        server._on_event(_notice("x" * 800))
        await wait_until_async(lambda: bool(ws.close_calls))
        assert ws.sent == []
        assert ws.close_calls == [(1013, "slow consumer")]

    async def test_event_backlog_recycles_only_the_slow_connection(self, monkeypatch):
        monkeypatch.setattr("wing.gateway.server.MAX_PENDING_EVENT_BYTES", 1200)
        server = _make_server()
        slow = _RecordingWs()
        fast = _RecordingWs()
        _register(server, _as_ws(slow), "slow")
        _register(server, _as_ws(fast), "fast")
        entered = asyncio.Event()
        blocked = asyncio.Event()
        original_send = slow.send_text

        async def slow_send(data: str) -> None:
            await original_send(data)
            if len(slow.sent) > 1:
                entered.set()
                await blocked.wait()

        monkeypatch.setattr(slow, "send_text", slow_send)
        try:
            for index in range(8):
                server._on_event(_notice(f"{index}:" + "x" * 360))
                await wait_until_async(lambda: len(fast.sent) > index)
                if index == 1:
                    await asyncio.wait_for(entered.wait(), timeout=1)
            await wait_until_async(lambda: "slow" not in server.clients)
            assert len(slow.sent) == 2
            assert [json.loads(frame)["message"][0] for frame in fast.sent] == list(
                "01234567"
            )
            assert slow.close_calls == [(1013, "slow consumer")]
        finally:
            blocked.set()

    @pytest.mark.parametrize("source", ["before_start", "detach", "send"])
    async def test_cancelled_write_cleans_up_sender_and_route(
        self, monkeypatch, source
    ):
        server = _make_server()
        slow, fast = _RecordingWs(), _RecordingWs()
        ws, other = _as_ws(slow), _as_ws(fast)
        _register(server, ws, "slow")
        _register(server, other, "fast")
        event_bus.route_attach("slow", SESSION)
        entered = asyncio.Event()
        write = asyncio.get_running_loop().create_future()

        async def block(data: str) -> None:
            entered.set()
            await write

        monkeypatch.setattr(slow, "send_text", block)
        server._on_event(_notice("first"))
        server._on_event(_notice("queued"))
        sender = server._event_senders[ws]
        task = sender.task
        assert task is not None and sender.pending_bytes > 0
        if source == "before_start":
            task.cancel()
            guard_result = asyncio.get_running_loop().create_future()

            def check_enqueue_before_cleanup():
                guard_result.set_result(
                    (
                        task.done(),
                        sender.recycling,
                        server._schedule_send(ws, [], "test"),
                    )
                )

            asyncio.get_running_loop().call_soon(check_enqueue_before_cleanup)
            assert await guard_result == (True, False, False)
        else:
            await asyncio.wait_for(entered.wait(), timeout=1)
            if source == "detach":
                await server.drop_client(ws, reason="peer disconnected")
            else:
                write.cancel()
        with pytest.raises(asyncio.CancelledError):
            await asyncio.wait_for(task, timeout=1)
        assert not server._send_session_list_frame(ws, "snapshot", "{}")
        await wait_until_async(lambda: "slow" not in server.clients)
        assert ws not in server._event_senders
        assert "slow" not in event_bus.routing_table
        assert sender.pending_bytes == 0 and not sender.queue
        assert slow.close_calls == (
            [] if source == "detach" else [(1013, "slow consumer")]
        )
        await wait_until_async(lambda: len(fast.sent) == 2)
        await server.drop_client(other, reason="test complete")

    async def test_recovery_payload_uses_registered_websocket(self):
        server = _make_server()
        stub = _RecordingWs()
        ws = _as_ws(stub)
        _register(server, ws)

        assert server._enqueue_recovery_payload("client-1", '{"ok":true}', "text")
        await wait_until_async(lambda: len(stub.sent) == 1)
        assert json.loads(stub.sent[0]) == {"ok": True}
        await server.drop_client(ws, reason="test complete")

    async def test_drop_releases_a_queued_error_reply(self, monkeypatch):
        server = _make_server()
        stub = _RecordingWs()
        ws = _as_ws(stub)
        _register(server, ws)
        write_entered = asyncio.Event()
        unavailable = asyncio.Event()

        async def block(_):
            write_entered.set()
            await unavailable.wait()

        monkeypatch.setattr(stub, "send_text", block)
        server._on_event(_notice("first"))
        await asyncio.wait_for(write_entered.wait(), timeout=1)
        sender = server._event_senders[ws]
        reply = asyncio.create_task(
            server.send_ws_error(ws, ErrorEvent(message="error"))
        )
        await wait_until_async(lambda: bool(sender.pending_replies))
        assert not reply.done()
        await server.drop_client(ws, reason="test disconnect")
        await asyncio.wait_for(reply, timeout=1)
        assert not sender.pending_replies
        assert not sender.queue

    async def test_failed_write_keeps_its_request_context(self, monkeypatch):
        server = _make_server()
        stub = _RecordingWs(fail_after=1)
        ws = _as_ws(stub)
        _register(server, ws)
        errors = []
        monkeypatch.setattr(
            "wing.gateway.server.log.error",
            lambda _msg: errors.append(get_request_context()),
        )
        for request in ("first", "second"):
            token = set_request_context(
                request_id=request, session_id=f"session-{request}"
            )
            try:
                server._on_event(_notice(request))
            finally:
                reset_request_context(token)
        await wait_until_async(lambda: bool(stub.close_calls))
        assert [(error.request_id, error.session_id) for error in errors] == [
            ("second", "session-second")
        ]

    async def test_drain_gives_other_connections_a_turn_between_fragments(
        self, monkeypatch
    ):
        monkeypatch.setattr("wing.gateway.frames.SOFT_LIMIT_BYTES", 300)
        monkeypatch.setattr("wing.gateway.server.EVENT_DRAIN_SLICE_SECONDS", 0)
        server = _make_server()
        stub, other = _RecordingWs(), _RecordingWs()
        ws, other_ws = _as_ws(stub), _as_ws(other)
        _register(server, ws, "first")
        _register(server, other_ws, "second")
        first_payload = json.dumps("a" * 800)
        second_payload = json.dumps("b" * 800)
        frames_before_other_write = []

        async def other_send(data: str) -> None:
            frames_before_other_write.extend(stub.sent)
            server._send_session_list_frame(ws, "snapshot", second_payload)

        monkeypatch.setattr(other, "send_text", other_send)
        server._send_session_list_frame(ws, "snapshot", first_payload)
        server._send_session_list_frame(other_ws, "snapshot", "{}")
        try:
            await wait_until_async(lambda: server._event_senders[ws].pending_bytes == 0)
            frames = [json.loads(frame) for frame in stub.sent]
            first_count = frames[0]["count"]
            assert 0 < len(frames_before_other_write) < first_count
            for fragments, payload in zip(
                (frames[:first_count], frames[first_count:]),
                (first_payload, second_payload),
            ):
                assert [frame["index"] for frame in fragments] == list(
                    range(fragments[0]["count"])
                )
                assert {frame["id"] for frame in fragments} == {fragments[0]["id"]}
                assert "".join(frame["data"] for frame in fragments) == payload
            assert frames[0]["id"] != frames[first_count]["id"]
        finally:
            await server.drop_client(ws, reason="test complete")
            await server.drop_client(other_ws, reason="test complete")

    async def test_small_events_keep_the_single_frame_path(self):
        """小事件必须与既有实现逐字节一致（不包装、不切分）。"""
        server = _make_server()
        stub = _RecordingWs()
        _register(server, _as_ws(stub))

        event = _notice("hello")
        server._on_event(event)
        await wait_until_async(
            lambda: len(stub.sent) >= 1, msg="小事件必须单帧且逐字节不变"
        )

        assert stub.sent == [json.dumps(wire_dump(event))]


class TestEagerChunking:
    def test_build_frames_is_called_once_per_event(self, monkeypatch):
        """切分在 eager 阶段：一次事件只切一次，多目标共享同一批帧。"""
        server = _make_server()
        for cid in ("a", "b", "c"):
            _register(server, _as_ws(_RecordingWs()), cid)

        calls = 0
        real = build_frames

        def counting(payload: str, of_type: str):
            nonlocal calls
            calls += 1
            return real(payload, of_type)

        monkeypatch.setattr("wing.gateway.server.build_frames", counting)
        server._on_event(_notice("hello"))
        assert calls == 1


class TestTinyBudgetBoundaryFallback:
    """预算小到装不下一个字符时：前进一个**完整字符**，且绝不产空片。"""

    def test_budget_that_cannot_fit_a_character_still_advances(self):
        from wing.gateway.frames import _split_raw

        raw = "汉字".encode()  # 每个字符 3 字节
        # budget=1：任何字符都放不下 → 走 _next_boundary 兜底，不能死循环/空片
        cuts = _split_raw(raw, 1, lambda start, end: end - start)

        assert cuts == [(0, 3, 3), (3, 6, 3)]
        assert b"".join(raw[start:end] for start, end, _ in cuts) == raw

    @pytest.mark.timeout(10)
    def test_control_character_over_budget_still_advances(self, monkeypatch):
        monkeypatch.setattr("wing.gateway.frames.SOFT_LIMIT_BYTES", 1)
        frames = build_frames("\x00a", "sync_session")

        assert [json.loads(frame.text)["data"] for frame in frames] == ["\x00", "a"]
        assert all(frame.size == len(frame.text.encode("utf-8")) for frame in frames)

    def test_budget_that_fits_exactly_one_character(self):
        from wing.gateway.frames import _split_raw

        raw = ("ab" * 8).encode()
        cuts = _split_raw(raw, 1, lambda start, end: end - start)

        assert cuts == [(start, start + 1, 1) for start in range(len(raw))]
        assert b"".join(raw[start:end] for start, end, _ in cuts) == raw

    def test_escaping_expansion_shrinks_within_the_budget(self):
        """转义膨胀（引号/反斜杠各 +1）时要按当前片密度收缩，而不是爆预算。"""
        from wing.gateway.frames import _split_raw

        raw = b'"' * 40
        budget = 30
        cuts = _split_raw(raw, budget, lambda start, end: 2 * (end - start))

        assert cuts == [(0, 15, 30), (15, 30, 30), (30, 40, 20)]
        assert b"".join(raw[start:end] for start, end, _ in cuts) == raw
        assert all(size == 2 * (end - start) <= budget for start, end, size in cuts)


if __name__ == "__main__":
    _SYNC_SESSION_WIRE_FIXTURE.write_bytes(_sync_session_wire_sample())
