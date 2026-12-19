from __future__ import annotations

import asyncio
import time
import traceback
from dataclasses import replace
from datetime import UTC, datetime
from typing import Any
from unittest.mock import AsyncMock

import pytest

from _support import seed_messages
from wing.memory import service as memory_module
from wing.memory.service import MemoryService
from wing.memory.types import (
    SQLITE_MAX_INTEGER,
    Browse,
    BrowseOptions,
    Detail,
    Document,
    DreamNote,
    ExplicitNote,
    Filters,
    Hit,
    InvalidMemory,
    MemoryBusy,
    MemoryConflict,
    MemoryKernel,
    MemoryNotFound,
    MemorySchemaError,
    MemoryTraceReadOnly,
    MemoryUnavailable,
    MemoryWriteUnconfirmed,
    Origin,
    PageWindow,
    Patch,
    Receipt,
    TraceIndexResult,
    TraceSegment,
    TraceState,
    timestamp_us,
)
from wing.session import AgentTemplate, SessionManager
from wing.store import FileSessionStore
from wing.telemetry import registry

TS = "2026-06-01T10:20:00.123456+00:00"
DREAM = Document(
    id=2,
    source="dream",
    session_id="work-session",
    model_name="model-at-dream-time",
    workspace="/audit/dream",
    message_uuid="end-of-window",
    ts=TS,
    summary="recovery steps",
    content="recovery details",
)
SEGMENT = TraceSegment(
    history_root="/audit/history",
    session_id="archived-session",
    workspace="/audit/trace",
    message_uuid="log-position",
    segment=1,
    ts="damaged timestamp",
    content="recovery output",
)
TRACE = Document(
    id=3,
    source="trace",
    history_root=SEGMENT.history_root,
    segment=SEGMENT.segment,
    session_id=SEGMENT.session_id,
    workspace=SEGMENT.workspace,
    message_uuid=SEGMENT.message_uuid,
    ts=SEGMENT.ts,
    content=SEGMENT.content,
)
HIT = Hit(id=1, source="explicit", summary="excerpt", ts=TS)
DREAM_HIT = Hit(**DREAM.receipt().model_dump(), summary="recovery steps")
TRACE_HIT = Hit(**TRACE.receipt().model_dump(), summary="recovery output")


class InMemoryKernel:
    def __init__(self) -> None:
        self.documents: dict[int, Document] = {}
        self.next_id = 1

    async def create(self, note: ExplicitNote | DreamNote) -> Document:
        document = Document(
            id=self.next_id,
            source=note.source,
            summary=note.summary,
            content=note.content,
            ts=note.ts,
            session_id=note.session_id,
            model_name=note.model_name,
            workspace=note.workspace,
            message_uuid=note.message_uuid,
        )
        self.documents[document.id] = document
        self.next_id += 1
        return document

    async def browse(self, request: Browse) -> tuple[list[Hit], bool]:
        hits = [
            Hit(**doc.receipt().model_dump(), summary=doc.summary or doc.content)
            for doc in self.documents.values()
            if doc.source in request.filters.sources
            and (request.text is None or request.text in doc.content)
        ]
        end = request.page.offset + request.page.limit
        return hits[request.page.offset : end], len(hits) > end

    async def get(self, id: int) -> Document | None:
        return self.documents.get(id)

    async def update(self, id: int, patch: Patch) -> Document | None:
        doc = self.documents.get(id)
        if doc is None:
            return None
        if doc.source == "trace":
            raise MemoryTraceReadOnly
        updated = replace(
            doc,
            summary=patch.summary or doc.summary,
            content=patch.content or doc.content,
        )
        if updated != doc:
            updated = replace(updated, updated_at=datetime.now(UTC).isoformat())
            self.documents[id] = updated
        return updated

    async def delete(self, id: int) -> bool:
        doc = self.documents.get(id)
        if doc is None:
            return False
        if doc.source == "trace":
            raise MemoryTraceReadOnly
        del self.documents[id]
        return True

    async def trace_state(self) -> TraceState:
        return TraceState(
            any(doc.source == "trace" for doc in self.documents.values()), False
        )

    async def index_trace(self, segment: TraceSegment) -> TraceIndexResult:
        raise NotImplementedError


@pytest.fixture
def kernel():
    adapter = AsyncMock(spec=MemoryKernel)
    adapter.browse.return_value = ([], False)
    adapter.get.return_value = None
    adapter.trace_state.return_value = TraceState(False, False)
    return adapter


def test_normalize_aware_timestamps_to_exact_microseconds():
    assert timestamp_us("1970-01-01T08:00:00.000001+08:00") == 1
    assert timestamp_us("1969-12-31T23:59:59.999999Z") == -1
    assert timestamp_us("2026-06-01T08:00:00-04:00") == timestamp_us(
        "2026-06-01T12:00:00Z"
    )
    for value in ("2026-06-01", "2026-06-01T00:00:00", "invalid", None):
        with pytest.raises(InvalidMemory, match="ISO timestamp"):
            timestamp_us(value)
    assert timestamp_us("invalid", historical=True) is None
    assert timestamp_us(None, historical=True) is None


@pytest.mark.parametrize("offset", ["+00:60", "+2360", "-24:00", "+00:00:00.5"])
def test_timestamp_rejects_invalid_or_subminute_offsets(offset):
    with pytest.raises(InvalidMemory, match="UTC offset"):
        timestamp_us(f"2026-06-01T00:00:00{offset}")


def test_local_history_time_uses_first_dst_fold(monkeypatch):
    try:
        with monkeypatch.context() as local:
            local.setenv("TZ", "EST5EDT,M3.2.0,M11.1.0")
            time.tzset()
            assert timestamp_us(
                "2026-11-01T01:30:00.000007", historical=True
            ) == timestamp_us("2026-11-01T05:30:00.000007Z")
    finally:
        time.tzset()


@pytest.mark.asyncio
async def test_note_creation_and_partial_edits_preserve_original_origin():
    kernel = InMemoryKernel()
    service = MemoryService(kernel)
    summary = "查" * 240
    content = "  \n\t" + "📁" * 8188
    origin = Origin(
        session_id="agent-session",
        model_name="model-at-call-time",
        workspace="/Original",
    )
    before = datetime.now(UTC)
    human = await service.create(summary=summary, content=content)
    agent = await service.write(
        action="create", summary=summary, content=content, origin=origin
    )
    assert isinstance(agent, Receipt)
    assert agent.id > human.id
    assert agent.model_dump(exclude_none=True) == {
        "id": agent.id,
        "source": "explicit",
        "ts": agent.ts,
        "session_id": "agent-session",
        "model_name": "model-at-call-time",
        "workspace": "/Original",
    }
    assert agent.ts is not None
    assert before <= datetime.fromisoformat(agent.ts) <= datetime.now(UTC)
    assert human.model_dump(exclude_none=True) == {
        "id": human.id,
        "source": "explicit",
        "ts": human.ts,
    }
    assert (await service.get(agent.id)).content == content
    assert await service.update(agent.id, content=content) == agent
    changed = await service.write(
        action="update", id=agent.id, content="corrected text"
    )
    assert isinstance(changed, Receipt)
    assert changed.updated_at is not None
    assert changed.model_copy(update={"updated_at": None}) == agent
    detail = await service.query(id=agent.id)
    assert isinstance(detail, Detail)
    assert detail.summary == summary
    assert detail.content == "corrected text"
    assert await service.write(action="delete", id=agent.id) == agent.id
    for call in (
        service.get(agent.id),
        service.update(agent.id, content="new"),
        service.delete(agent.id),
    ):
        with pytest.raises(MemoryNotFound):
            await call


@pytest.mark.asyncio
async def test_dream_update_retains_dream_source_and_provenance():
    service = MemoryService(InMemoryKernel())
    origin = DreamNote(
        summary="Old",
        content="Keep text",
        ts=TS,
        session_id="s",
        model_name="m",
        workspace="/W",
        message_uuid="end-of-window",
    )
    first = await service.create_dream(origin)
    second = await service.create_dream(origin)
    assert second.id != first.id
    revised = await service.update(first.id, summary="New")
    assert revised.updated_at is not None
    assert revised.model_copy(update={"updated_at": None}) == first
    detail = await service.get(first.id)
    assert (detail.source, detail.summary, detail.content, detail.message_uuid) == (
        "dream",
        "New",
        "Keep text",
        "end-of-window",
    )
    assert await service.delete(first.id) == first.id


@pytest.mark.parametrize("field", ["summary", "content"])
@pytest.mark.parametrize(
    "invalid", [None, "", " \n　", "x\x00y", "\ud800", "📁" * 8193]
)
@pytest.mark.asyncio
async def test_note_and_patch_validation_precede_kernel_calls(kernel, field, invalid):
    note = {"summary": "note", "content": "details", field: invalid}
    with pytest.raises(InvalidMemory, match=field):
        await MemoryService(kernel).create(
            summary=note["summary"], content=note["content"]
        )
    with pytest.raises(InvalidMemory, match=field):
        await MemoryService(kernel).update(12, **{field: invalid})
    kernel.create.assert_not_awaited()
    kernel.update.assert_not_awaited()


@pytest.mark.parametrize(
    ("origin", "field"),
    [
        (Origin(session_id="", model_name="model"), "session_id"),
        (Origin(session_id="../session", model_name="model"), "session_id"),
        (Origin(session_id="s", model_name="\n"), "model_name"),
        (Origin(session_id="s", model_name="m", workspace="\ud800"), "workspace"),
    ],
)
@pytest.mark.asyncio
async def test_origin_validation(kernel, origin, field):
    with pytest.raises(InvalidMemory, match=field):
        await MemoryService(kernel).create(
            summary="note", content="details", origin=origin
        )
    kernel.create.assert_not_awaited()


@pytest.mark.parametrize(
    ("args", "field"),
    [
        ({"id": 1, "text": "x"}, "without any other arguments"),
        ({"id": 1, "limit": 5}, "without any other arguments"),
        ({"id": 1, "sources": None}, "without any other arguments"),
        ({"text": None}, "text"),
        ({"text": "\t"}, "text"),
        ({"text": "a\x00"}, "text"),
        ({"text": "\ud800"}, "text"),
        ({"text": "查" * 513}, "text"),
        ({"limit": 0}, "1 to 100"),
        ({"limit": 101}, "1 to 100"),
        ({"limit": True}, "limit"),
        ({"limit": 5.0}, "limit"),
        ({"offset": -1}, "offset"),
        ({"offset": SQLITE_MAX_INTEGER + 1}, "offset"),
        ({"offset": False}, "offset"),
        ({"sources": []}, "sources"),
        ({"sources": [["dream"]]}, "sources"),
        ({"sources": "trace"}, "sources"),
        ({"sources": ["wrong"]}, "sources"),
        ({"session_id": "../s"}, "session_id"),
        ({"workspace": "a\x00b"}, "workspace"),
        ({"since": "2026-06-01T00:00:00"}, "since"),
        ({"until": "2026-06-01"}, "until"),
        (
            {"since": "2026-06-01T00:00:00Z", "until": "2026-06-01T08:00:00+08:00"},
            "earlier",
        ),
    ],
)
@pytest.mark.asyncio
async def test_query_validation_precedes_kernel_calls(kernel, args, field):
    with pytest.raises(InvalidMemory, match=field):
        await MemoryService(kernel).query(**args)
    kernel.get.assert_not_awaited()
    kernel.browse.assert_not_awaited()


@pytest.mark.parametrize("id", [True, "1", 0, -1, None, SQLITE_MAX_INTEGER + 1])
@pytest.mark.asyncio
async def test_all_id_operations_require_sqlite_positive_integers(kernel, id):
    service = MemoryService(kernel)
    for call in (
        service.query(id=id),
        service.get(id),
        service.update(id, summary="new"),
        service.delete(id),
    ):
        with pytest.raises(InvalidMemory, match="id must be a positive integer"):
            await call
    kernel.get.assert_not_awaited()
    kernel.update.assert_not_awaited()
    kernel.delete.assert_not_awaited()


@pytest.mark.parametrize(
    "args",
    [
        {"action": "unknown"},
        {"action": "create", "summary": "s"},
        {"action": "create", "summary": "s", "content": "c", "id": 1},
        {"action": "update", "content": "c"},
        {"action": "update", "id": 1},
        {"action": "update", "id": 1, "content": None},
        {"action": "update", "id": 1, "summary": "s", "origin": None},
        {"action": "delete", "id": 1, "summary": None},
        {"action": "delete"},
    ],
)
@pytest.mark.asyncio
async def test_write_rejects_incompatible_fields(kernel, args):
    with pytest.raises(InvalidMemory):
        await MemoryService(kernel).write(**args)
    kernel.create.assert_not_awaited()
    kernel.update.assert_not_awaited()
    kernel.delete.assert_not_awaited()


@pytest.mark.asyncio
async def test_unknown_arguments_cannot_drop_filters_or_produce_empty_writes(kernel):
    service = MemoryService(kernel)
    bad_filter: Any = {"workpace": "/Expected"}
    bad_patch: Any = {"contnet": "corrected"}
    bad_create: Any = {"summary": "s", "content": "c", "source": "trace"}
    for field, call in (
        ("workpace", service.query(**bad_filter)),
        ("contnet", service.update(1, **bad_patch)),
        ("source", service.write(action="create", **bad_create)),
    ):
        with pytest.raises(InvalidMemory, match=f"Unknown memory argument: {field}"):
            await call
    kernel.browse.assert_not_awaited()
    kernel.create.assert_not_awaited()
    kernel.update.assert_not_awaited()


@pytest.mark.asyncio
async def test_service_rejects_hits_that_violate_exact_metadata_filters(kernel):
    kernel.browse.return_value = ([DREAM_HIT], False)
    service = MemoryService(kernel)
    with pytest.raises(MemoryUnavailable, match="browse result"):
        await service.browse(workspace="/AUDIT/DREAM")
    with pytest.raises(MemoryUnavailable, match="browse result"):
        await service.browse(session_id="other-session")
    assert (await service.browse(workspace="/audit/dream")).items == [DREAM_HIT]


@pytest.mark.asyncio
async def test_browse_compiles_one_plan_for_list_and_search(kernel):
    service = MemoryService(kernel)
    assert (await service.query()).model_dump(exclude_none=True) == {"items": []}
    kernel.browse.assert_awaited_once_with(Browse())
    options: BrowseOptions = dict(
        sources=["dream", "explicit", "dream"],
        session_id="archived-session",
        workspace="/Work/Wing",
        model_name="Model",
        message_uuid="origin-message",
        since="2026-05-01T00:00:00+08:00",
        until="2026-05-02T00:00:00Z",
        limit=100,
        offset=SQLITE_MAX_INTEGER,
    )
    expected = Browse(
        filters=Filters(
            sources=frozenset({"dream", "explicit"}),
            session_id="archived-session",
            workspace="/Work/Wing",
            model_name="Model",
            message_uuid="origin-message",
            since_us=timestamp_us(options["since"]),
            until_us=timestamp_us(options["until"]),
        ),
        page=PageWindow(limit=100, offset=SQLITE_MAX_INTEGER),
    )
    assert (await service.browse(**options)).items == []
    kernel.browse.assert_awaited_with(expected)
    options["text"] = "CRC"
    await service.browse(**options)
    kernel.browse.assert_awaited_with(replace(expected, text="CRC"))
    kernel.trace_state.assert_awaited_once()


@pytest.mark.asyncio
async def test_pagination_reports_next_offset_only_when_kernel_has_lookahead(kernel):
    service = MemoryService(kernel)
    kernel.browse.side_effect = [([HIT], True), ([DREAM_HIT], False), ([], False)]
    assert (await service.browse(limit=1, offset=2)).model_dump(exclude_none=True) == {
        "items": [HIT.model_dump(exclude_none=True)],
        "next_offset": 3,
    }
    assert (await service.browse(text="archive", limit=1, offset=3)).next_offset is None
    assert (await service.browse(limit=1, offset=4)).model_dump(exclude_none=True) == {
        "items": []
    }


@pytest.mark.asyncio
async def test_trace_collection_state_and_warning_scope(kernel):
    kernel.get.side_effect = {DREAM.id: DREAM, TRACE.id: TRACE}.get
    enabled = MemoryService(kernel, index_history=True)
    assert (await enabled.browse()).warnings == ["轨迹索引尚未追平"]
    kernel.trace_state.assert_awaited_once()
    kernel.trace_state.reset_mock()
    assert (await enabled.get(DREAM.id)).warnings is None
    assert (await enabled.browse(sources=["explicit", "dream"])).warnings is None
    assert (await enabled.browse(text="recovery", sources=["dream"])).warnings is None
    kernel.trace_state.assert_not_awaited()
    kernel.trace_state.return_value = TraceState(True, True)
    published = ["轨迹索引暂时不可用"]
    enabled.trace_warnings = published
    published.clear()
    snapshot = await enabled.get(TRACE.id)
    assert snapshot.model_dump(exclude_none=True) == {
        **TRACE.receipt().model_dump(exclude_none=True),
        "content": TRACE.content,
        "segment": 1,
        "warnings": ["轨迹索引暂时不可用", memory_module._TRACE_PAUSED],
    }
    enabled.trace_warnings.clear()
    assert (await enabled.browse(sources=["trace"])).warnings == snapshot.warnings
    enabled.trace_warnings = []
    kernel.trace_state.return_value = TraceState(True, False)
    assert (await enabled.get(TRACE.id)).warnings is None

    disabled = MemoryService(kernel)
    kernel.trace_state.return_value = TraceState(False, False)
    assert (await disabled.browse()).warnings is None
    kernel.trace_state.return_value = TraceState(True, False)
    warnings = (await disabled.get(TRACE.id)).warnings
    assert warnings and "已关闭" in warnings[0]
    assert (await disabled.get(DREAM.id)).warnings is None
    kernel.trace_state.return_value = TraceState(True, True)
    assert (await disabled.browse(sources=["trace"])).items == []
    warnings = (await disabled.browse()).warnings
    assert (
        warnings
        and len(warnings) == 2
        and "已关闭" in warnings[0]
        and "已失效" in warnings[1]
    )
    assert (await disabled.browse(sources=["explicit"])).warnings is None
    with pytest.raises(MemoryNotFound) as missing:
        await disabled.get(400)
    assert str(missing.value) == f"Memory not found. {memory_module._TRACE_PAUSED}"


@pytest.mark.parametrize("options", [{}, {"text": "recovery", "sources": ["trace"]}])
@pytest.mark.asyncio
async def test_paused_trace_warning_survives_changing_history_roots(kernel, options):
    kernel.trace_state.return_value = TraceState(
        has_trace=True, has_paused_sources=True
    )
    root_a = MemoryService(kernel, index_history=True)
    source_warning = "当前历史根的轨迹索引已暂停 1 个历史来源（root-a-session），请恢复原日志前缀或重建轨迹索引"
    root_a.trace_warnings = [source_warning]
    page = await root_a.browse(**options)
    assert page.items == []
    assert page.warnings == [source_warning, memory_module._TRACE_PAUSED]

    root_b = MemoryService(kernel, index_history=True)
    root_b.trace_warnings = []
    page = await root_b.browse(**options)
    assert page.items == []
    assert page.warnings == [memory_module._TRACE_PAUSED]
    assert kernel.trace_state.await_count == 2


@pytest.mark.parametrize("index_history", [True, False])
@pytest.mark.parametrize(
    "diagnostic",
    [MemorySchemaError("private"), TimeoutError(), "false"],
)
@pytest.mark.asyncio
async def test_trace_diagnostic_failure_preserves_results_and_warns(
    kernel, diagnostic, index_history
):
    kernel.browse.return_value = ([HIT], False)
    kernel.get.return_value = TRACE
    if isinstance(diagnostic, Exception):
        kernel.trace_state.side_effect = diagnostic
    else:
        invalid_flags: Any = (diagnostic, diagnostic)
        kernel.trace_state.return_value = TraceState(*invalid_flags)
    service = MemoryService(kernel, index_history=index_history)
    published = service.trace_warnings
    page = await service.browse()
    assert page.items == [HIT]
    assert page.warnings == [*published, "轨迹索引状态暂不可用。"]
    detail = await service.get(TRACE.id)
    assert detail.content == TRACE.content
    if index_history:
        assert detail.warnings == page.warnings
    else:
        assert detail.warnings and "已关闭" in detail.warnings[0]
        assert detail.warnings[1:] == page.warnings


@pytest.mark.parametrize("index_history", [True, False])
@pytest.mark.asyncio
async def test_trace_diagnostic_skips_when_read_budget_is_exhausted(
    kernel, monkeypatch, index_history
):
    monkeypatch.setattr(memory_module, "_READ_TIMEOUT", 0)
    kernel.browse.return_value = ([HIT], False)
    kernel.get.return_value = TRACE
    service = MemoryService(kernel, index_history=index_history)
    page = await service.browse()
    assert page.items == [HIT]
    assert page.warnings == (service.trace_warnings or None)
    detail = await service.get(TRACE.id)
    assert detail.warnings is not None
    assert memory_module._TRACE_STATUS_UNAVAILABLE not in detail.warnings
    kernel.trace_state.assert_not_awaited()


@pytest.mark.asyncio
async def test_trace_insert_replay_and_unified_read_only_error(kernel):
    enabled = MemoryService(kernel, index_history=True)
    disabled = MemoryService(kernel)
    with pytest.raises(InvalidMemory, match="disabled"):
        await disabled.index_trace(SEGMENT)
    with pytest.raises(InvalidMemory, match="segment"):
        await enabled.index_trace(replace(SEGMENT, segment=True))
    kernel.index_trace.assert_not_awaited()
    kernel.index_trace.side_effect = [
        TraceIndexResult(3, True),
        TraceIndexResult(3, False),
        MemoryConflict("private"),
    ]
    assert await enabled.index_trace(SEGMENT) == TraceIndexResult(3, True)
    assert await enabled.index_trace(SEGMENT) == TraceIndexResult(3, False)
    with pytest.raises(MemoryConflict, match="^Trace coordinates conflict"):
        await enabled.index_trace(SEGMENT)
    kernel.index_trace.assert_awaited_with(SEGMENT)
    kernel.update.side_effect = kernel.delete.side_effect = MemoryTraceReadOnly(
        "private"
    )
    for call in (enabled.update(3, content="changed"), disabled.delete(3)):
        with pytest.raises(
            MemoryTraceReadOnly, match="read-only.*Create a note"
        ) as exc:
            await call
        assert "private" not in str(exc.value)


def _samples(metric):
    return {
        source: next(
            (
                float(row.rsplit(" ", 1)[1])
                for row in registry.render().splitlines()
                if row.startswith(f'{metric}{{source="{source}"}} ')
            ),
            0,
        )
        for source in ("explicit", "dream", "trace")
    }


@pytest.mark.asyncio
async def test_metrics_count_only_delivered_hits_and_successful_expansions(kernel):
    service = MemoryService(kernel, index_history=True)
    hits_before = _samples("wing_memory_hits_total")
    reads_before = _samples("wing_memory_reads_total")
    kernel.browse.side_effect = [
        ([HIT, DREAM_HIT], True),
        ([TRACE_HIT], False),
        ([HIT, HIT], False),
        ([], False),
    ]
    kernel.get.side_effect = {DREAM.id: DREAM, TRACE.id: TRACE}.get
    await service.browse(limit=2)
    await service.query(text="recovery")
    with pytest.raises(MemoryUnavailable):
        await service.browse()
    await service.browse()
    await service.get(DREAM.id)
    await service.query(id=TRACE.id)
    with pytest.raises(MemoryNotFound):
        await service.get(99)
    kernel.update.return_value = replace(DREAM, content="new")
    await service.update(DREAM.id, content="new")
    kernel.delete.return_value = True
    await service.delete(DREAM.id)
    assert _samples("wing_memory_hits_total") == {
        key: value + 1 for key, value in hits_before.items()
    }
    assert _samples("wing_memory_reads_total") == {
        key: value + (key in {"dream", "trace"}) for key, value in reads_before.items()
    }


@pytest.mark.parametrize(
    "result",
    [
        None,
        ([HIT, DREAM_HIT], False),
        ([HIT], True),
        ([HIT, HIT], False),
        ([HIT.model_copy(update={"summary": "\ud800"})], False),
    ],
)
@pytest.mark.asyncio
async def test_malformed_browse_results_fail_as_a_whole(kernel, result):
    kernel.browse.return_value = result
    limit = 2 if result in (([HIT], True), ([HIT, HIT], False)) else 1
    with pytest.raises(MemoryUnavailable, match="browse result"):
        await MemoryService(kernel).browse(limit=limit)


@pytest.mark.parametrize(
    "result",
    [
        HIT,
        replace(DREAM, id=7),
        replace(DREAM, model_name=None),
        replace(DREAM, ts="not a time"),
        replace(DREAM, content="a\x00"),
    ],
)
@pytest.mark.asyncio
async def test_malformed_get_results_fail(kernel, result):
    kernel.get.return_value = result
    with pytest.raises(MemoryUnavailable, match="get result"):
        await MemoryService(kernel).get(DREAM.id)


@pytest.mark.parametrize(
    "corruption",
    [
        {"id": 0},
        {"session_id": "different-session"},
        {"model_name": "different-model"},
        {"workspace": "/different"},
        {"message_uuid": "unexpected-message"},
        {"updated_at": TS},
        {"ts": TS},
        {"summary": "changed"},
        {"content": "changed"},
    ],
)
@pytest.mark.asyncio
async def test_malformed_post_commit_create_returns_unconfirmed(corruption):
    kernel = InMemoryKernel()
    original_create = kernel.create

    async def malformed_create(note):
        committed = await original_create(note)
        return replace(committed, **corruption)

    kernel.create = malformed_create
    origin = Origin(session_id="s", model_name="m", workspace="/audit")
    service = MemoryService(kernel)
    with pytest.raises(
        MemoryWriteUnconfirmed, match="may have committed.*search before retrying"
    ):
        await service.create(summary="s", content="c", origin=origin)
    page = await service.browse(text="c")
    assert [hit.id for hit in page.items] == [1]


@pytest.mark.asyncio
async def test_other_malformed_write_results_are_unconfirmed(kernel):
    kernel.update.return_value = DREAM
    kernel.delete.return_value = None
    kernel.index_trace.return_value = TraceIndexResult(id=0, inserted=True)
    service = MemoryService(kernel, index_history=True)
    for call in (
        service.update(DREAM.id, content="different text"),
        service.delete(DREAM.id),
        service.index_trace(SEGMENT),
    ):
        with pytest.raises(MemoryWriteUnconfirmed, match="may have committed"):
            await call


@pytest.mark.parametrize(
    ("error", "expected", "detail"),
    [
        (OSError, MemoryUnavailable, "unavailable"),
        (MemorySchemaError, MemorySchemaError, "back up the entire"),
        (MemoryBusy, MemoryBusy, "did not commit"),
        (MemoryWriteUnconfirmed, MemoryWriteUnconfirmed, "may have committed"),
        (TimeoutError, TimeoutError, "may have committed"),
    ],
)
@pytest.mark.asyncio
async def test_write_failures_hide_private_storage_details(
    kernel, error, expected, detail, caplog
):
    kernel.create.side_effect = kernel.update.side_effect = (
        kernel.delete.side_effect
    ) = error("private-sample")
    service = MemoryService(kernel)
    for call in (
        service.create(summary="note", content="details"),
        service.update(1, summary="s"),
        service.delete(1),
    ):
        with pytest.raises(expected, match=detail) as exc:
            await call
        assert type(exc.value) is expected
        assert "private-sample" not in "".join(traceback.format_exception(exc.value))
    assert "private-sample" not in caplog.text


@pytest.mark.asyncio
async def test_bad_search_expression_keeps_invalid_input_semantics(kernel):
    kernel.browse.side_effect = InvalidMemory("private analyzer error")
    with pytest.raises(InvalidMemory, match="specific search term") as exc:
        await MemoryService(kernel).browse(text="查")
    assert "private" not in "".join(traceback.format_exception(exc.value))


@pytest.mark.parametrize("writing", [True, False])
@pytest.mark.parametrize("failure_after_cancel", [OSError, None])
@pytest.mark.asyncio
async def test_deadline_respects_cancellation_without_waiting_for_cleanup(
    kernel, monkeypatch, writing, failure_after_cancel
):
    monkeypatch.setattr(memory_module, "_WRITE_TIMEOUT", 0)
    monkeypatch.setattr(memory_module, "_READ_TIMEOUT", 0)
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
            return None if writing else ([], False)

    kernel.create.side_effect = kernel.browse.side_effect = slow
    service = MemoryService(kernel)
    try:
        call = (
            service.create(summary="note", content="details")
            if writing
            else service.browse()
        )
        with pytest.raises(
            TimeoutError, match="may have committed" if writing else "timed out"
        ):
            await asyncio.wait_for(call, timeout=1)
        await asyncio.wait_for(cleanup_started.wait(), timeout=1)
        assert not cleaned.is_set()
    finally:
        cleanup_allowed.set()
    await asyncio.wait_for(cleaned.wait(), timeout=1)
    await asyncio.sleep(0)
    assert not service._kernel_tasks


@pytest.mark.asyncio
async def test_caller_cancellation_propagates(kernel):
    started = asyncio.Event()
    cancelled = asyncio.Event()

    async def slow(_request):
        started.set()
        try:
            await asyncio.Future()
        finally:
            cancelled.set()

    kernel.create.side_effect = slow
    task = asyncio.create_task(
        MemoryService(kernel).create(summary="note", content="details")
    )
    await started.wait()
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task
    await asyncio.wait_for(cancelled.wait(), timeout=1)


@pytest.mark.asyncio
async def test_session_lifecycle_keeps_same_injected_memory_service(tmp_path):
    store = FileSessionStore(tmp_path / "sessions")
    memory = MemoryService(InMemoryKernel())
    manager = SessionManager({"file": store}, memory=memory)
    session = manager.create_session(session_id="　")
    assert session.agent.memory is memory
    receipt = await memory.create(
        summary="note",
        content="details",
        origin=Origin(session_id=session.session_id, model_name="synthetic"),
    )
    assert receipt.session_id == session.session_id
    assert (await memory.browse(text="details")).items[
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
