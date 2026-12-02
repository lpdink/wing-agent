import asyncio
from collections.abc import AsyncIterator

import httpx
import pytest

from wing.agent.react_loop import InvalidGenerationError
from wing.common.with_retry import set_retry_observer, with_retry
from wing.config import ProviderConfig
from wing.event import (
    AskSettledEvent,
    CompactDoneEvent,
    InterruptedEvent,
    LLMCallMetricsEvent,
    ReasoningEvent,
    TextEvent,
    ToolCallResultEvent,
    ToolCallStreamEvent,
    TurnResultEvent,
    UserMessageAcceptedEvent,
)
from wing.event_bus import EventBus
from wing.provider.anthropic.provider import AnthropicProvider
from wing.provider.base import ProviderClosedError
from wing.provider.openai.provider import OpenAICompatProvider
from wing.provider.pool import close_providers, get_provider, inflight, reset_providers
from wing.provider.transport import (
    ProviderHTTPError,
    ProviderStreamError,
    await_post,
    lines_with_idle_timeout,
)
from wing.schema import ToolCall
from wing.telemetry import Registry
from wing.telemetry import events
from wing.telemetry.events import MetricsRecorder, classify_llm_error


@pytest.fixture
def metrics() -> tuple[Registry, MetricsRecorder]:
    registry = Registry()
    return registry, MetricsRecorder(registry=registry)


def test_turn_input_interrupt_and_ask_metrics(metrics):
    registry, recorder = metrics
    for subtype in ("success", "error_during_execution", "error_max_turns"):
        recorder.on_event(
            TurnResultEvent(subtype=subtype, duration_ms=1250, num_turns=2)
        )
    recorder.on_event(UserMessageAcceptedEvent(content="first", session_id="session-1"))
    recorder.on_event(
        UserMessageAcceptedEvent(content="wake envelope", origin_session_id="session-2")
    )
    recorder.on_event(InterruptedEvent(dropped_request_ids=["request-1"]))
    for state in ("answered", "cancelled", "expired", "interrupted"):
        recorder.on_event(AskSettledEvent(questions=[], state=state))

    text = registry.render()
    assert 'wing_turns_total{subtype="success"} 1\n' in text
    assert 'wing_turns_total{subtype="error_during_execution"} 1\n' in text
    assert 'wing_turns_total{subtype="error_max_turns"} 1\n' in text
    assert 'wing_turn_duration_seconds_bucket{le="1"} 0\n' in text
    assert 'wing_turn_duration_seconds_bucket{le="5"} 3\n' in text
    assert "wing_turn_duration_seconds_sum 3.75\n" in text
    assert "wing_llm_rounds_per_turn_sum 6\n" in text
    assert "wing_llm_rounds_per_turn_count 3\n" in text
    assert "wing_interrupts_total 1\n" in text
    assert "wing_user_messages_total 2\n" in text
    for state in ("answered", "cancelled", "expired", "interrupted"):
        assert f'wing_asks_settled_total{{state="{state}"}} 1\n' in text
    assert all(value not in text for value in ("session-1", "session-2", "request-1"))


def test_streaming_deltas_and_compaction_leave_metrics_unchanged(metrics):
    registry, recorder = metrics
    before = registry.render()
    for event in (
        TextEvent(content="delta"),
        ReasoningEvent(content="delta"),
        ToolCallStreamEvent(tool_call_id="id", tool_name="Bash", args_fragment="{"),
        CompactDoneEvent(original_tokens=80, compressed_tokens=20),
    ):
        recorder.on_event(event)
    assert registry.render() == before
    assert "wing_compaction" not in before


def test_llm_metrics_use_call_identity_and_skip_missing_values(metrics):
    registry, recorder = metrics
    recorder.on_event(
        LLMCallMetricsEvent(
            provider="primary",
            model="test-model",
            session_id="private-session",
            prompt_tokens=100,
            completion_tokens=12,
            cached_tokens=60,
            first_chunk_rt_ms=250,
            duration_ms=1500,
            tokens_per_sec=8,
            stop_reason="length",
            cache_verdict="hit",
            cache_expected_tokens=70,
            cache_diverged="private/path",
        )
    )
    recorder.on_event(
        LLMCallMetricsEvent(
            provider="fallback",
            model="test-model",
            prompt_tokens=10,
            completion_tokens=0,
            cached_tokens=0,
            first_chunk_rt_ms=0,
            tokens_per_sec=0,
            stop_reason="unrecognized vendor text",
        )
    )
    recorder.on_event(
        LLMCallMetricsEvent(
            provider="fallback",
            model="test-model",
            prompt_tokens=1,
            completion_tokens=0,
            cached_tokens=0,
            first_chunk_rt_ms=0,
            tokens_per_sec=0,
            cache_verdict="unrecognized cache verdict",
        )
    )

    text = registry.render()
    primary = 'provider="primary",model="test-model"'
    fallback = 'provider="fallback",model="test-model"'
    assert f"wing_llm_calls_total{{{primary}}} 1\n" in text
    assert f"wing_llm_calls_total{{{fallback}}} 2\n" in text
    for kind, amount in (("prompt", 100), ("completion", 12), ("cached", 60)):
        assert f'wing_llm_tokens_total{{{primary},kind="{kind}"}} {amount}\n' in text
    assert f'wing_llm_tokens_total{{{fallback},kind="prompt"}} 11\n' in text
    assert f'wing_llm_tokens_total{{{fallback},kind="completion"}}' not in text
    assert f'wing_llm_tokens_total{{{fallback},kind="cached"}}' not in text
    assert f"wing_llm_duration_seconds_sum{{{primary}}} 1.5\n" in text
    assert f"wing_llm_duration_seconds_count{{{fallback}}}" not in text
    assert f"wing_llm_first_chunk_seconds_sum{{{primary}}} 0.25\n" in text
    assert f"wing_llm_first_chunk_seconds_count{{{fallback}}} 2\n" in text
    assert 'wing_llm_stop_reasons_total{reason="length"} 1\n' in text
    assert 'wing_llm_stop_reasons_total{reason="other"} 2\n' in text
    assert 'wing_cache_verdicts_total{verdict="hit"} 1\n' in text
    assert 'wing_cache_verdicts_total{verdict=""}' not in text
    assert "wing_llm_cache_expected_tokens_total 70\n" in text
    assert "unrecognized" not in text
    assert "private" not in text


def test_tool_terminal_outcome_and_duration(metrics):
    registry, recorder = metrics
    for name, success, duration in (
        ("Bash", True, 0),
        ("Grep", False, 125),
        ("Grep", False, None),
        ("hallucinated-tool", False, None),
        ("runtime-supplied-tool", True, 200),
    ):
        recorder.on_event(
            ToolCallResultEvent.from_execution(
                ToolCall(id="id", name=name, arguments={}),
                "result",
                success,
                "test-model",
                "session-1",
                duration_ms=duration,
            )
        )

    text = registry.render()
    for tool, outcome in (
        ("Bash", "ok"),
        ("Grep", "error"),
        ("Grep", "not_executed"),
        ("other", "not_executed"),
        ("other", "ok"),
    ):
        assert f'wing_tool_calls_total{{tool="{tool}",outcome="{outcome}"}} 1\n' in text
    assert 'wing_tool_duration_seconds_count{tool="Bash"} 1\n' in text
    assert 'wing_tool_duration_seconds_count{tool="Grep"} 1\n' in text
    assert 'wing_tool_duration_seconds_sum{tool="Grep"} 0.125\n' in text
    assert 'wing_tool_duration_seconds_count{tool="other"} 1\n' in text
    assert "hallucinated-tool" not in text
    assert "runtime-supplied-tool" not in text


@pytest.mark.asyncio
async def test_install_and_uninstall_are_idempotent(metrics, monkeypatch):
    registry, recorder = metrics
    bus = EventBus()
    monkeypatch.setattr(events, "event_bus", bus)
    monkeypatch.setattr(events, "_recorder", recorder)
    monkeypatch.setattr("wing.common.with_retry._retry_observer", None)

    @with_retry(max_retries=0, label="模型生成")
    async def fail():
        raise InvalidGenerationError("no answer")

    async def emit_and_fail():
        bus.emit(TurnResultEvent())
        with pytest.raises(InvalidGenerationError):
            await fail()

    try:
        events.install()
        events.install()
        assert bus.subscriber_count == 1
        await emit_and_fail()
        recorded = registry.render()
        assert 'wing_turns_total{subtype="success"} 1\n' in recorded
        assert 'wing_llm_errors_total{class="invalid_generation"} 1\n' in recorded

        events.uninstall()
        events.uninstall()
        assert bus.subscriber_count == 0
        await emit_and_fail()
        assert registry.render() == recorded

        events.install()
        await emit_and_fail()
        assert 'wing_turns_total{subtype="success"} 2\n' in registry.render()
        assert (
            'wing_llm_errors_total{class="invalid_generation"} 2\n' in registry.render()
        )
    finally:
        events.uninstall()


@pytest.mark.asyncio
@pytest.mark.parametrize("generator", [False, True])
@pytest.mark.parametrize("retryable", [False, True])
async def test_observer_receives_failures_and_cannot_replace_exception(
    generator, retryable
):
    error = ValueError("original failure")
    received = []

    def observer(subject: str, exc: Exception, exhausted: bool) -> None:
        received.append((subject, exc, exhausted))
        raise RuntimeError("observer failure")

    retry = with_retry(
        max_retries=1,
        base_delay=0,
        retry_on=(ValueError if retryable else TypeError,),
        label="test",
    )

    @retry
    async def coroutine():
        raise error

    @retry
    async def stream() -> AsyncIterator[str]:
        yield "first chunk"
        raise error

    try:
        set_retry_observer(observer)
        with pytest.raises(ValueError) as caught:
            if generator:
                async for _ in stream():
                    pass
            else:
                await coroutine()
        assert caught.value is error
        states = [False, True] if retryable else [True]
        assert received == [("test", error, state) for state in states]
    finally:
        set_retry_observer(None)


@pytest.mark.asyncio
async def test_nested_retry_counts_transport_final_failure_once(metrics):
    registry, recorder = metrics
    transport_error = ProviderHTTPError(
        429, "https://example.test/private", "private body"
    )

    @with_retry(max_retries=1, base_delay=0)
    async def transport() -> AsyncIterator[str]:
        yield "first chunk"
        raise transport_error

    @with_retry(
        max_retries=1,
        base_delay=0,
        label="模型生成",
        retry_on=(InvalidGenerationError,),
    )
    async def generation():
        async for _ in transport():
            pass

    @with_retry(
        max_retries=1,
        base_delay=0,
        label="模型生成",
        retry_on=(InvalidGenerationError,),
    )
    async def invalid_generation():
        raise InvalidGenerationError("empty response")

    try:
        set_retry_observer(recorder.on_retry)
        with pytest.raises(ProviderHTTPError):
            await generation()
        with pytest.raises(InvalidGenerationError):
            await invalid_generation()
    finally:
        set_retry_observer(None)

    text = registry.render()
    assert 'wing_llm_retries_total{stage="transport"} 1\n' in text
    assert 'wing_llm_retries_total{stage="generation"} 1\n' in text
    assert 'wing_llm_errors_total{class="http_429"} 1\n' in text
    assert 'wing_llm_errors_total{class="invalid_generation"} 1\n' in text
    assert "private" not in text


@pytest.mark.parametrize(
    ("error", "label"),
    [
        (ProviderHTTPError(429, "https://example.test", "rate limit"), "http_429"),
        (ProviderHTTPError(599, "https://example.test", "try later"), "http_5xx"),
        (ProviderHTTPError(404, "https://example.test", "missing model"), "http_4xx"),
        (ProviderHTTPError(600, "https://example.test", "unknown"), "other"),
        (ProviderStreamError({"error": {"message": "stream failed"}}), "stream_error"),
        (ProviderClosedError("closed"), "closed"),
        (InvalidGenerationError("empty response"), "invalid_generation"),
        (httpx.ReadTimeout("timed out"), "connect"),
        (TimeoutError("unmarked timeout"), "timeout"),
        (RuntimeError("arbitrary text"), "other"),
    ],
)
def test_classifies_errors(error, label):
    assert classify_llm_error(error) == label


def test_error_markers_are_bounded_and_take_precedence():
    class TaggedError(httpx.ConnectError):
        status_code = 503
        error_class = "stream_idle"

    class UnknownTagError(TaggedError):
        error_class = "arbitrary text"

    assert classify_llm_error(TaggedError("test")) == "stream_idle"
    assert classify_llm_error(UnknownTagError("test")) == "http_5xx"


@pytest.mark.asyncio
async def test_transport_marks_builtin_timeout_at_raise_sites():
    async def post():
        raise TimeoutError("request failed")

    async def lines():
        yield "first line"
        raise TimeoutError("read failed")

    with pytest.raises(TimeoutError) as total:
        await await_post(post, 1)
    assert type(total.value) is TimeoutError
    assert classify_llm_error(total.value) == "total_timeout"

    stream = lines_with_idle_timeout(lines())
    assert await anext(stream) == "first line"
    with pytest.raises(TimeoutError) as idle:
        await anext(stream)
    assert type(idle.value) is TimeoutError
    assert classify_llm_error(idle.value) == "stream_idle"


@pytest.mark.asyncio
@pytest.mark.parametrize("provider_class", [OpenAICompatProvider, AnthropicProvider])
async def test_provider_marks_header_timeout_at_raise_site(provider_class, monkeypatch):
    provider = provider_class(
        ProviderConfig(
            name="test", base_url="https://example.test", api_key="test", max_retries=0
        )
    )

    async def send(*args, **kwargs):
        raise TimeoutError("no headers")

    monkeypatch.setattr(provider._client, "send", send)
    try:
        with pytest.raises(TimeoutError) as headers:
            async for _ in provider.generate([], "test-model", stream=True):
                pass
        assert type(headers.value) is TimeoutError
        assert classify_llm_error(headers.value) == "header_timeout"
    finally:
        await provider.aclose()


@pytest.mark.asyncio
async def test_provider_inflight_includes_calls_draining_after_reload(monkeypatch):
    assert inflight() == {}
    old = get_provider("default")
    assert isinstance(old, OpenAICompatProvider)
    assert old.inflight == 0
    ready = asyncio.Event()
    release = asyncio.Event()

    async def post(*args, **kwargs):
        ready.set()
        await release.wait()
        return httpx.Response(200, json={"choices": [{"message": {"content": "done"}}]})

    async def collect():
        return [chunk async for chunk in old.generate([], "gpt-4")]

    monkeypatch.setattr(old._client, "post", post)
    task = asyncio.create_task(collect())
    try:
        await asyncio.wait_for(ready.wait(), timeout=2)
        assert old.inflight == 1
        assert inflight() == {"default": 1}
        await reset_providers()
        assert old is not get_provider("default")
        assert inflight() == {"default": 1, "alt": 0}
        release.set()
        await asyncio.wait_for(task, timeout=2)
        assert old.inflight == 0
        assert inflight() == {"default": 0, "alt": 0}
    finally:
        release.set()
        await asyncio.gather(task, return_exceptions=True)
        await close_providers()
    assert inflight() == {}
