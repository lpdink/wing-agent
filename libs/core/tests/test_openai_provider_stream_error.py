"""OpenAI-compatible in-band errors must invalidate the current attempt."""

import asyncio
from contextlib import aclosing
from unittest.mock import patch

import httpx
import pytest

from _support import openai_provider, openai_sse
from wing.provider.transport import ProviderStreamError
from wing.schema import TextBlock


def _response(*chunks: dict) -> httpx.Response:
    return httpx.Response(200, text="\n".join(openai_sse(list(chunks))) + "\n")


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("failure", "detail"),
    [
        ({"error": {"message": "overloaded"}}, "overloaded"),
        ({"error": "upstream unavailable"}, "upstream unavailable"),
        ({"error": False}, "False"),
        ({"error": {}}, None),
        ({"type": "error", "message": "stream aborted"}, None),
        ({"type": "error", "error": None}, None),
    ],
)
async def test_error_aborts_stream_and_discards_interrupt_snapshot(
    failure: dict, detail: str | None
) -> None:
    response = _response(
        {"choices": [{"delta": {"content": "partial"}}]},
        failure,
        {"choices": [], "usage": {"completion_tokens": 2}},
    )
    async with aclosing(openai_provider("stream-error")) as provider:
        acc = provider.create_accumulator()
        with patch.object(provider._client, "send", return_value=response):
            stream = provider._generate_stream({}, "model", acc)
            assert (await anext(stream)).content == "partial"
            assert provider.snapshot_blocks(acc) == [TextBlock(text="partial")]
            with pytest.raises(ProviderStreamError) as raised:
                await anext(stream)
            expected = str(failure) if detail is None else detail
            assert str(raised.value) == f"LLM stream error: {expected}"
            assert provider.snapshot_blocks(acc) is None


@pytest.mark.asyncio
async def test_cancel_during_backoff_cannot_recover_failed_text() -> None:
    response = _response(
        {"choices": [{"delta": {"content": "partial"}}]},
        {"error": {"message": "overloaded"}},
    )
    async with aclosing(openai_provider("stream-error", max_retries=1)) as provider:
        acc = provider.create_accumulator()
        with patch.object(provider._client, "send", return_value=response) as send:
            stream = provider.generate([], "model", stream=True, accumulator=acc)
            assert (await anext(stream)).content == "partial"
            with patch(
                "wing.common.with_retry.asyncio.sleep",
                side_effect=asyncio.CancelledError,
            ) as sleep:
                with pytest.raises(asyncio.CancelledError):
                    await anext(stream)
            sleep.assert_awaited_once()
            send.assert_awaited_once()
            assert provider.snapshot_blocks(acc) is None


@pytest.mark.asyncio
async def test_error_takes_precedence_over_choices_in_the_same_frame() -> None:
    response = _response(
        {
            "error": {"message": "rejected"},
            "choices": [{"delta": {"content": "ignore"}, "finish_reason": "stop"}],
        }
    )
    async with aclosing(openai_provider("stream-error")) as provider:
        with patch.object(provider._client, "send", return_value=response):
            with pytest.raises(ProviderStreamError, match="rejected"):
                await anext(provider._generate_stream({}, "model"))


@pytest.mark.asyncio
async def test_empty_and_null_error_frames_preserve_usage_and_final_answer() -> None:
    response = _response(
        {},
        {"error": None, "choices": [{"delta": {"content": "answer"}}]},
        {"choices": [{"delta": {}, "finish_reason": "stop"}]},
        {"choices": [], "usage": {"completion_tokens": 2}},
    )
    async with aclosing(openai_provider("stream-tail")) as provider:
        with patch.object(provider._client, "send", return_value=response):
            chunks = [c async for c in provider._generate_stream({}, "model")]
    assert sum(c.usage.completion_tokens for c in chunks) == 2
    assert chunks[-1].usage.stop_reason == "stop"
    assert chunks[-1].content_blocks == [TextBlock(text="answer")]
