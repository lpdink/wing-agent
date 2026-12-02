import errno
import time
from collections.abc import AsyncIterator
from types import SimpleNamespace

import httpx
import pytest

from _support import anthropic_sse, openai_sse, wait_until_async
from wing.agent.react_loop import InvalidGenerationError
from wing.common.with_retry import set_retry_observer, with_retry
from wing.config import ProviderConfig
from wing.event import (
    AskSettledEvent,
    CompactDoneEvent,
    DoneEvent,
    InterruptedEvent,
    LLMCallFinishedEvent,
    LLMCallMetricsEvent,
    ReasoningEvent,
    TextEvent,
    ToolCallResultEvent,
    ToolCallStreamEvent,
    TurnCompletion,
    TurnResultEvent,
    UserMessageAcceptedEvent,
    wire_dump,
)
from wing.event_bus import EventBus, event_bus
from wing.hooks import hooks
from wing.provider.anthropic.provider import AnthropicProvider
from wing.provider.base import ProviderClosedError
from wing.provider.openai.provider import OpenAICompatProvider
from wing.provider.pool import close_providers
from wing.provider.transport import (
    ProviderHTTPError,
    ProviderStreamError,
    await_post,
    lines_with_idle_timeout,
)
from wing.runtime import WingRuntime
from wing.schema import LLMResponse, LLMRetryStage, TextBlock, ToolCall
from wing.telemetry import Registry
from wing.telemetry import events
from wing.telemetry.events import MetricsRecorder, classify_llm_error


@pytest.fixture
def metrics() -> tuple[Registry, MetricsRecorder]:
    registry = Registry()
    return registry, MetricsRecorder(registry=registry)


def test_turn_input_interrupt_and_ask_metrics(metrics):
    registry, recorder = metrics
    recorder.on_event(DoneEvent())
    for subtype in ("success", "error_during_execution", "error_max_turns"):
        recorder.on_event(
            DoneEvent(turn=TurnCompletion(subtype, rounds=2, duration_seconds=1.25))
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

    for reason in ("length", "unrecognized vendor text", None):
        recorder.on_event(LLMCallFinishedEvent(stop_reason=reason))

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
    monkeypatch.setattr(events, "_installed", False)
    monkeypatch.setattr("wing.common.with_retry._retry_observer", None)

    @with_retry(
        max_retries=0, label="模型生成", observer_subject=LLMRetryStage.GENERATION
    )
    async def fail():
        raise InvalidGenerationError("no answer")

    async def emit_and_fail():
        bus.emit(DoneEvent(turn=TurnCompletion("success", rounds=0)))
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
async def test_nested_retry_counts_transport_final_failure_once(metrics, monkeypatch):
    registry, recorder = metrics
    provider = OpenAICompatProvider(
        ProviderConfig(
            name="test",
            base_url="https://example.test/private",
            api_key="test",
            max_retries=1,
            max_retry_delay=0,
        )
    )
    requests = 0
    notifications: list[tuple[str, Exception, bool]] = []

    async def send(request, *, stream):
        nonlocal requests
        requests += 1
        return httpx.Response(429, text="private body", request=request)

    def observe(subject: str, error: Exception, exhausted: bool) -> None:
        notifications.append((subject, error, exhausted))
        recorder.on_retry(subject, error, exhausted)

    monkeypatch.setattr(provider._client, "send", send)

    @with_retry(max_retries=0, label="transport")
    async def wrapper() -> AsyncIterator[LLMResponse]:
        async for chunk in provider.generate([], "test-model", stream=True):
            yield chunk

    @with_retry(
        max_retries=1,
        base_delay=0,
        label="生成模型响应",
        retry_on=(InvalidGenerationError,),
        observer_subject=LLMRetryStage.GENERATION,
    )
    async def generation():
        async for _ in wrapper():
            pass

    @with_retry(
        max_retries=1,
        base_delay=0,
        label="生成模型响应",
        retry_on=(InvalidGenerationError,),
        observer_subject=LLMRetryStage.GENERATION,
    )
    async def invalid_generation():
        raise InvalidGenerationError("empty response")

    try:
        set_retry_observer(observe)
        with pytest.raises(ProviderHTTPError) as failure:
            await generation()
        assert requests == 2
        terminal = [
            (subject, error) for subject, error, exhausted in notifications if exhausted
        ]
        assert terminal == [
            (LLMRetryStage.TRANSPORT, failure.value),
            ("transport", failure.value),
            (LLMRetryStage.GENERATION, failure.value),
        ]
        assert terminal[0][0] is LLMRetryStage.TRANSPORT
        assert type(terminal[1][0]) is str
        assert terminal[2][0] is LLMRetryStage.GENERATION
        with pytest.raises(InvalidGenerationError):
            await invalid_generation()
    finally:
        set_retry_observer(None)
        await provider.aclose()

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
async def test_independent_transport_attempts_can_reuse_the_same_exception(metrics):
    registry, recorder = metrics
    shared = RuntimeError("shared")

    @with_retry(max_retries=0, observer_subject=LLMRetryStage.TRANSPORT)
    async def transport() -> AsyncIterator[None]:
        yield None
        raise shared

    async def collect():
        async for _ in transport():
            pass

    @with_retry(
        max_retries=0, label="模型生成", observer_subject=LLMRetryStage.GENERATION
    )
    async def generation():
        await collect()

    try:
        set_retry_observer(recorder.on_retry)
        for call in (collect, generation):
            with pytest.raises(RuntimeError) as caught:
                await call()
            assert caught.value is shared
            assert vars(shared) == {}
    finally:
        set_retry_observer(None)
    assert 'wing_llm_errors_total{class="other"} 2\n' in registry.render()


@pytest.mark.asyncio
async def test_closed_provider_reports_to_direct_and_nested_callers_once_each(metrics):
    registry, recorder = metrics
    provider = OpenAICompatProvider(
        ProviderConfig(name="test", base_url="https://example.test", api_key="test")
    )
    await provider.aclose()

    async def direct():
        async for _ in provider.generate([], "test-model"):
            pass

    @with_retry(
        max_retries=0, label="模型生成", observer_subject=LLMRetryStage.GENERATION
    )
    async def nested():
        await direct()

    try:
        set_retry_observer(recorder.on_retry)
        for count, call in enumerate((direct, nested), 1):
            with pytest.raises(ProviderClosedError):
                await call()
            assert (
                f'wing_llm_errors_total{{class="closed"}} {count}\n'
                in registry.render()
            )
    finally:
        set_retry_observer(None)


@pytest.mark.asyncio
@pytest.mark.usefixtures("cleanup_event_bus")
@pytest.mark.parametrize("scenario", ["completed", "commit_fails", "first_done_fails"])
async def test_turn_duration_and_outcome_at_final_done(metrics, monkeypatch, scenario):
    registry, recorder = metrics
    agent = WingRuntime().create_session(backend="memory").agent
    now = 100.0
    monkeypatch.setattr(
        "wing.agent.react_loop.time",
        SimpleNamespace(time=time.time, monotonic=lambda: now),
    )
    monkeypatch.setattr("wing.agent.event_sink.monotonic", lambda: now)

    async def before_user_message(value):
        nonlocal now
        now += 7
        return value

    async def generate(*args, **kwargs):
        nonlocal now
        now += 1
        yield LLMResponse(content_blocks=[TextBlock(text="answer")])

    original_add = agent.context_manager.add_message
    original_append = agent.context_manager.append_event
    failed_done = False

    def add_message(message):
        nonlocal now
        if scenario == "commit_fails":
            raise OSError("failed to commit input")
        now += 2
        original_add(message)

    def append_event(event):
        nonlocal now, failed_done
        if isinstance(event, TurnResultEvent):
            now += 5
        if isinstance(event, DoneEvent):
            if scenario == "first_done_fails" and not failed_done:
                failed_done = True
                raise OSError("failed to persist first done")
            now += 2
        original_append(event)

    monkeypatch.setattr(agent.context_manager, "add_message", add_message)
    monkeypatch.setattr(agent.sink, "_append_event", append_event)
    monkeypatch.setattr(agent.model_provider, "generate", generate)

    results: list[TurnResultEvent] = []
    done: list[DoneEvent] = []

    def collect(event):
        recorder.on_event(event)
        if isinstance(event, DoneEvent):
            done.append(event)

    def earlier_subscriber(event):
        nonlocal now
        if isinstance(event, TurnResultEvent):
            results.append(event.model_copy())
            event.subtype = "error_max_turns"
            event.num_turns = 99
        if isinstance(event, DoneEvent):
            now += 11

    hooks.on("before_user_message")(before_user_message)
    event_bus.subscribe(earlier_subscriber)
    event_bus.subscribe(collect)
    try:
        await agent.post("question", request_id="turn-duration")
        await wait_until_async(lambda: bool(done))
        (final,) = done
        excluded = {"turn"}
        assert excluded.isdisjoint(final.model_dump())
        assert excluded.isdisjoint(wire_dump(final))
        assert "duration_ms" in wire_dump(results[-1])
        text = registry.render()
        assert "wing_llm_rounds_per_turn_count 1\n" in text
        assert (
            "wing_llm_rounds_per_turn_sum "
            + ("0" if scenario == "commit_fails" else "1")
            + "\n"
            in text
        )
        assert 'wing_turns_total{subtype="error_max_turns"}' not in text
        if scenario == "completed":
            assert 'wing_turns_total{subtype="success"} 1\n' in text
            assert "wing_turn_duration_seconds_sum 8\n" in text
        else:
            assert 'wing_turns_total{subtype="success"}' not in text
            assert 'wing_turns_total{subtype="error_during_execution"} 1\n' in text
            if scenario == "commit_fails":
                assert "wing_turn_duration_seconds_count" not in text
            else:
                assert [result.subtype for result in results] == [
                    "success",
                    "error_during_execution",
                ]
                assert "wing_turn_duration_seconds_sum 13\n" in text
                assert "wing_turn_duration_seconds_count 1\n" in text
    finally:
        event_bus.unsubscribe(collect)
        event_bus.unsubscribe(earlier_subscriber)
        hooks.off("before_user_message", before_user_message)
        await agent.shutdown()
        await close_providers()


@pytest.mark.asyncio
@pytest.mark.usefixtures("cleanup_event_bus")
@pytest.mark.parametrize("usage_first", [False, True])
async def test_stop_reason_uses_final_openai_frame_without_changing_usage_event(
    metrics, monkeypatch, usage_first
):
    registry, recorder = metrics
    agent = WingRuntime().create_session(backend="memory").agent
    provider = agent.model_provider
    assert isinstance(provider, OpenAICompatProvider)
    finish = {"choices": [{"delta": {}, "finish_reason": "length"}]}
    usage = {"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}
    first = {"choices": [{"delta": {"content": "cut o"}}]}
    tail = [usage, finish] if usage_first else [finish, usage]
    response = "\n".join(openai_sse([first, *tail]))

    async def send(request, *, stream):
        return httpx.Response(200, text=response, request=request)

    monkeypatch.setattr(provider._client, "send", send)
    seen: list[LLMCallMetricsEvent | LLMCallFinishedEvent] = []

    def collect(event):
        if isinstance(event, (LLMCallMetricsEvent, LLMCallFinishedEvent)):
            seen.append(event)
        recorder.on_event(event)

    event_bus.route_attach("frontend", agent.session_id)
    event_bus.subscribe(collect)
    try:
        message = await agent._loop._call_llm(provider, [], "gpt-4", None)
        assert message.stop_reason == "length"
        live, finished = seen
        assert isinstance(live, LLMCallMetricsEvent)
        assert live.prompt_tokens == 10
        assert live.stop_reason == (None if usage_first else "length")
        assert live.target is not None and live.target.client_ids == ["frontend"]
        assert isinstance(finished, LLMCallFinishedEvent)
        assert not finished.persist
        assert finished.target is not None and finished.target.client_ids == []
        text = registry.render()
        assert 'wing_llm_stop_reasons_total{reason="length"} 1\n' in text
        assert 'wing_llm_stop_reasons_total{reason="other"}' not in text
    finally:
        event_bus.route_detach("frontend", agent.session_id)
        event_bus.unsubscribe(collect)
        await agent.shutdown()
        await close_providers()


class _BrokenStream(httpx.AsyncByteStream):
    def __init__(self, lines: list[str]) -> None:
        self._data = ("\n".join(lines) + "\n").encode()

    async def __aiter__(self) -> AsyncIterator[bytes]:
        yield self._data
        raise httpx.ReadError("connection failed after usage")


@pytest.mark.asyncio
@pytest.mark.usefixtures("cleanup_event_bus")
@pytest.mark.parametrize(
    "case", ["openai_no_usage", "openai_with_usage", "anthropic_no_stop"]
)
async def test_stop_reason_requires_usage_and_final_frame_in_same_attempt(
    metrics, monkeypatch, case
):
    registry, recorder = metrics
    agent = WingRuntime().create_session(backend="memory").agent
    config = ProviderConfig(
        name="retry-test",
        base_url="https://example.test",
        api_key="test",
        max_retries=1,
        max_retry_delay=0,
    )
    if case.startswith("openai"):
        provider = OpenAICompatProvider(config)
        text_frame = {"choices": [{"delta": {"content": "answer"}}]}
        usage = {"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}
        first_lines = openai_sse(
            [
                text_frame,
                {"choices": [{"delta": {}, "finish_reason": "length"}]},
                usage,
            ],
            done=False,
        )
        final_frames = [
            text_frame,
            {"choices": [{"delta": {}, "finish_reason": "stop"}]},
        ]
        if case == "openai_with_usage":
            final_frames.append(usage)
        final_lines = openai_sse(final_frames)
    else:
        provider = AnthropicProvider(config)
        text_frame = {
            "type": "content_block_start",
            "index": 0,
            "content_block": {"type": "text", "text": "answer"},
        }
        delta = {
            "type": "message_delta",
            "delta": {"stop_reason": "max_tokens"},
            "usage": {"input_tokens": 10, "output_tokens": 5},
        }
        first_lines = anthropic_sse([text_frame, delta, {"type": "message_stop"}])
        final_lines = anthropic_sse([text_frame, delta])

    attempts = 0

    async def send(request, *, stream):
        nonlocal attempts
        attempts += 1
        if attempts == 1:
            return httpx.Response(
                200, stream=_BrokenStream(first_lines), request=request
            )
        return httpx.Response(200, text="\n".join(final_lines), request=request)

    monkeypatch.setattr(provider._client, "send", send)
    event_bus.subscribe(recorder.on_event)
    try:
        await agent._loop._call_llm(provider, [], "test-model", None)
        assert attempts == 2
        text = registry.render()
        expected_calls = 2 if case == "openai_with_usage" else 1
        assert (
            f'wing_llm_calls_total{{provider="retry-test",model="test-model"}} {expected_calls}\n'
            in text
        )
        samples = [
            line
            for line in text.splitlines()
            if line.startswith("wing_llm_stop_reasons_total{")
        ]
        expected = (
            ['wing_llm_stop_reasons_total{reason="stop"} 1']
            if expected_calls == 2
            else []
        )
        assert samples == expected
    finally:
        event_bus.unsubscribe(recorder.on_event)
        await agent.shutdown()
        await close_providers()
        await provider.aclose()


@pytest.mark.asyncio
@pytest.mark.usefixtures("cleanup_event_bus")
@pytest.mark.parametrize("failure", ["store", "hook", "http_429", "invalid_generation"])
async def test_llm_errors_follow_failure_ownership(metrics, monkeypatch, failure):
    registry, recorder = metrics
    agent = WingRuntime().create_session(backend="memory").agent
    provider = agent.model_provider
    assert isinstance(provider, OpenAICompatProvider)
    monkeypatch.setattr(provider.config, "max_retries", 1)
    monkeypatch.setattr(provider.config, "max_retry_delay", 0)
    requests = 0
    hook_attempts = 0

    @with_retry(max_retries=1, base_delay=0, label="transport")
    async def fail_hook(_content):
        nonlocal hook_attempts
        hook_attempts += 1
        raise OSError(errno.ENOSPC, "disk full")

    async def send(request, *, stream):
        nonlocal requests
        requests += 1
        if failure == "hook":
            lines = openai_sse([{"choices": [{"delta": {"content": "answer"}}]}])
            return httpx.Response(200, text="\n".join(lines), request=request)
        if failure == "http_429":
            return httpx.Response(429, text="rate limited", request=request)
        return httpx.Response(200, text="data: [DONE]\n\n", request=request)

    async def fail_context(**kwargs):
        raise OSError(errno.ENOSPC, "disk full")

    monkeypatch.setattr(provider._client, "send", send)
    if failure == "store":
        monkeypatch.setattr(agent.context_manager, "get_messages_for_llm", fail_context)
    if failure == "hook":
        hooks.on("before_user_message")(fail_hook)
    event_bus.subscribe(recorder.on_event)
    try:
        set_retry_observer(recorder.on_retry)
        await agent.post("question", request_id="llm-error-ownership")
        subtype = "success" if failure == "hook" else "error_during_execution"
        await wait_until_async(
            lambda: f'wing_turns_total{{subtype="{subtype}"}} 1\n' in registry.render()
        )
        text = registry.render()
        failures = [
            line
            for line in text.splitlines()
            if line.startswith("wing_llm_errors_total{")
        ]
        retries = [
            line
            for line in text.splitlines()
            if line.startswith("wing_llm_retries_total{")
        ]
        if failure in ("store", "hook"):
            assert (requests, hook_attempts) == (
                (1, 2) if failure == "hook" else (0, 0)
            )
            assert failures == []
            assert retries == []
        else:
            stage = "transport" if failure == "http_429" else "generation"
            assert requests == 2
            assert failures == [f'wing_llm_errors_total{{class="{failure}"}} 1']
            assert retries == [f'wing_llm_retries_total{{stage="{stage}"}} 1']
    finally:
        set_retry_observer(None)
        if failure == "hook":
            hooks.off("before_user_message", fail_hook)
        event_bus.unsubscribe(recorder.on_event)
        await agent.shutdown()
        await close_providers()
