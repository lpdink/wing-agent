"""Dreams run through real Agents, the file store, aside and MemoryService."""

from __future__ import annotations

import asyncio
import json
from collections import deque
from collections.abc import AsyncIterator, Callable
from dataclasses import dataclass
from pathlib import Path
from typing import overload

import pytest
import pytest_asyncio

from wing.agent.dream import _notes
from wing.aside import AsideResult
from wing.config import Config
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
from wing.memory.types import Document, Hit, Lookup, Search
from wing.provider.base import ModelProvider, RequestOptions, StreamAccumulator
from wing.runtime import WingRuntime
from wing.schema import CachePart, LLMResponse, LLMUsage, Message, Tool, ToolUseBlock
from wing.schema.message import TextBlock
from wing.session import Session, SessionManager
from wing.store import FileSessionStore, MemorySessionStore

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
        self.documents: dict[str, Document] = {}
        self.attempts: list[Document] = []
        self.fail_summary: str | None = None
        self.save_gate: asyncio.Event | None = None

    async def save(self, document: Document) -> None:
        self.attempts.append(document)
        if self.save_gate is not None:
            try:
                await self.save_gate.wait()
            except asyncio.CancelledError:
                await self.save_gate.wait()
        if document.summary == self.fail_summary:
            raise RuntimeError("storage error")
        assert self.documents.setdefault(document.id, document) == document

    @overload
    async def query(self, request: Search) -> list[Hit]: ...
    @overload
    async def query(self, request: Lookup) -> Document | None: ...
    async def query(self, request: Search | Lookup) -> list[Hit] | Document | None:
        assert isinstance(request, Lookup)
        return self.documents.get(request.id)


class ScriptProvider(ModelProvider):
    def __init__(self, config: Config) -> None:
        super().__init__()
        self._config = config.get_provider("default")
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
            usage=LLMUsage(prompt_tokens=100, completion_tokens=10)
            if self.record_usage
            else LLMUsage(),
        )


@dataclass
class Harness:
    manager: SessionManager
    provider: ScriptProvider
    events: list[WingEvent]
    kernel: FakeKernel
    service: MemoryService
    clock_offset: float = 0

    async def until(self, predicate: Callable[[], bool]) -> None:
        async with asyncio.timeout(2):
            while not predicate():
                await asyncio.sleep(0)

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
                )
            )

    async def completed(self, count: int) -> None:
        await self.until(
            lambda: (
                sum(isinstance(event, AsideDoneEvent) for event in self.events) >= count
            )
        )
        await self.advance(0)


@pytest_asyncio.fixture
async def harness(
    tmp_path, monkeypatch, _isolate_config, install_provider
) -> AsyncIterator[Harness]:
    config: Config = _isolate_config
    config.memory.dream_idle_seconds = 270
    kernel = FakeKernel()
    service = MemoryService(kernel)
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
    harness: Harness, tmp_path: Path
) -> None:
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
    assert len({doc.id for doc in run.kernel.attempts}) == 3
    assert [doc.summary for doc in run.kernel.attempts] == ["first", "second", "third"]
    assert all(doc.message_uuid == frozen_uuid for doc in (first, second))
    assert first.workspace == str(tmp_path) and first.model_name == "gpt-4"
    assert third.workspace == str(tmp_path / "new") and third.model_name == "new-model"
    assert (await run.service.query(id=first.id)).items[0].summary == "first"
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


async def test_partial_save_and_full_batch_validation(harness: Harness) -> None:
    run = harness
    session = run.manager.create_session()
    run.kernel.fail_summary = "error"
    run.provider.replies.extend(
        (
            notes("saved", "error", "also saved"),
            '[{"summary":"good","content":"body"},{"summary":"bad","content":null}]',
        )
    )
    await run.chat(session, 6)
    await run.advance(271)
    await run.completed(1)
    assert [doc.summary for doc in run.kernel.documents.values()] == [
        "saved",
        "also saved",
    ]
    assert any(
        isinstance(event, NoticeEvent) and "已保存 2 条，1 条保存失败" in event.message
        for event in run.events
    )
    await run.chat(session, 6)
    await run.advance(271)
    await run.completed(2)
    assert _frozen_count(run.provider.dreams[1], 12)
    assert len(run.kernel.attempts) == 3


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
                ]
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
        LLMResponse(content_blocks=[ToolUseBlock(id="last", name="Unknown")])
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
        ("[]", None, ("Bash",)),
        ("```json\n[]\n```", None, ()),
        ('[{"summary":"x","summary":"y","content":"z"}]', None, ()),
        ('[{"summary":"x","content":"y","extra":0}]', None, ()),
        (notes("1", "2", "3", "4"), None, ()),
        (notes(" "), None, ()),
        (notes("x" * 241), None, ()),
        (notes("\x00"), None, ()),
        (notes("\ud800"), None, ()),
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
