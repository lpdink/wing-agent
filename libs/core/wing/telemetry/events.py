"""Project terminal events and LLM retry outcomes into process-local metrics."""

from __future__ import annotations

from collections.abc import Callable

import httpx

from wing.common.with_retry import set_retry_observer
from wing.event import (
    AskSettledEvent,
    DoneEvent,
    InterruptedEvent,
    LLMCallFinishedEvent,
    LLMCallMetricsEvent,
    ToolCallResultEvent,
    UserMessageAcceptedEvent,
    WingEvent,
)
from wing.event_bus import event_bus
from wing.schema import LLMRetryStage
from wing.schema.cache import (
    VERDICT_BLOCK_GRANULARITY,
    VERDICT_COLD,
    VERDICT_COLD_EXPIRED,
    VERDICT_HIT,
    VERDICT_PREFIX_BROKEN,
    VERDICT_PROVIDER_UNDERDELIVERED,
)

from .registry import Registry, registry
from .usage import record_provider_tokens

ModelIdentity = Callable[[str, str], tuple[str, str]]

_EVENT_TYPES = frozenset(
    {
        "ask_settled",
        "done",
        "interrupted",
        "llm_call_finished",
        "llm_call_metrics",
        "tool_call_result",
        "user_message_accepted",
    }
)
_TURN_SUBTYPES = frozenset({"success", "error_during_execution", "error_max_turns"})
_BUILTIN_TOOLS = frozenset(
    {
        "Bash",
        "Read",
        "Write",
        "Edit",
        "Glob",
        "Grep",
        "ReadImage",
        "AskUserQuestion",
        "TodoWrite",
        "MemoryWrite",
        "MemoryQuery",
    }
)
_STOP_REASONS = frozenset(
    {
        "stop",
        "length",
        "tool_calls",
        "content_filter",
        "function_call",
        "end_turn",
        "max_tokens",
        "stop_sequence",
        "tool_use",
        "pause_turn",
        "refusal",
        "interrupted",
    }
)
_CACHE_VERDICTS = frozenset(
    {
        VERDICT_BLOCK_GRANULARITY,
        VERDICT_COLD,
        VERDICT_COLD_EXPIRED,
        VERDICT_HIT,
        VERDICT_PREFIX_BROKEN,
        VERDICT_PROVIDER_UNDERDELIVERED,
    }
)
_MARKED_LLM_ERRORS = frozenset(
    {
        "closed",
        "header_timeout",
        "invalid_generation",
        "stream_error",
        "stream_idle",
        "total_timeout",
    }
)


def classify_llm_error(exc: Exception) -> str:
    error_class = getattr(exc, "error_class", None)
    if error_class in _MARKED_LLM_ERRORS:
        return error_class

    status = getattr(exc, "status_code", None)
    if isinstance(status, int):
        if status == 429:
            return "http_429"
        if 500 <= status < 600:
            return "http_5xx"
        if 400 <= status < 500:
            return "http_4xx"
    if isinstance(exc, (httpx.TimeoutException, TimeoutError)):
        return "timeout"
    if isinstance(exc, httpx.TransportError):
        return "connect"
    return "other"


class MetricsRecorder:
    def __init__(
        self, *, identity: ModelIdentity, registry: Registry = registry
    ) -> None:
        self._identity = identity
        self._turns = registry.counter(
            "wing_turns_total", "Completed turns by result", ("subtype",)
        )
        self._turn_duration = registry.histogram(
            "wing_turn_duration_seconds",
            "Turn duration from input commit to completion",
            buckets=(1, 5, 15, 60, 300, 900, 3600),
        )
        self._llm_rounds = registry.histogram(
            "wing_llm_rounds_per_turn",
            "Number of ReAct rounds per completed turn",
            buckets=(1, 2, 3, 5, 8, 13, 21),
        )
        self._interrupts = registry.counter(
            "wing_interrupts_total", "Session interrupts"
        )
        self._user_messages = registry.counter(
            "wing_user_messages_total", "Accepted user inputs"
        )
        self._llm_calls = registry.counter(
            "wing_llm_calls_total",
            "LLM attempts reporting usage",
            ("provider", "model"),
        )
        self._llm_tokens = registry.counter(
            "wing_llm_tokens_total",
            "LLM tokens by kind (cached tokens are a subset of prompt tokens)",
            ("provider", "model", "kind"),
        )
        self._llm_duration = registry.histogram(
            "wing_llm_duration_seconds",
            "LLM call duration through the usage frame, including transport retries",
            ("provider", "model"),
            buckets=(0.1, 0.5, 1, 2, 5, 10, 30, 60, 180, 600),
        )
        self._llm_first_chunk = registry.histogram(
            "wing_llm_first_chunk_seconds",
            "Time to the first LLM chunk (response headers if the stream is empty)",
            ("provider", "model"),
            buckets=(0.2, 0.5, 1, 2, 5, 10, 30, 60),
        )
        self._llm_stop_reasons = registry.counter(
            "wing_llm_stop_reasons_total",
            "Final stop reasons of completed LLM calls reporting usage",
            ("reason",),
        )
        self._cache_verdicts = registry.counter(
            "wing_cache_verdicts_total", "LLM prompt cache verdicts", ("verdict",)
        )
        self._cache_expected_tokens = registry.counter(
            "wing_llm_cache_expected_tokens_total",
            "LLM prompt tokens expected to hit the cache",
        )
        self._tool_calls = registry.counter(
            "wing_tool_calls_total", "Tool calls by outcome", ("tool", "outcome")
        )
        self._tool_duration = registry.histogram(
            "wing_tool_duration_seconds",
            "Duration of executed tool calls",
            ("tool",),
            buckets=(0.05, 0.2, 1, 5, 15, 60, 300),
        )
        self._asks_settled = registry.counter(
            "wing_asks_settled_total", "Ask rounds settled by state", ("state",)
        )
        self._llm_errors = registry.counter(
            "wing_llm_errors_total", "Final LLM failures by class", ("class",)
        )
        self._llm_retries = registry.counter(
            "wing_llm_retries_total",
            "LLM failures followed by retry backoff",
            ("stage",),
        )

    def on_event(self, event: WingEvent) -> None:
        if event.type not in _EVENT_TYPES:
            return
        if isinstance(event, DoneEvent):
            turn = event.turn
            if turn is not None and turn.subtype in _TURN_SUBTYPES:
                self._turns.inc(subtype=turn.subtype)
                if turn.duration_seconds is not None:
                    self._turn_duration.observe(turn.duration_seconds)
                self._llm_rounds.observe(turn.rounds)
        elif isinstance(event, LLMCallMetricsEvent):
            self._record_llm_call(event)
        elif isinstance(event, LLMCallFinishedEvent):
            reason = (
                event.stop_reason if event.stop_reason in _STOP_REASONS else "other"
            )
            self._llm_stop_reasons.inc(reason=reason)
        elif isinstance(event, ToolCallResultEvent):
            self._record_tool_call(event)
        elif isinstance(event, AskSettledEvent):
            self._asks_settled.inc(state=event.state)
        elif isinstance(event, InterruptedEvent):
            self._interrupts.inc()
        elif isinstance(event, UserMessageAcceptedEvent):
            self._user_messages.inc()

    def _record_llm_call(self, event: LLMCallMetricsEvent) -> None:
        provider, model = self._identity(event.provider, event.model)
        self._llm_calls.inc(provider=provider, model=model)
        for kind, amount in (
            ("prompt", event.prompt_tokens),
            ("completion", event.completion_tokens),
            ("cached", event.cached_tokens),
        ):
            record_provider_tokens(
                self._llm_tokens, amount, provider=provider, model=model, kind=kind
            )
        if event.duration_ms > 0:
            self._llm_duration.observe(
                event.duration_ms / 1000, provider=provider, model=model
            )
        self._llm_first_chunk.observe(
            event.first_chunk_rt_ms / 1000, provider=provider, model=model
        )
        if event.cache_verdict in _CACHE_VERDICTS:
            self._cache_verdicts.inc(verdict=event.cache_verdict)
        if event.cache_expected_tokens is not None:
            self._cache_expected_tokens.inc(event.cache_expected_tokens)

    def _record_tool_call(self, event: ToolCallResultEvent) -> None:
        tool = event.tool_name if event.tool_name in _BUILTIN_TOOLS else "other"
        if event.duration_ms is None:
            self._tool_calls.inc(tool=tool, outcome="not_executed")
            return
        self._tool_calls.inc(tool=tool, outcome="ok" if event.tool_success else "error")
        self._tool_duration.observe(event.duration_ms / 1000, tool=tool)

    def on_retry(self, subject: str, exc: Exception, exhausted: bool) -> None:
        if subject not in LLMRetryStage:
            return
        if not exhausted:
            self._llm_retries.inc(stage=subject)
            return
        error_class = classify_llm_error(exc)
        # Generation owns response validation. Provider retries own request failures.
        if subject == LLMRetryStage.TRANSPORT or error_class == "invalid_generation":
            self._llm_errors.inc(**{"class": error_class})


_recorder: MetricsRecorder | None = None
_installed = False


def install(*, identity: ModelIdentity) -> None:
    """Bind the identity projection on the first process-wide install.

    Gateway shutdown keeps the subscription. Reattaching after uninstall reuses
    the original recorder and its identity projection.
    """
    global _recorder, _installed
    if _installed:
        return
    if _recorder is None:
        _recorder = MetricsRecorder(identity=identity)
    event_bus.subscribe(_recorder.on_event)
    set_retry_observer(_recorder.on_retry)
    _installed = True


def uninstall() -> None:
    """Detach the process recorder while retaining its metric families and samples."""
    global _installed
    if not _installed or _recorder is None:
        return
    event_bus.unsubscribe(_recorder.on_event)
    set_retry_observer(None)
    _installed = False
