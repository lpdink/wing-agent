from __future__ import annotations

import asyncio
import traceback
from dataclasses import replace
from datetime import datetime
from typing import overload
from unittest.mock import AsyncMock

import pytest

from _support import seed_messages
from wing.memory import service as memory_module
from wing.memory.service import MemoryService
from wing.memory.types import (
    Document,
    Hit,
    InvalidMemory,
    Lookup,
    MemoryBusy,
    MemoryConflict,
    MemoryNotFound,
    MemoryUnavailable,
    Origin,
    Search,
)
from wing.session import AgentTemplate, SessionManager
from wing.store import FileSessionStore


class InMemoryKernel:
    def __init__(self):
        self.documents: dict[str, Document] = {}
        self.requests: list[Search | Lookup] = []

    async def save(self, document: Document) -> None:
        if self.documents.setdefault(document.id, document) != document:
            raise MemoryConflict("private conflicting document")

    @overload
    async def query(self, request: Search) -> list[Hit]: ...

    @overload
    async def query(self, request: Lookup) -> Document | None: ...

    async def query(self, request: Search | Lookup) -> list[Hit] | Document | None:
        self.requests.append(request)
        if isinstance(request, Lookup):
            document = self.documents.get(request.id)
            return document if document and document.source in request.sources else None
        return [
            Hit(
                **document.receipt().model_dump(), summary=document.summary or "excerpt"
            )
            for document in self.documents.values()
            if document.source in request.sources and request.text in document.content
        ][: request.limit]


DREAM = Document(
    id="dream-id",
    source="dream",
    session_id="work-session",
    model_name="model-at-dream-time",
    workspace="/audit/dream",
    message_uuid="end-of-window",
    ts="2026-06-01T10:20:00",
    summary="recovery steps",
    content="recovery details",
)
TRACE = Document(
    id="trace-id",
    source="trace",
    session_id="archived-session",
    workspace="/audit/trace",
    message_uuid="log-position",
    content="recovery output",
)


@pytest.mark.asyncio
async def test_explicit_save_is_committed_with_original_text_and_origin():
    kernel = InMemoryKernel()
    service = MemoryService(kernel)
    summary = "查" * 240
    content = "  \n\t" + "📁" * 8188
    before = datetime.now()
    human = await service.save_explicit(summary=summary, content=content)
    origin = Origin(
        session_id="agent-session",
        model_name="model-at-call-time",
        workspace="/original",
    )
    agent = await service.save_explicit(summary=summary, content=content, origin=origin)
    assert human.id != agent.id
    assert set(kernel.documents) == {human.id, agent.id}
    assert human.source == "explicit" and agent.source == "explicit"
    assert human.session_id is None
    assert agent.session_id == origin.session_id
    assert agent.ts is not None
    assert before <= datetime.fromisoformat(agent.ts) <= datetime.now()
    assert kernel.documents[human.id].model_name is None
    assert kernel.documents[agent.id].model_name == "model-at-call-time"
    assert kernel.documents[agent.id].workspace == "/original"
    assert (
        "workspace" not in agent.model_dump() and "model_name" not in agent.model_dump()
    )
    assert (await service.query(id=agent.id)).model_dump(exclude_none=True) == {
        "items": [
            {
                **agent.model_dump(exclude_none=True),
                "summary": summary,
                "content": content,
            }
        ]
    }


@pytest.mark.parametrize(
    ("field", "value"),
    [
        ("summary", ""),
        ("summary", " \n　"),
        ("summary", "x\x00y"),
        ("summary", "\ud800"),
        ("summary", "📁" * 241),
        ("content", ""),
        ("content", "\r\n\t"),
        ("content", "x\x00y"),
        ("content", "\ud800"),
        ("content", "📁" * 8193),
    ],
)
@pytest.mark.asyncio
async def test_save_rejects_invalid_note_fields(field, value):
    kernel = AsyncMock(spec=InMemoryKernel)
    service = MemoryService(kernel)
    note = {"summary": "note", "content": "details", field: value}
    with pytest.raises(InvalidMemory, match=field):
        await service.save_explicit(summary=note["summary"], content=note["content"])
    kernel.save.assert_not_awaited()


@pytest.mark.parametrize(
    ("origin", "field"),
    [
        (Origin(session_id="", model_name="model"), "session_id"),
        (Origin(session_id="../session", model_name="model"), "session_id"),
        (Origin(session_id="s", model_name="\n"), "model_name"),
        (Origin(session_id="s", model_name="m\x00"), "model_name"),
        (Origin(session_id="s", model_name="m", workspace="\ud800"), "workspace"),
    ],
)
@pytest.mark.asyncio
async def test_save_rejects_invalid_explicit_origins(origin, field):
    kernel = AsyncMock(spec=InMemoryKernel)
    with pytest.raises(InvalidMemory, match=field):
        await MemoryService(kernel).save_explicit(
            summary="note", content="details", origin=origin
        )
    kernel.save.assert_not_awaited()


@pytest.mark.parametrize(
    ("document", "field"),
    [
        (replace(DREAM, id="m" * 129), "id"),
        (
            replace(DREAM, session_id=None, model_name=None, workspace=None),
            "session_id",
        ),
        (replace(DREAM, model_name=None), "model_name"),
        (replace(DREAM, message_uuid=None), "message_uuid"),
        (replace(DREAM, ts=None), "ts"),
        (replace(DREAM, ts="not a time"), "ts"),
        (replace(TRACE, ts="2026-06-01"), "ts"),
        (replace(TRACE, session_id=None), "session_id"),
        (
            Document(
                id="e",
                source="explicit",
                ts=DREAM.ts,
                content="note",
                summary="s",
                workspace="/w",
            ),
            "session_id",
        ),
        (replace(DREAM, message_uuid="\x00"), "message_uuid"),
        (replace(TRACE, summary="unexpected"), "summary"),
        (replace(TRACE, content="\n"), "content"),
    ],
)
@pytest.mark.asyncio
async def test_save_rejects_invalid_internal_documents(document, field):
    kernel = AsyncMock(spec=InMemoryKernel)
    with pytest.raises(InvalidMemory, match=field):
        await MemoryService(kernel, index_history=True).save(document)
    kernel.save.assert_not_awaited()


@pytest.mark.asyncio
async def test_internal_replay_and_trace_visibility_across_service_instances():
    kernel = InMemoryKernel()
    enabled = MemoryService(kernel, index_history=True)
    first = await enabled.save(DREAM)
    assert await enabled.save(DREAM) == first
    assert await enabled.save(TRACE) == TRACE.receipt()
    assert kernel.documents == {DREAM.id: DREAM, TRACE.id: TRACE}

    search = await enabled.query(text="recovery")
    assert kernel.requests[-1] == Search(
        "recovery", 5, frozenset({"explicit", "dream", "trace"})
    )
    assert search.model_dump(exclude_none=True) == {
        "items": [
            {**first.model_dump(exclude_none=True), "summary": "recovery steps"},
            {**TRACE.receipt().model_dump(exclude_none=True), "summary": "excerpt"},
        ],
        "warnings": ["轨迹索引尚未追平"],
    }
    assert (await enabled.query(id=DREAM.id)).warnings is None
    assert (await enabled.query(id=TRACE.id)).warnings == search.warnings
    reported = ["轨迹索引暂时不可用"]
    enabled.trace_warnings = reported
    reported.clear()
    assert (await enabled.query(text="recovery")).warnings == ["轨迹索引暂时不可用"]
    enabled.trace_warnings = []
    assert search.warnings == ["轨迹索引尚未追平"]
    detail = await enabled.query(id=TRACE.id, limit=10)
    assert kernel.requests[-1] == Lookup(
        TRACE.id, frozenset({"explicit", "dream", "trace"})
    )
    assert detail.model_dump(exclude_none=True) == {
        "items": [
            {
                **TRACE.receipt().model_dump(exclude_none=True),
                "content": "recovery output",
            }
        ]
    }

    disabled = MemoryService(kernel)
    assert (await disabled.query(text="recovery", limit=1)).items == search.items[:1]
    assert kernel.requests[-1] == Search(
        "recovery", 1, frozenset({"explicit", "dream"})
    )
    assert (await disabled.query(id=DREAM.id)).model_dump(exclude_none=True) == {
        "items": [
            {
                **first.model_dump(exclude_none=True),
                "summary": "recovery steps",
                "content": "recovery details",
            }
        ]
    }
    for id in (TRACE.id, "unknown-id"):
        with pytest.raises(MemoryNotFound, match=r"^Memory not found\.$"):
            await disabled.query(id=id)
        assert kernel.requests[-1] == Lookup(id, frozenset({"explicit", "dream"}))
    with pytest.raises(InvalidMemory, match="source disabled"):
        await disabled.save(TRACE)
    assert (await disabled.query(text="no hits")).model_dump(exclude_none=True) == {
        "items": []
    }


@pytest.mark.parametrize(
    ("query", "field"),
    [
        ({}, "either text or id"),
        ({"text": "x", "id": "x"}, "either text or id"),
        ({"text": "\t"}, "text"),
        ({"text": "a\x00"}, "text"),
        ({"text": "\ud800"}, "text"),
        ({"text": "查" * 513}, "text"),
        ({"text": "abc", "limit": 0}, "limit"),
        ({"text": "abc", "limit": 11}, "limit"),
        ({"text": "abc", "limit": True}, "limit"),
        ({"id": ""}, "id"),
        ({"id": "abc\x00"}, "id"),
        ({"id": "查" * 129}, "id"),
    ],
)
@pytest.mark.asyncio
async def test_query_rejects_invalid_input_without_calling_kernel(query, field):
    kernel = AsyncMock(spec=InMemoryKernel)
    with pytest.raises(InvalidMemory, match=field):
        await MemoryService(kernel).query(**query)
    kernel.query.assert_not_awaited()


@pytest.mark.asyncio
async def test_query_accepts_maximum_code_points_and_opaque_ids():
    kernel = InMemoryKernel()
    service = MemoryService(kernel)
    text = "查" * 512
    opaque_id = "路径/" + "📁" * 125
    await service.save(replace(DREAM, id=opaque_id, content=text))
    assert (await service.query(text=text)).items[0].id == opaque_id
    assert (await service.query(id=opaque_id)).items[0].id == opaque_id


HIT = Hit(id="shown", source="explicit", summary="excerpt", ts=DREAM.ts)


@pytest.mark.parametrize(
    "result",
    [
        None,
        [DREAM],
        [Hit(id="private", source="trace", session_id="s", summary="hidden")],
        [HIT.model_copy(update={"ts": "not a time"})],
        [Hit(id="malformed", source="explicit", session_id="../s", summary="text")],
        [Hit(id="malformed", source="explicit", summary="\ud800")],
        [Hit(id="malformed", source="explicit", summary="x" * 241)],
        [Hit.model_construct(id="malformed", source=[])],
        [HIT, HIT],
        [HIT, replace(DREAM, id="other")],
    ],
)
@pytest.mark.asyncio
async def test_malformed_search_results_fail_instead_of_returning_partial_hits(result):
    kernel = AsyncMock(spec=InMemoryKernel)
    kernel.query.return_value = result
    with pytest.raises(MemoryUnavailable, match="search result"):
        await MemoryService(kernel).query(text="query", limit=2)


@pytest.mark.asyncio
async def test_trace_hits_require_a_session_even_when_history_is_enabled():
    kernel = AsyncMock(spec=InMemoryKernel)
    kernel.query.return_value = [
        Hit(id="unattributed", source="trace", summary="excerpt")
    ]
    with pytest.raises(MemoryUnavailable, match="search result"):
        await MemoryService(kernel, index_history=True).query(text="query")


@pytest.mark.asyncio
async def test_search_results_must_respect_requested_limit():
    kernel = AsyncMock(spec=InMemoryKernel)
    kernel.query.return_value = [
        HIT,
        Hit(id="extra", source="explicit", summary="extra", ts=DREAM.ts),
    ]
    with pytest.raises(MemoryUnavailable, match="search result"):
        await MemoryService(kernel).query(text="query", limit=1)


@pytest.mark.parametrize(
    "result",
    [
        HIT,
        replace(DREAM, id="wrong-id"),
        replace(TRACE, id="wrong-trace-id"),
        replace(DREAM, content="x\x00"),
        replace(DREAM, ts="not a time"),
        replace(DREAM, model_name=None),
        replace(DREAM, message_uuid=None),
    ],
)
@pytest.mark.asyncio
async def test_malformed_lookup_results_are_unavailable(result):
    kernel = AsyncMock(spec=InMemoryKernel)
    kernel.query.return_value = result
    with pytest.raises(MemoryUnavailable, match="lookup result"):
        await MemoryService(kernel).query(id=DREAM.id)


@pytest.mark.asyncio
async def test_lookup_does_not_expose_trace_from_nonconforming_kernel():
    kernel = AsyncMock(spec=InMemoryKernel)
    kernel.query.return_value = TRACE
    with pytest.raises(MemoryNotFound, match=r"^Memory not found\.$"):
        await MemoryService(kernel).query(id=TRACE.id)


@pytest.mark.asyncio
async def test_save_rejects_bad_kernel_commit_signal():
    kernel = AsyncMock(spec=InMemoryKernel)
    kernel.save.return_value = False
    with pytest.raises(MemoryUnavailable, match="save result"):
        await MemoryService(kernel).save(DREAM)


@pytest.mark.parametrize("error", [OSError, MemoryUnavailable, MemoryConflict])
@pytest.mark.asyncio
async def test_kernel_failures_hide_private_details(error, caplog):
    kernel = AsyncMock(spec=InMemoryKernel)
    kernel.save.side_effect = kernel.query.side_effect = error("private-sample-text")
    service = MemoryService(kernel)
    for operation, call in (
        ("save", lambda: service.save(DREAM)),
        ("search", lambda: service.query(text="query")),
        ("lookup", lambda: service.query(id=DREAM.id)),
    ):
        with pytest.raises(MemoryUnavailable) as exc:
            await call()
        expected = (
            MemoryConflict
            if error is MemoryConflict and operation == "save"
            else MemoryUnavailable
        )
        assert type(exc.value) is expected
        assert "private-sample-text" not in str(exc.value)
        assert exc.value.__suppress_context__
    assert "private-sample-text" not in caplog.text
    assert "Memory" in caplog.text


@pytest.mark.asyncio
async def test_kernel_search_reports_unusable_terms_without_diagnostics(caplog):
    async def reject(_request):
        raise InvalidMemory("private adapter error") from ValueError("private cause")

    kernel = AsyncMock(spec=InMemoryKernel)
    kernel.query.side_effect = reject
    with pytest.raises(InvalidMemory, match="specific search term") as exc:
        await MemoryService(kernel).query(text="查")
    assert "private" not in "".join(traceback.format_exception(exc.value))
    assert "private" not in caplog.text


@pytest.mark.parametrize("operation", ["save", "text", "id"])
@pytest.mark.asyncio
async def test_kernel_deadlines_cancel_pending_calls(operation, monkeypatch):
    monkeypatch.setattr(memory_module, "_SAVE_TIMEOUT", 0)
    monkeypatch.setattr(memory_module, "_QUERY_TIMEOUT", 0)
    cancelled = asyncio.Event()

    async def slow(_request):
        try:
            await asyncio.Future()
        finally:
            cancelled.set()

    kernel = AsyncMock(spec=InMemoryKernel)
    kernel.save.side_effect = kernel.query.side_effect = slow
    service = MemoryService(kernel)
    hint = "searching before saving again" if operation == "save" else "timed out"
    with pytest.raises(TimeoutError, match=hint):
        if operation == "save":
            await service.save(DREAM)
        elif operation == "text":
            await service.query(text="request")
        else:
            await service.query(id="request")
    await asyncio.wait_for(cancelled.wait(), timeout=1)


@pytest.mark.parametrize("saving", [True, False])
@pytest.mark.parametrize("failure_after_cancel", [OSError, MemoryBusy, None])
@pytest.mark.asyncio
async def test_deadline_does_not_wait_for_cancellation_cleanup(
    saving, failure_after_cancel, monkeypatch
):
    monkeypatch.setattr(memory_module, "_SAVE_TIMEOUT", 0)
    monkeypatch.setattr(memory_module, "_QUERY_TIMEOUT", 0)
    cleanup_started = asyncio.Event()
    cleanup_allowed = asyncio.Event()
    cleaned = asyncio.Event()

    async def slow(_request):
        try:
            await asyncio.Future()
        except asyncio.CancelledError:
            cleanup_started.set()
            await cleanup_allowed.wait()
            cleaned.set()
            if failure_after_cancel is not None:
                raise failure_after_cancel("late adapter failure")
            return None if saving else []

    kernel = AsyncMock(spec=InMemoryKernel)
    kernel.save.side_effect = kernel.query.side_effect = slow
    service = MemoryService(kernel)
    try:
        call = service.save(DREAM) if saving else service.query(text="query")
        with pytest.raises(TimeoutError, match="timed out"):
            await asyncio.wait_for(call, timeout=1)
        await asyncio.wait_for(cleanup_started.wait(), timeout=1)
        assert not cleaned.is_set()
    finally:
        cleanup_allowed.set()
    await asyncio.wait_for(cleaned.wait(), timeout=1)
    await asyncio.sleep(0)
    assert not service._kernel_tasks


@pytest.mark.asyncio
async def test_caller_cancellation_propagates():
    started = asyncio.Event()

    async def slow(_request):
        started.set()
        await asyncio.Future()

    kernel = AsyncMock(spec=InMemoryKernel)
    kernel.save.side_effect = slow
    task = asyncio.create_task(MemoryService(kernel).save(DREAM))
    await started.wait()
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task


@pytest.mark.asyncio
async def test_session_lifecycle_keeps_same_injected_memory_service(tmp_path):
    store = FileSessionStore(tmp_path / "sessions")
    memory = MemoryService(InMemoryKernel())
    manager = SessionManager({"file": store}, memory=memory)
    session = manager.create_session(session_id="　")
    assert session.agent.memory is memory
    receipt = await memory.save_explicit(
        summary="note",
        content="details",
        origin=Origin(session_id=session.session_id, model_name="synthetic"),
    )
    assert receipt.session_id == "　"
    assert (await memory.query(text="details")).items[
        0
    ].session_id == session.session_id

    old_agent = session.agent
    await session.switch_template(
        AgentTemplate(name="coder", model=old_agent.model, provider_name="default")
    )
    assert session.agent is not old_agent
    assert session.agent.memory is memory
    seed_messages(session, "test message", "test reply")
    forked = manager.fork_session(session.session_id, "current")
    assert forked is not None
    child, _ = forked
    assert child.agent.memory is memory

    restarted = SessionManager({"file": store}, memory=memory)
    resumed = restarted.resume_session(session.session_id)
    assert resumed.agent.memory is memory
    await child.aclose()
    await session.aclose()
    await resumed.aclose()
