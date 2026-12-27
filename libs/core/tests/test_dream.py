"""Dreams run through real Agents, the file store, aside and MemoryService."""

from __future__ import annotations

import asyncio
import json
from collections import deque
from collections.abc import AsyncIterator, Callable
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path
from unittest.mock import create_autospec

import httpx
import pytest
import pytest_asyncio

from _support import wait_until_async
from wing.agent import aside as aside_module
from wing.agent import dream as dream_module
from wing.agent.dream import _notes
from wing.aside import AsideResult
from wing.config import Config, get_config
from wing.context.cache_store import CacheStore
from wing.db import get_database
from wing.event import (
    AsideDoneEvent,
    AsideStartedEvent,
    NoticeEvent,
    TurnResultEvent,
    WingEvent,
)
from wing.event_bus import event_bus
from wing.memory.service import MemoryService
from wing.memory.types import Document, DreamNote, MemoryKernel, MemoryWriteUnconfirmed
from wing.provider.anthropic.provider import AnthropicProvider
from wing.provider.base import ModelProvider, RequestOptions, StreamAccumulator
from wing.provider.openai.provider import OpenAICompatProvider
from wing.runtime import WingRuntime
from wing.schema import CachePart, LLMResponse, LLMUsage, Message, Tool, ToolUseBlock
from wing.schema.message import TextBlock
from wing.session import Session, SessionManager
from wing.store import FileSessionStore, MemorySessionStore
from wing.telemetry import registry

pytestmark = [pytest.mark.asyncio, pytest.mark.usefixtures("cleanup_event_bus")]


def notes(*summaries: str) -> str:
    return json.dumps(
        [
            {"summary": summary, "content": f"Details for {summary}"}
            for summary in summaries
        ]
    )


class FakeKernel:
    def __init__(self) -> None:
        self.documents: dict[int, Document] = {}
        self.attempts: list[DreamNote] = []
        self.errors: dict[str, Exception] = {}
        self.save_gate: asyncio.Event | None = None

    async def create(self, note: DreamNote) -> Document:
        self.attempts.append(note)
        if note.summary in self.errors:
            raise self.errors[note.summary]
        if self.save_gate is not None:
            try:
                await self.save_gate.wait()
            except asyncio.CancelledError:
                await self.save_gate.wait()
        document = Document(
            id=len(self.documents) + 1,
            source=note.source,
            summary=note.summary,
            content=note.content,
            ts=note.ts,
            session_id=note.session_id,
            workspace=note.workspace,
            model_name=note.model_name,
            message_uuid=note.message_uuid,
        )
        self.documents[document.id] = document
        return document


class ScriptProvider(ModelProvider):
    def __init__(self, config: Config, provider_name: str = "default") -> None:
        super().__init__()
        self._config = config.get_provider(provider_name)
        self._config.max_retry_delay = 0
        self.calls: list[list[Message]] = []
        self.dreams: list[list[Message]] = []
        self.replies: deque[str] = deque()
        self.gate: asyncio.Event | None = None
        self.keep_running_on_cancel = False
        self.record_usage = False
        self.main_replies: deque[LLMResponse] = deque()

    async def _generate(
        self,
        messages: list[Message],
        model: str,
        tools: list[Tool] | None = None,
        stream: bool = False,
        accumulator: StreamAccumulator | None = None,
        options: RequestOptions | None = None,
    ) -> AsyncIterator[LLMResponse]:
        self.calls.append(messages)
        if (messages[-1].content or "").startswith("请整理这段会话"):
            self.dreams.append(messages)
            response = self.replies.popleft() if self.replies else "[]"
            if self.gate is not None:
                try:
                    await self.gate.wait()
                except asyncio.CancelledError:
                    if not self.keep_running_on_cancel:
                        raise
                    await self.gate.wait()
        elif self.main_replies:
            yield self.main_replies.popleft()
            return
        else:
            response = "main reply"
        if (
            self.record_usage
            and options is not None
            and options.cache_probe is not None
        ):
            options.cache_probe.set_segments(
                [CachePart.text("test:context", str(len(messages)))]
            )
        yield LLMResponse(
            content=response,
            content_blocks=[TextBlock(text=response)],
            usage=LLMUsage(prompt_tokens=100, completion_tokens=10, stop_reason="stop")
            if self.record_usage
            else LLMUsage(stop_reason="stop"),
        )


def _samples() -> dict[str, float]:
    samples = {}
    for line in registry.render().splitlines():
        if line.startswith(("wing_dream_", "wing_aside_")):
            series, value = line.rsplit(" ", 1)
            samples[series] = float(value)
    return samples


def _delta(before: dict[str, float]) -> dict[str, float]:
    return {
        series: value - before.get(series, 0)
        for series, value in _samples().items()
        if value != before.get(series, 0)
    }


@dataclass
class Harness:
    manager: SessionManager
    provider: ScriptProvider
    events: list[WingEvent]
    kernel: FakeKernel
    service: MemoryService
    clock_offset: float = 0

    async def until(
        self, predicate: Callable[[], bool], *, msg: str = "条件未满足"
    ) -> None:
        # PR #500：基线中 sleep(0) 在 2 秒内轮询超 16 万次仍未等到完成事件。
        # 降低轮询频率，保留原 2 秒上限，避免放宽测试判据。
        timeout = 2
        await wait_until_async(
            predicate, timeout=timeout, msg=f"Dream 测试等待超时（{timeout}s），{msg}"
        )

    async def advance(self, seconds: float) -> None:
        self.clock_offset += seconds
        for _ in range(12):
            await asyncio.sleep(0)

    async def chat(self, session: Session, count: int = 1) -> None:
        for _ in range(count):
            cursor = len(self.events)
            await session.agent.post(f"work {cursor}")
            await self.until(
                lambda: (
                    session.status == "idle"
                    and any(
                        isinstance(event, TurnResultEvent)
                        and event.session_id == session.session_id
                        for event in self.events[cursor:]
                    )
                ),
                msg="等待会话空闲并收到本轮 TurnResultEvent",
            )

    async def completed(self, count: int) -> None:
        await self.until(
            lambda: (
                sum(isinstance(event, AsideDoneEvent) for event in self.events) >= count
            ),
            msg=f"等待至少 {count} 个 AsideDoneEvent",
        )
        await self.advance(0)


@pytest_asyncio.fixture
async def harness(
    tmp_path, monkeypatch, _isolate_config, install_provider
) -> AsyncIterator[Harness]:
    config: Config = _isolate_config
    config.memory.dream_idle_seconds = 270
    kernel = FakeKernel()
    mock_kernel = create_autospec(MemoryKernel, instance=True)
    mock_kernel.create.side_effect = kernel.create
    mock_kernel.get.side_effect = kernel.documents.get
    service = MemoryService(mock_kernel)
    manager = SessionManager(
        {
            "file": FileSessionStore(tmp_path / "sessions"),
            "memory": MemorySessionStore(),
        },
        memory=service,
    )
    provider = ScriptProvider(config)
    install_provider(provider)
    events: list[WingEvent] = []
    event_bus.subscribe(events.append)
    run = Harness(manager, provider, events, kernel, service)
    loop = asyncio.get_running_loop()
    original_time = loop.time
    monkeypatch.setattr(loop, "time", lambda: original_time() + run.clock_offset)
    try:
        yield run
    finally:
        for gate in (provider.gate, kernel.save_gate):
            if gate is not None:
                gate.set()
        await manager.stop_dreaming()
        for session in manager.iter_sessions():
            manager.evict(session.session_id, "test cleanup")
        await manager.wait_teardowns()
        event_bus.unsubscribe(events.append)


def _frozen_count(messages: list[Message], count: int) -> bool:
    return f"最后约 {count} 次助手回复" in (messages[-1].content or "")


async def test_incremental_windows_and_frozen_origin(
    harness: Harness, tmp_path: Path, monkeypatch
) -> None:
    monkeypatch.setattr(dream_module, "_GENERATION_TIMEOUT_SECONDS", 600)
    run = harness
    session = run.manager.create_session(workspace=str(tmp_path))
    await run.chat(session, 5)
    await run.advance(500)
    assert not run.provider.dreams
    await run.chat(session)
    await run.advance(269)
    assert not run.provider.dreams
    await run.chat(session)
    run.provider.gate = asyncio.Event()
    run.provider.replies.extend(
        (notes("first", "second"), notes("third"), "[]", "not JSON", "[]")
    )
    frozen_uuid = session.context_manager.last_context_message_uuid()
    await run.advance(269)
    assert not run.provider.dreams
    await run.advance(2)
    await run.until(lambda: len(run.provider.dreams) == 1)
    assert _frozen_count(run.provider.dreams[0], 7)
    assert run.provider.dreams[0][-2].uuid == frozen_uuid
    session.agent.set_cwd(tmp_path / "new")
    session.agent.set_model("new-model")
    await run.chat(session, 6)
    await run.advance(271)
    assert len(run.provider.dreams) == 1
    run.provider.gate.set()
    await run.completed(2)
    assert _frozen_count(run.provider.dreams[1], 6)
    first, second, third = run.kernel.attempts
    assert list(run.kernel.documents) == [1, 2, 3]
    assert all(
        datetime.fromisoformat(note.ts).tzinfo is not None
        for note in (first, second, third)
    )
    assert [doc.summary for doc in run.kernel.attempts] == ["first", "second", "third"]
    assert all(doc.message_uuid == frozen_uuid for doc in (first, second))
    assert first.workspace == str(tmp_path) and first.model_name == "gpt-4"
    assert third.workspace == str(tmp_path / "new") and third.model_name == "new-model"
    detail = await run.service.get(1)
    assert detail.summary == "first" and detail.source == "dream"
    await run.chat(session, 6)
    await run.advance(271)
    await run.completed(3)
    await run.advance(36000)
    assert len(run.provider.dreams) == 3
    await run.chat(session, 6)
    await run.advance(271)
    await run.completed(4)
    assert any(
        isinstance(event, NoticeEvent) and event.level == "warning"
        for event in run.events
    )
    await run.advance(36000)
    assert len(run.provider.dreams) == 4
    await run.chat(session, 6)
    await run.advance(271)
    await run.completed(5)
    assert _frozen_count(run.provider.dreams[4], 12)
    assert run.kernel.attempts == [first, second, third]


@pytest.mark.parametrize(
    "failures,expected_outcome",
    [(1, "partial"), (3, "write_error")],
)
async def test_known_save_failures_and_full_batch_validation(
    harness: Harness, failures: int, expected_outcome: str
) -> None:
    run = harness
    session = run.manager.create_session()
    summaries = ["first", "second", "third"]
    run.kernel.errors.update(
        {name: RuntimeError("storage error") for name in summaries[:failures]}
    )
    run.provider.replies.extend(
        (
            notes(*summaries),
            '[{"summary":"good","content":"body"},{"summary":"bad","content":null}]',
        )
    )
    before = _samples()
    await run.chat(session, 6)
    await run.advance(271)
    await run.completed(1)
    assert [doc.summary for doc in run.kernel.documents.values()] == summaries[
        failures:
    ]
    assert any(
        isinstance(event, NoticeEvent)
        and f"已保存 {3 - failures} 条，{failures} 条保存失败" in event.message
        for event in run.events
    )
    await run.chat(session, 6)
    await run.advance(271)
    await run.completed(2)
    assert _frozen_count(run.provider.dreams[1], 12)
    assert len(run.kernel.attempts) == 3
    expected = {
        'wing_aside_started_total{purpose="dream"}': 2,
        'wing_aside_finished_total{purpose="dream",outcome="success"}': 2,
        "wing_dream_started_total": 2,
        f'wing_dream_finished_total{{outcome="{expected_outcome}"}}': 1,
        'wing_dream_finished_total{outcome="invalid"}': 1,
        'wing_dream_notes_total{outcome="failed"}': failures,
    }
    if failures < len(summaries):
        expected['wing_dream_notes_total{outcome="inserted"}'] = (
            len(summaries) - failures
        )
    assert _delta(before) == expected


async def test_queued_dreams_do_not_pin_or_survive_release(
    harness: Harness, _isolate_config
) -> None:
    run = harness
    _isolate_config.memory.dream_idle_seconds = None
    first, released, next_session = (run.manager.create_session() for _ in range(3))
    memory = run.manager.create_session(backend="memory")
    run.provider.gate = asyncio.Event()
    for session in (first, released, next_session, memory):
        await run.chat(session, 6)
    await run.advance(271)
    await run.until(lambda: len(run.provider.dreams) == 1)
    assert run.manager.release_session(released.session_id)[0]
    await run.manager.wait_teardowns()
    resumed = run.manager.resume_session(released.session_id)
    assert resumed is not released
    run.provider.gate.set()
    await run.completed(2)
    await run.advance(1000)
    assert len(run.provider.dreams) == 2
    assert [
        event.session_id for event in run.events if isinstance(event, AsideStartedEvent)
    ] == [first.session_id, next_session.session_id]
    await run.chat(resumed, 6)
    await run.advance(271)
    await run.completed(3)


@pytest.mark.parametrize(
    "action", ["interrupt", "rewind", "replace", "evict", "shutdown"]
)
async def test_invalidated_generation_never_begins_saving(
    harness: Harness, action: str
) -> None:
    run = harness
    session = run.manager.create_session()
    run.provider.gate = asyncio.Event()
    run.provider.keep_running_on_cancel = action == "rewind"
    run.provider.replies.append(notes("invalidated"))
    await run.chat(session, 6)
    await run.advance(271)
    await run.until(lambda: len(run.provider.dreams) == 1)
    if action == "interrupt":
        await session.agent.interrupt()
    elif action == "rewind":
        runtime = WingRuntime()
        runtime.sm = run.manager
        target = session.context_manager.get_context_window()[0].uuid
        assert target is not None
        runtime.rewind_session(session.session_id, target)
        await run.advance(0)
        run.provider.gate.set()
        await run.completed(1)
        await run.chat(session, 5)
        await run.advance(271)
        assert len(run.provider.dreams) == 1
    elif action == "replace":
        old_agent = session.agent
        await session.switch_template(run.manager.template_manager.require(None))
        assert session.agent is not old_agent
    elif action == "evict":
        assert run.manager.evict(session.session_id, "test forced eviction")
        await run.manager.wait_teardowns()
    else:
        await run.manager.stop_dreaming()
    await run.advance(1000)
    assert run.kernel.attempts == []


async def test_interrupt_allows_started_save_to_finish_but_skips_next(
    harness: Harness,
) -> None:
    run = harness
    session = run.manager.create_session()
    run.kernel.save_gate = asyncio.Event()
    run.provider.replies.append(notes("started", "skipped"))
    await run.chat(session, 6)
    await run.advance(271)
    await run.until(lambda: len(run.kernel.attempts) == 1)
    await session.agent.interrupt()
    run.kernel.save_gate.set()
    await run.until(lambda: bool(run.kernel.documents))
    await run.advance(1000)
    assert [doc.summary for doc in run.kernel.attempts] == ["started"]


async def test_valid_retry_and_parallel_tools_count_once_each(harness: Harness) -> None:
    run = harness
    session = run.manager.create_session()
    run.provider.main_replies.extend(
        (
            LLMResponse(content_blocks=[]),
            LLMResponse(
                content_blocks=[
                    ToolUseBlock(id="one", name="Unknown"),
                    ToolUseBlock(id="two", name="Unknown"),
                ],
                usage=LLMUsage(stop_reason="tool_calls"),
            ),
        )
    )
    await run.chat(session, 4)
    assert len(run.provider.calls) == 6
    await run.advance(500)
    assert not run.provider.dreams
    await run.chat(session)
    await run.advance(271)
    await run.completed(1)
    assert _frozen_count(run.provider.dreams[0], 6)


async def test_manual_compaction_restarts_idle_interval(
    harness: Harness, monkeypatch
) -> None:
    run = harness
    session = run.manager.create_session()
    compact_gate = asyncio.Event()

    async def compact(**_kwargs):
        await compact_gate.wait()
        return 2, 1

    monkeypatch.setattr(session.context_manager, "do_manual_compact", compact)
    await run.chat(session, 6)
    await run.advance(269)
    async with asyncio.TaskGroup() as group:
        group.create_task(session.agent.compact())
        try:
            await run.until(lambda: session.agent.compacting)
            await run.advance(500)
            assert not run.provider.dreams
        finally:
            compact_gate.set()
    await run.advance(269)
    assert not run.provider.dreams
    await run.advance(2)
    await run.completed(1)


async def test_failed_turn_cannot_arm_the_timer(harness: Harness) -> None:
    run = harness
    session = run.manager.create_session()
    await run.chat(session, 5)
    session.agent.set_max_turns(1)
    run.provider.main_replies.append(
        LLMResponse(
            content_blocks=[ToolUseBlock(id="last", name="Unknown")],
            usage=LLMUsage(stop_reason="tool_calls"),
        )
    )
    await run.chat(session)
    assert any(
        isinstance(event, TurnResultEvent) and event.is_error for event in run.events
    )
    await run.advance(500)
    assert not run.provider.dreams
    await run.chat(session)
    await run.advance(271)
    await run.completed(1)
    assert _frozen_count(run.provider.dreams[0], 7)


async def test_dream_cache_observation_keeps_the_main_head(harness: Harness) -> None:
    run = harness
    run.provider.record_usage = True
    session = run.manager.create_session()
    await run.chat(session, 6)
    cache = CacheStore(session.session_id)
    head = cache.head_fp()
    assert head is not None
    await run.advance(271)
    await run.completed(1)
    assert cache.head_fp() == head
    rows = get_database().query(
        "SELECT purpose FROM cache_call WHERE session_id = ? ORDER BY id DESC LIMIT 2",
        (session.session_id,),
    )
    assert [row["purpose"] for row in rows] == ["aside:dream", "main"]


@pytest.mark.parametrize(
    ("body", "stop", "tools"),
    [
        ("[]", "length", ()),
        ("[]", "max_tokens", ()),
        ("[]", "stop", ("Bash",)),
        ("[]", None, ()),
        ("```json\n[]\n```", "stop", ()),
        ('[{"summary":"x","summary":"y","content":"z"}]', "stop", ()),
        ('[{"summary":"x","content":"y","extra":0}]', "stop", ()),
        (notes("1", "2", "3", "4"), "stop", ()),
        (notes(" "), "stop", ()),
        (notes("x" * 241), "stop", ()),
        (notes("\x00"), "stop", ()),
        (notes("\ud800"), "stop", ()),
    ],
)
async def test_rejects_invalid_outputs(
    body: str, stop: str | None, tools: tuple[str, ...]
) -> None:
    result = AsideResult(
        "dream", body, None, LLMUsage(), stop, tools, None, "model", "provider", 0
    )
    with pytest.raises(ValueError):
        _notes(result)


async def test_queued_failed_turn_cannot_reuse_an_idle_timestamp(
    harness: Harness, monkeypatch
) -> None:
    monkeypatch.setattr(dream_module, "_GENERATION_TIMEOUT_SECONDS", 600)
    run = harness
    session = run.manager.create_session()
    run.provider.gate = asyncio.Event()
    await run.chat(session, 6)
    await run.advance(271)
    await run.until(lambda: len(run.provider.dreams) == 1)
    await run.chat(session, 5)
    entered, finish = asyncio.Event(), asyncio.Event()
    original = run.provider._generate

    async def generate(messages, *args, **kwargs):
        if messages[-1].content == "successful turn":
            entered.set()
            await finish.wait()
        elif messages[-1].content == "queued failure":
            yield LLMResponse(
                content_blocks=[ToolUseBlock(id="failing", name="Unknown")],
                usage=LLMUsage(stop_reason="tool_calls"),
            )
            return
        async for chunk in original(messages, *args, **kwargs):
            yield chunk

    monkeypatch.setattr(run.provider, "_generate", generate)
    session.agent.set_max_turns(1)
    await session.agent.post("successful turn")
    await run.until(entered.is_set)
    await session.agent.post("queued failure")
    finish.set()
    await run.until(
        lambda: (
            session.status == "idle"
            and any(
                isinstance(event, TurnResultEvent) and event.is_error
                for event in run.events
            )
        )
    )
    run.provider.gate.set()
    await run.completed(1)

    async def compact(**_kwargs):
        return 2, 1

    monkeypatch.setattr(session.context_manager, "do_manual_compact", compact)
    await session.agent.compact()
    await run.advance(271)
    assert len(run.provider.dreams) == 1
    await run.chat(session)
    await run.advance(271)
    await run.completed(2)


async def test_main_turn_that_absorbs_interrupt_cannot_arm_dream(
    harness: Harness, monkeypatch
) -> None:
    run = harness
    session = run.manager.create_session()
    await run.chat(session, 5)
    started, absorbed = asyncio.Event(), asyncio.Event()
    original = run.provider._generate

    async def generate(messages, *args, **kwargs):
        if messages[-1].content == "interrupt this turn":
            started.set()
            try:
                await asyncio.Future()
            except asyncio.CancelledError:
                absorbed.set()
            yield LLMResponse(
                content_blocks=[TextBlock(text="finished despite cancellation")],
                usage=LLMUsage(stop_reason="stop"),
            )
            return
        async for chunk in original(messages, *args, **kwargs):
            yield chunk

    monkeypatch.setattr(run.provider, "_generate", generate)
    await session.agent.post("interrupt this turn")
    await run.until(started.is_set)
    async with asyncio.TaskGroup() as group:
        group.create_task(session.agent.interrupt())
        await run.until(absorbed.is_set)
        await run.advance(7)
    await run.advance(271)
    assert not run.provider.dreams
    await run.chat(session)
    await run.advance(271)
    await run.completed(1)


async def test_dream_uses_frozen_provider_name_and_model(
    harness: Harness, monkeypatch, install_provider
) -> None:
    run = harness
    session = run.manager.create_session()
    alternate = ScriptProvider(get_config(), "alt")
    install_provider(alternate)
    run.provider.replies.append(notes("default provider"))
    await run.chat(session, 6)
    original = session.context_manager.snapshot

    def snapshot(*args, **kwargs):
        result = original(*args, **kwargs)
        asyncio.get_running_loop().call_soon(
            session.agent.set_model, "qwen3-max", "alt"
        )
        return result

    monkeypatch.setattr(session.context_manager, "snapshot", snapshot)
    await run.advance(271)
    await run.completed(1)
    assert session.agent.provider_name == "alt"
    assert len(run.provider.dreams) == 1 and not alternate.dreams
    (record,) = run.kernel.attempts
    assert record.model_name == "gpt-4" and record.summary == "default provider"


async def test_cancelled_partial_save_reports_the_confirmed_failure(
    harness: Harness,
) -> None:
    run = harness
    session = run.manager.create_session()
    run.kernel.errors["fails"] = RuntimeError("storage error")
    run.kernel.save_gate = asyncio.Event()
    run.provider.replies.append(notes("fails", "in flight", "unattempted"))
    before = _samples()
    await run.chat(session, 6)
    await run.advance(271)
    await run.until(lambda: len(run.kernel.attempts) == 2)
    await session.agent.interrupt()
    run.kernel.save_gate.set()
    await run.until(
        lambda: any(
            isinstance(event, NoticeEvent) and event.level == "warning"
            for event in run.events
        )
    )
    assert [doc.summary for doc in run.kernel.attempts] == ["fails", "in flight"]
    warning = next(event for event in run.events if isinstance(event, NoticeEvent))
    assert (
        warning.message
        == "记忆整理已保存 0 条，1 条保存失败。1 条提交结果未确认。1 条未尝试。"
    )
    await run.until(lambda: bool(run.kernel.documents))
    assert [doc.summary for doc in run.kernel.documents.values()] == ["in flight"]
    assert _delta(before) == {
        'wing_aside_started_total{purpose="dream"}': 1,
        'wing_aside_finished_total{purpose="dream",outcome="success"}': 1,
        "wing_dream_started_total": 1,
        'wing_dream_finished_total{outcome="cancelled"}': 1,
        'wing_dream_notes_total{outcome="failed"}': 1,
        'wing_dream_notes_total{outcome="unconfirmed"}': 1,
        'wing_dream_notes_total{outcome="skipped"}': 1,
    }


@pytest.mark.parametrize("error", [TimeoutError, MemoryWriteUnconfirmed])
async def test_unknown_commit_takes_precedence_over_partial_save(
    harness: Harness, error: type[Exception]
) -> None:
    run = harness
    session = run.manager.create_session()
    run.kernel.errors.update(unknown=error(), rejected=RuntimeError("storage error"))
    run.provider.replies.extend((notes("committed", "rejected", "unknown"), "[]"))
    before = _samples()
    await run.chat(session, 6)
    await run.advance(271)
    await run.completed(1)
    notice = next(event for event in run.events if isinstance(event, NoticeEvent))
    assert notice.message == "记忆整理已保存 1 条，1 条保存失败。1 条提交结果未确认。"
    assert _delta(before) == {
        'wing_aside_started_total{purpose="dream"}': 1,
        'wing_aside_finished_total{purpose="dream",outcome="success"}': 1,
        "wing_dream_started_total": 1,
        'wing_dream_finished_total{outcome="unconfirmed"}': 1,
        'wing_dream_notes_total{outcome="inserted"}': 1,
        'wing_dream_notes_total{outcome="failed"}': 1,
        'wing_dream_notes_total{outcome="unconfirmed"}': 1,
    }
    assert [note.summary for note in run.kernel.attempts] == [
        "committed",
        "rejected",
        "unknown",
    ]

    await run.chat(session, 6)
    await run.advance(271)
    await run.completed(2)
    assert _frozen_count(run.provider.dreams[1], 12)


async def test_snapshot_failure_counts_only_as_dream(
    harness: Harness, monkeypatch
) -> None:
    run = harness
    session = run.manager.create_session()

    def unavailable(*args, **kwargs):
        raise RuntimeError("snapshot failed")

    await run.chat(session, 6)
    monkeypatch.setattr(session.context_manager, "snapshot", unavailable)
    before = _samples()
    await run.advance(271)
    await run.until(lambda: any(isinstance(e, NoticeEvent) for e in run.events))
    assert _delta(before) == {
        "wing_dream_started_total": 1,
        'wing_dream_finished_total{outcome="generation_error"}': 1,
    }
    assert not run.provider.dreams and not run.kernel.attempts


async def test_notice_uses_dream_request_id_after_cold_hydration(
    harness: Harness,
) -> None:
    run = harness
    runtime = WingRuntime()
    runtime.sm = run.manager
    session = run.manager.create_session()
    assert run.manager.release_session(session.session_id)[0]
    await run.manager.wait_teardowns()
    run.provider.replies.append("not JSON")
    await runtime.post("hydrate", session_id=session.session_id, request_id="cold-main")
    await run.until(
        lambda: any(isinstance(event, TurnResultEvent) for event in run.events)
    )
    live = run.manager.get_session(session.session_id)
    assert live is not None and live is not session
    await run.chat(live, 5)
    await run.advance(271)
    await run.completed(1)
    done = next(event for event in run.events if isinstance(event, AsideDoneEvent))
    warning = next(event for event in run.events if isinstance(event, NoticeEvent))
    assert warning.request_id == done.request_id and warning.request_id != "cold-main"


def _sse(*frames: dict) -> str:
    return "".join(f"data: {json.dumps(frame)}\n\n" for frame in frames)


def _openai_text(text: str, finish: str | None = None) -> dict:
    return {"choices": [{"delta": {"content": text}, "finish_reason": finish}]}


def _anthropic_text_with_tool(text: str, tool_id: str | None) -> str:
    tool = {"type": "tool_use", "name": "Ignored", "input": {}}
    if tool_id is not None:
        tool["id"] = tool_id
    return _sse(
        {"type": "content_block_start", "index": 0, "content_block": {"type": "text"}},
        {
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": text},
        },
        {"type": "content_block_stop", "index": 0},
        {"type": "content_block_start", "index": 1, "content_block": tool},
        {"type": "message_delta", "delta": {"stop_reason": "end_turn"}},
        {"type": "message_stop"},
    )


@pytest.mark.parametrize(
    "case",
    [
        "openai_eof",
        "openai_length",
        "openai_stop",
        "anthropic_no_id",
        "anthropic_pending",
    ],
)
async def test_real_provider_dream_output_validation(
    harness: Harness, install_provider, case: str
) -> None:
    run = harness
    session = run.manager.create_session()
    await run.chat(session, 6)
    config = get_config().get_provider("default")
    text = notes("protocol result")
    if case.startswith("openai"):
        provider = OpenAICompatProvider(config)
        stop = {"openai_eof": None, "openai_length": "length", "openai_stop": "stop"}[
            case
        ]
        stream = _sse(_openai_text(text, stop))
    else:
        provider = AnthropicProvider(config)
        stream = _anthropic_text_with_tool(
            text, None if case == "anthropic_no_id" else "tool-1"
        )
    await provider._client.aclose()
    provider._client = httpx.AsyncClient(
        base_url=config.base_url,
        transport=httpx.MockTransport(lambda _: httpx.Response(200, text=stream)),
    )
    install_provider(provider)
    try:
        await run.advance(271)
        await run.until(
            lambda: any(isinstance(event, NoticeEvent) for event in run.events)
        )
        warning = next(event for event in run.events if isinstance(event, NoticeEvent))
        if case == "openai_stop":
            assert warning.level == "info"
            assert [document.summary for document in run.kernel.attempts] == [
                "protocol result"
            ]
        else:
            assert warning.level == "warning"
            assert not run.kernel.attempts
    finally:
        await provider.aclose()


class _Keepalives(httpx.AsyncByteStream):
    async def __aiter__(self) -> AsyncIterator[bytes]:
        while True:
            yield b": keepalive\n\n"
            await asyncio.sleep(0.002)


async def test_keepalive_only_provider_times_out_and_releases_queue(
    harness: Harness, monkeypatch, install_provider
) -> None:
    monkeypatch.setattr(dream_module, "_GENERATION_TIMEOUT_SECONDS", 5)
    run = harness
    first, queued = (run.manager.create_session() for _ in range(2))
    await run.chat(first, 6)
    await run.advance(1)
    await run.chat(queued, 6)
    streams = deque(
        [
            httpx.Response(200, stream=_Keepalives()),
            httpx.Response(
                200, text=_sse(_openai_text(notes("after timeout"), "stop"))
            ),
        ]
    )
    config = get_config().get_provider("default")
    provider = OpenAICompatProvider(config)
    await provider._client.aclose()
    provider._client = httpx.AsyncClient(
        base_url=config.base_url,
        transport=httpx.MockTransport(lambda _: streams.popleft()),
    )
    install_provider(provider)
    try:
        await run.advance(269.25)
        await run.until(lambda: len(streams) == 1)
        await run.advance(1)
        assert len(streams) == 1
        await run.advance(5)
        await run.until(lambda: bool(run.kernel.documents))
        (document,) = run.kernel.attempts
        assert document.session_id == queued.session_id
        warning = next(event for event in run.events if isinstance(event, NoticeEvent))
        assert warning.session_id == first.session_id
        assert warning.message == "记忆整理超时，未保存记录。"
    finally:
        await provider.aclose()


@pytest.mark.parametrize("finish", [None, "length", "unknown"])
async def test_unconfirmed_main_responses_keep_the_text_without_earning_dream(
    harness: Harness, install_provider, finish: str | None
) -> None:
    run = harness
    session = run.manager.create_session()
    streams = deque(
        [
            *(_sse(_openai_text("partial answer", finish)) for _ in range(6)),
            *(_sse(_openai_text("complete answer", "stop")) for _ in range(6)),
            _sse(_openai_text(notes("earned by completed calls"), "stop")),
        ]
    )
    config = get_config().get_provider("default")
    provider = OpenAICompatProvider(config)
    await provider._client.aclose()
    provider._client = httpx.AsyncClient(
        base_url=config.base_url,
        transport=httpx.MockTransport(
            lambda _: httpx.Response(200, text=streams.popleft())
        ),
    )
    install_provider(provider)
    try:
        await run.chat(session, 6)
        results = [event for event in run.events if isinstance(event, TurnResultEvent)]
        assert [event.subtype for event in results] == ["success"] * 6
        assert [event.result for event in results] == ["partial answer"] * 6
        await run.advance(271)
        assert len(streams) == 7
        assert not run.kernel.attempts
        await run.chat(session, 5)
        await run.advance(271)
        assert len(streams) == 2
        await run.chat(session)
        await run.advance(271)
        await run.until(lambda: bool(run.kernel.documents))
        assert [doc.summary for doc in run.kernel.attempts] == [
            "earned by completed calls"
        ]
    finally:
        await provider.aclose()


async def test_timeout_warns_while_cancellation_resistant_provider_holds_the_slot(
    harness: Harness, monkeypatch
) -> None:
    monkeypatch.setattr(dream_module, "_GENERATION_TIMEOUT_SECONDS", 5)
    monkeypatch.setattr(aside_module, "_CANCEL_WAIT_SECONDS", 1)
    run = harness
    first, queued, late = (run.manager.create_session() for _ in range(3))
    await run.chat(first, 6)
    await run.advance(1)
    await run.chat(queued, 6)
    gate = asyncio.Event()
    started: list[str | None] = []
    cancellations = 0
    original = run.provider._generate

    async def generate(messages, model, tools, stream, accumulator, options):
        nonlocal cancellations
        if (messages[-1].content or "").startswith("请整理这段会话"):
            assert options is not None
            started.append(options.session_id)
            if options.session_id == first.session_id:
                while not gate.is_set():
                    try:
                        await gate.wait()
                    except asyncio.CancelledError:
                        cancellations += 1
                yield LLMResponse(
                    content_blocks=[TextBlock(text=notes("late invalid result"))],
                    usage=LLMUsage(stop_reason="stop"),
                )
                return
        async for chunk in original(
            messages, model, tools, stream, accumulator, options
        ):
            yield chunk

    def has_notice(session: Session, fragment: str) -> bool:
        return any(
            isinstance(event, NoticeEvent)
            and event.session_id == session.session_id
            and fragment in event.message
            for event in run.events
        )

    monkeypatch.setattr(run.provider, "_generate", generate)
    run.provider.replies.extend((notes("queued result"), notes("late entrant result")))
    before = _samples()
    try:
        await run.advance(269.25)
        await run.until(lambda: bool(started))
        await run.advance(1)
        assert started == [first.session_id]
        await run.advance(5)
        await run.until(lambda: cancellations == 1)
        assert not gate.is_set()
        assert has_notice(first, "记忆整理超时")
        assert has_notice(queued, "队列已暂停")
        assert _delta(before) == {
            'wing_aside_started_total{purpose="dream"}': 1,
            "wing_dream_started_total": 1,
            'wing_dream_finished_total{outcome="timeout"}': 1,
        }

        await run.chat(late, 6)
        for _ in range(3):
            await run.advance(1.25)
        await run.advance(271)
        await run.until(lambda: has_notice(late, "队列已暂停"))
        assert cancellations == 3
        assert started == [first.session_id]
        assert not run.kernel.attempts

        gate.set()
        await run.until(lambda: len(run.kernel.documents) == 2)
        assert started == [first.session_id, queued.session_id, late.session_id]
        assert has_notice(queued, "队列已恢复")
        assert has_notice(late, "队列已恢复")
        assert [doc.summary for doc in run.kernel.attempts] == [
            "queued result",
            "late entrant result",
        ]
        await run.until(
            lambda: (
                _delta(before).get('wing_dream_finished_total{outcome="saved"}') == 2
            )
        )
        assert _delta(before) == {
            'wing_aside_started_total{purpose="dream"}': 3,
            'wing_aside_finished_total{purpose="dream",outcome="success"}': 3,
            "wing_dream_started_total": 3,
            'wing_dream_finished_total{outcome="timeout"}': 1,
            'wing_dream_finished_total{outcome="saved"}': 2,
            'wing_dream_notes_total{outcome="inserted"}': 2,
        }
    finally:
        gate.set()


async def test_completed_generation_seen_after_deadline_cannot_save(
    harness: Harness, monkeypatch
) -> None:
    monkeypatch.setattr(dream_module, "_GENERATION_TIMEOUT_SECONDS", 5)
    run = harness
    session = run.manager.create_session()
    await run.chat(session, 6)
    original = run.provider._generate

    async def generate(*args):
        run.clock_offset += 6
        async for chunk in original(*args):
            yield chunk

    monkeypatch.setattr(run.provider, "_generate", generate)
    run.provider.replies.append(notes("expired before storage"))
    await run.advance(271)
    await run.completed(1)
    assert any(
        isinstance(event, NoticeEvent) and "记忆整理超时" in event.message
        for event in run.events
    )
    assert not run.kernel.attempts


@pytest.mark.parametrize("provider_exits", [True, False])
async def test_gateway_shutdown_joins_timed_out_dream_cleanup(
    harness: Harness, monkeypatch, wing_warnings, provider_exits: bool
) -> None:
    run = harness
    session = run.manager.create_session()
    channel = session.agent._aside
    monkeypatch.setattr(dream_module, "_GENERATION_TIMEOUT_SECONDS", 5)
    monkeypatch.setattr(aside_module, "_CANCEL_WAIT_SECONDS", 10)
    run.provider.gate = asyncio.Event()
    run.provider.keep_running_on_cancel = True
    run.provider.replies.append(notes("discarded during shutdown"))
    ledger_calls: list[str] = []

    async def record_cache_call(_result, purpose, _probe):
        ledger_calls.append(purpose)
        return None

    monkeypatch.setattr(channel, "_record_cache_call", record_cache_call)
    await run.chat(session, 6)
    await run.advance(271)
    await run.until(lambda: bool(run.provider.dreams))
    await run.advance(6)
    await run.until(lambda: bool(channel._cancellations))
    assert session.agent.aside_running

    shutdown = asyncio.create_task(run.manager.stop_dreaming())
    try:
        await run.advance(0)
        assert not shutdown.done()
        if provider_exits:
            run.provider.gate.set()
        else:
            await run.advance(5.25)
        await asyncio.wait_for(shutdown, timeout=1)
        assert not channel._cancellations
        assert session.agent.aside_running is not provider_exits
        assert (
            any("provider still running" in warning for warning in wing_warnings)
            is not provider_exits
        )
    finally:
        run.provider.gate.set()
        await run.until(lambda: not session.agent.aside_running)
    assert not run.kernel.attempts
    assert not ledger_calls
