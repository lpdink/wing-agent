"""Streaming response body deadlines and their provider retry behavior."""

from __future__ import annotations

import asyncio
import json

import pytest

from wing.config import ProviderConfig
from wing.provider.anthropic.provider import AnthropicProvider
from wing.provider.openai.provider import OpenAICompatProvider
from wing.provider.transport import STREAM_IDLE_TIMEOUT, parse_sse_stream

FAST = 0.05


class TestStreamIdleTimeout:
    @pytest.mark.timeout(10)
    @pytest.mark.asyncio
    async def test_partial_line_does_not_extend_timeout(self):
        async def chunks():
            yield "data: incomplete"
            while True:
                await asyncio.sleep(FAST / 5)
                yield " still incomplete"

        stream = parse_sse_stream(chunks(), timeout=FAST, context="test model")
        with pytest.raises(TimeoutError, match="test model stalled") as err:
            await anext(stream)
        assert err.value.__dict__["error_class"] == "stream_idle"
        await stream.aclose()

    @pytest.mark.asyncio
    @pytest.mark.parametrize("ending", ["\n", "\r"])
    async def test_complete_heartbeat_lines_extend_timeout(self, ending):
        timeout = 0.15

        async def chunks():
            for _ in range(3):
                # Buffering a trailing CR until the next read exceeds the deadline.
                await asyncio.sleep(0.10)
                yield ": heartbeat" + ending
            yield "data: ready\n\n"

        assert [
            event.data async for event in parse_sse_stream(chunks(), timeout=timeout)
        ] == ["ready"]

    @pytest.mark.asyncio
    async def test_consumer_pause_is_outside_the_idle_timeout(self):
        async def chunks():
            yield "data: first\n\ndata: second\n\n"
            yield "data: third\n\n"

        stream = parse_sse_stream(chunks(), timeout=FAST)
        assert (await anext(stream)).data == "first"
        await asyncio.sleep(FAST * 2)
        assert [event.data async for event in stream] == ["second", "third"]

    @pytest.mark.asyncio
    async def test_external_cancellation_is_not_an_idle_timeout(self):
        reading = asyncio.Event()
        released = asyncio.Event()

        async def chunks():
            try:
                yield "data: incomplete"
                reading.set()
                await asyncio.Event().wait()
            finally:
                released.set()

        read = asyncio.ensure_future(anext(parse_sse_stream(chunks())))
        await reading.wait()
        read.cancel()
        with pytest.raises(asyncio.CancelledError):
            await read
        assert released.is_set()

    def test_default_threshold_is_120s(self):
        assert STREAM_IDLE_TIMEOUT == 120.0


# ============================================================
# Provider 端到端：两个协议都经共享 helper
# ============================================================


class _FakeResponse:
    """伪造 httpx 流式响应：headers + aiter_text + aclose。"""

    is_error = False

    def __init__(self, items: list[str], stall: bool = False) -> None:
        self._items = items
        self._stall = stall
        self.headers = {"x-request-id": "req", "request-id": "req"}
        self.closed = False

    async def aiter_text(self):
        yield "\n".join(self._items) + "\n"
        if self._stall:
            await asyncio.Event().wait()

    async def aclose(self) -> None:
        self.closed = True


class _ScriptedClient:
    """按顺序返回脚本化的响应（第一次停滞、第二次正常……）。"""

    def __init__(self, responses: list[_FakeResponse]) -> None:
        self._responses = responses
        self.attempts = 0

    def build_request(self, *args: object, **kwargs: object) -> object:
        return object()

    async def send(self, request: object, stream: bool = False) -> _FakeResponse:
        response = self._responses[min(self.attempts, len(self._responses) - 1)]
        self.attempts += 1
        return response


def _oai_chunk(content: str) -> list[str]:
    return [f"data: {json.dumps({'choices': [{'delta': {'content': content}}]})}", ""]


def _anthropic_chunk(text: str) -> list[str]:
    events = [
        {"type": "content_block_start", "index": 0, "content_block": {"type": "text"}},
        {
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": text},
        },
        {"type": "content_block_stop", "index": 0},
        {"type": "message_stop"},
    ]
    out: list[str] = []
    for ev in events:
        out.append(f"event: {ev['type']}")
        out.append(f"data: {json.dumps(ev)}")
        out.append("")
    return out


def _openai_provider(client: _ScriptedClient, **config_kwargs: object):
    cfg = ProviderConfig(
        name="test-openai",
        protocol="openai",
        base_url="https://api.example.com/v1",
        api_key="sk-test",
        **config_kwargs,  # ty: ignore[invalid-argument-type]
    )
    provider = OpenAICompatProvider(cfg)
    provider._client = client  # ty: ignore[invalid-assignment]
    return provider


def _anthropic_provider(client: _ScriptedClient, **config_kwargs: object):
    cfg = ProviderConfig(
        name="test-anthropic",
        protocol="anthropic",
        base_url="https://api.anthropic.com",
        api_key="sk-test",
        **config_kwargs,  # ty: ignore[invalid-argument-type]
    )
    provider = AnthropicProvider(cfg)
    provider._client = client  # ty: ignore[invalid-assignment]
    return provider


class TestOpenAIStreamIdleTimeout:
    @pytest.mark.timeout(10)  # 回归（缺闲置超时）会挂起，而不是失败
    @pytest.mark.asyncio
    async def test_stalled_body_times_out(self, monkeypatch: pytest.MonkeyPatch):
        monkeypatch.setattr("wing.provider.openai.provider.STREAM_IDLE_TIMEOUT", FAST)
        response = _FakeResponse(_oai_chunk("hel"), stall=True)
        provider = _openai_provider(_ScriptedClient([response]))

        with pytest.raises(TimeoutError) as err:
            async for _ in provider._generate_stream(body={}, model="test-model"):
                pass

        assert "openai_compat test-model" in str(err.value)
        assert response.closed, "响应体必须在失败路径上被关闭"

    @pytest.mark.timeout(10)  # 回归（缺闲置超时）会挂起，而不是失败
    @pytest.mark.asyncio
    async def test_stall_then_retry_succeeds_via_existing_with_retry(
        self, monkeypatch: pytest.MonkeyPatch
    ):
        """停滞 → 既有 with_retry —— 不新增任何重试逻辑。"""
        monkeypatch.setattr("wing.provider.openai.provider.STREAM_IDLE_TIMEOUT", FAST)
        stalled = _FakeResponse(_oai_chunk("partial"), stall=True)
        good = _FakeResponse(_oai_chunk("hello"))
        client = _ScriptedClient([stalled, good])
        provider = _openai_provider(
            client, max_retries=3, max_retry_delay=0.01, timeout_first_chunk=5.0
        )

        chunks = [
            chunk
            async for chunk in provider.generate(
                messages=[], model="test-model", stream=True
            )
        ]

        assert client.attempts == 2, "首次停滞必须触发第二次尝试"
        assert any(chunk.content == "hello" for chunk in chunks)
        assert stalled.closed, "被放弃的那次尝试必须关闭响应体"


class TestAnthropicStreamIdleTimeout:
    @pytest.mark.timeout(10)  # 回归（缺闲置超时）会挂起，而不是失败
    @pytest.mark.asyncio
    async def test_stalled_body_times_out(self, monkeypatch: pytest.MonkeyPatch):
        monkeypatch.setattr(
            "wing.provider.anthropic.provider.STREAM_IDLE_TIMEOUT", FAST
        )
        response = _FakeResponse(_anthropic_chunk("hel"), stall=True)
        provider = _anthropic_provider(_ScriptedClient([response]))

        with pytest.raises(TimeoutError) as err:
            async for _ in provider._generate_stream(body={}, model="claude-test"):
                pass

        assert "anthropic claude-test" in str(err.value)
        assert response.closed, "响应体必须在失败路径上被关闭"

    @pytest.mark.asyncio
    async def test_healthy_stream_unaffected(self, monkeypatch: pytest.MonkeyPatch):
        """非停滞路径不受影响：正常块照常产出（同构不改语义）。"""
        monkeypatch.setattr(
            "wing.provider.anthropic.provider.STREAM_IDLE_TIMEOUT", FAST
        )
        provider = _anthropic_provider(
            _ScriptedClient([_FakeResponse(_anthropic_chunk("hi"))])
        )
        chunks = []
        async for chunk in provider._generate_stream(body={}, model="claude-test"):
            chunks.append(chunk)
        assert any(chunk.content == "hi" for chunk in chunks)
