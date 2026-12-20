"""Trace indexing with real file histories and a strict idempotent kernel."""

import asyncio
import gzip
import json
import sqlite3
import threading
from contextlib import closing
from typing import cast
from dataclasses import asdict
from datetime import datetime
from stat import S_IMODE

import pytest
import pytest_asyncio

from _support import default_compactor
from wing.background.memory_trace import trace_job
from wing.chain import TrackedList
from wing.context import ContextManager
from wing.memory import trace
from wing.memory.service import MemoryService
from wing.memory.sqlite import SQLiteKernel
from wing.memory.trace_cursor import TRACE_LAGGING_WARNING, TraceCursor
from wing.memory.trace import TraceIndexer
from wing.memory.types import (
    Document,
    MemoryConflict,
    InvalidMemory,
    MemoryNotFound,
    MemoryTraceDisabled,
    MemoryTraceRepairInProgress,
    MemoryTraceRootMismatch,
    MemoryTraceSourceNotFound,
    MemoryUnavailable,
    TraceIndexResult,
    TraceRepairPlan,
    TraceRepairResult,
    TraceSourceStatus,
    TraceState,
)
from wing.schema import Message, TextBlock, ThinkingBlock, ToolUseBlock
from wing.store import history
from wing.store.base import HistoryWriteUncertain
from wing.store.file import FileMessageLog, FileSessionStore
from wing.store.models import SessionMetadata


class _Kernel:
    def __init__(self):
        self.docs = {}
        self.attempts = []
        self.fail = set()

    async def index_trace(self, segment):
        self.attempts.append(segment)
        if segment.message_uuid in self.fail:
            raise MemoryUnavailable("test save error")
        coordinate = (
            segment.history_root,
            segment.session_id,
            segment.message_uuid,
            segment.segment,
        )
        existing = self.docs.get(coordinate)
        doc = Document(
            id=existing.id if existing else len(self.docs) + 1,
            source="trace",
            **asdict(segment),
        )
        if existing is not None and existing != doc:
            raise MemoryConflict("test immutable record conflict")
        self.docs[coordinate] = doc
        return TraceIndexResult(doc.id, inserted=existing is None)

    async def browse(self, request):
        return [], False

    async def get(self, id):
        return next((doc for doc in self.docs.values() if doc.id == id), None)

    async def trace_state(self):
        return TraceState(has_trace=bool(self.docs), has_paused_sources=False)


@pytest_asyncio.fixture
async def rig(tmp_path):
    path = tmp_path / "memory.db"
    cursor_kernel = SQLiteKernel(path)
    try:
        yield FileSessionStore(tmp_path / "sessions"), _Kernel(), path, cursor_kernel
    finally:
        await cursor_kernel.close()


def _index(rig):
    store, kernel, _, cursor_kernel = rig
    memory = MemoryService(kernel, index_history=True)
    return TraceIndexer(store, memory, cursor_kernel.trace_cursors(store.root)), memory


async def _step(index):
    trace_job(index).callback()
    assert index._task is not None
    await index._task


async def _steps(index, ticks=64):
    for _ in range(ticks):
        await _step(index)
        if not index._active and not index._waiting and not index._pending_scan:
            return
    pytest.fail("trace failed to finish its discovery pass")


def _user(uuid, body, **raw):
    return {**Message(role="user", uuid=uuid, content=body).dump_for_history(), **raw}


def _assistant(uuid, *blocks, **raw):
    return {
        **Message(
            role="assistant", uuid=uuid, content_blocks=list(blocks)
        ).dump_for_history(),
        **raw,
    }


def _call(id, name="Bash", **args):
    return ToolUseBlock(id=id, name=name, input=args)


def _tool(uuid, call_id, body, success=None):
    return Message(
        role="tool", uuid=uuid, tool_call_id=call_id, content=body, tool_success=success
    ).dump_for_history()


def _history(store, sid):
    return store.open_log(sid).path / "history.jsonl"


def _jsonl(rec):
    return (json.dumps(rec, ensure_ascii=False) + "\n").encode()


def _cursor(path, sid):
    with closing(sqlite3.connect(path)) as db:
        return db.execute(
            "SELECT offset, paused, bad, unmatched, model_known, model_total, workspace_known, workspace_total FROM trace_cursors WHERE session_id = ?",
            (sid,),
        ).fetchone()


@pytest.mark.asyncio
async def test_trace_status_repair_is_dry_run_then_requeues_one_source(rig):
    store, kernel, path, cursor_kernel = rig
    store.open_log("one").append([_user("message", "repair evidence")])
    memory = MemoryService(cursor_kernel, index_history=True)
    index = TraceIndexer(store, memory, cursor_kernel.trace_cursors(store.root))
    try:
        await _steps(index)
        status = await index.inspect_source("one")
        assert status.state == "healthy"
        assert status.source_exists and status.indexed_segments == 1
        before = await memory.browse(sources=["trace"])
        cursor_store = cursor_kernel.trace_cursors(store.root)
        await cursor_store.initialize()
        before_cursor = await cursor_store.load("one")

        dry_run = await index.repair_source(
            status.history_root, "one", confirm=False, dry_run=True
        )
        assert not dry_run.executed and dry_run.plan.requires_confirmation
        assert await memory.browse(sources=["trace"]) == before
        assert await cursor_store.load("one") == before_cursor

        repaired = await index.repair_source(
            status.history_root, "one", confirm=True, dry_run=False
        )
        assert repaired.executed and repaired.queued
        assert repaired.trace_rows_deleted == 1 and repaired.cursor_deleted
        assert (await memory.browse(sources=["trace"])).items == []
        assert await cursor_store.load("one") == TraceCursor()
        queued = await index.inspect_source("one")
        assert queued.state == "lagging"
        await _steps(index)
        rebuilt = await index.inspect_source("one")
        assert rebuilt.state == "healthy"
        assert rebuilt.indexed_segments == 1
    finally:
        await index.close()


@pytest.mark.asyncio
async def test_concurrent_repairs_have_one_commit_and_one_busy_result(rig):
    store, _, _, cursor_kernel = rig
    store.open_log("one").append([_user("message", "concurrent evidence")])
    index = TraceIndexer(
        store,
        MemoryService(cursor_kernel, index_history=True),
        cursor_kernel.trace_cursors(store.root),
    )
    try:
        await _steps(index)
        root = (await index.inspect_source("one")).history_root

        async def repair():
            try:
                return await index.repair_source(
                    root, "one", confirm=True, dry_run=False
                )
            except Exception as error:
                return error

        results = await asyncio.gather(repair(), repair())
        assert sum(isinstance(result, TraceRepairResult) for result in results) == 1
        assert (
            sum(isinstance(result, MemoryTraceRepairInProgress) for result in results)
            == 1
        )
    finally:
        await index.close()


@pytest.mark.asyncio
async def test_trace_status_reports_transient_failures_and_rejects_unknown_sources(rig):
    store, _, _, cursor_kernel = rig
    store.open_log("one").append([_user("message", "status evidence")])
    memory = MemoryService(cursor_kernel, index_history=True)
    index = TraceIndexer(store, memory, cursor_kernel.trace_cursors(store.root))
    try:
        await _steps(index)
        status = await index.inspect_source("one")
        index._retrying["one"] = "history read"
        assert (await index.inspect_source("one")).state == "retrying"
        index._retrying.clear()
        index._oversized["one"] = "version"
        assert (await index.inspect_source("one")).state == "oversized"
        index._oversized.clear()
        index._repair_pending.add("one")
        assert (await index.inspect_source("one")).state == "lagging"
        index._repair_pending.clear()
        index._fault = "scan"
        with pytest.raises(MemoryUnavailable):
            await index.inspect_source("one")
        index._fault = None
        history_path = _history(store, "one")
        history_path.unlink()
        assert (await index.inspect_source("one")).state == "missing"
        with pytest.raises(MemoryTraceSourceNotFound):
            await index.inspect_source("unknown")
        with pytest.raises(MemoryTraceRootMismatch):
            await index.repair_source("/wrong", "one", confirm=False, dry_run=True)
        async with index._repair_barrier:
            with pytest.raises(MemoryTraceRepairInProgress):
                await index.repair_source(
                    status.history_root, "one", confirm=False, dry_run=True
                )
        statuses, next_session = await index.inspect_sources("", 10)
        assert statuses and next_session is None
    finally:
        await index.close()


@pytest.mark.asyncio
async def test_trace_status_pagination_has_stable_after_cursor(rig):
    store, _, _, cursor_kernel = rig
    for session_id in ("a", "b", "c"):
        store.open_log(session_id).append([_user(f"message-{session_id}", session_id)])
    index = TraceIndexer(
        store,
        MemoryService(cursor_kernel, index_history=True),
        cursor_kernel.trace_cursors(store.root),
    )
    try:
        await _steps(index)
        first, after = await index.inspect_sources("", 2)
        second, end = await index.inspect_sources(after or "", 2)
        assert [item.session_id for item in first] == ["a", "b"]
        assert after == "b"
        assert [item.session_id for item in second] == ["c"]
        assert end is None
    finally:
        await index.close()


@pytest.mark.asyncio
async def test_memory_service_maintenance_validation_is_explicit(rig):
    store, _, _, cursor_kernel = rig

    class Maintenance:
        async def inspect_source(self, session_id):
            return TraceSourceStatus(
                history_root="/history",
                session_id=session_id,
                state="healthy",
                reason=None,
                cursor_offset=1,
                pending_offset=0,
                indexed_segments=1,
                projection_version=1,
                source_exists=True,
            )

        async def inspect_sources(self, after, limit):
            return [], None

        async def repair_source(self, history_root, session_id, *, confirm, dry_run):
            return TraceRepairResult(
                plan=TraceRepairPlan(
                    history_root=history_root or "/history",
                    session_id=session_id,
                    trace_rows=0,
                    cursor_present=False,
                    action="reset_and_reindex",
                    requires_confirmation=True,
                ),
                executed=False,
                trace_rows_deleted=0,
                cursor_deleted=False,
                queued=False,
                source_exists=True,
            )

    disabled = MemoryService(cursor_kernel)
    with pytest.raises(MemoryTraceDisabled):
        await disabled.trace_status(session_id=None, after="", limit=1)
    memory = MemoryService(cursor_kernel, index_history=True)
    memory.set_trace_maintenance(Maintenance())
    assert (await memory.trace_status(session_id="one", after="", limit=1))[0][
        0
    ].state == "healthy"
    with pytest.raises(InvalidMemory):
        await memory.trace_status(session_id=None, after="\0", limit=1)
    with pytest.raises(InvalidMemory):
        await memory.repair_trace(
            history_root="", session_id="one", confirm=False, dry_run=True
        )
    with pytest.raises(InvalidMemory):
        await memory.repair_trace(
            history_root=None, session_id="\0", confirm=False, dry_run=True
        )
    with pytest.raises(InvalidMemory):
        await memory.repair_trace(
            history_root=None, session_id="one", confirm=cast(bool, 1), dry_run=True
        )


@pytest.mark.asyncio
async def test_projection_attribution_privacy_and_mixed_history(rig):
    store, kernel, path, _ = rig
    store.save_metadata(
        "one", SessionMetadata(model_name="latest-model", workspace="/latest")
    )
    calls = [
        _call("bash", command="echo visible", timeout=99),
        _call("edit", "Edit", path="target.py", new_string="replacement-secret"),
        _call("grep", "Grep", path="src", pattern="needle"),
        _call("unknown", "Other", payload="unknown-private"),
        _call("internal", "MemoryQuery", text="memory-private"),
        _call("internal-write", "MemoryWrite", content="memory-write-private"),
    ]
    store.open_log("one").append(
        [
            _user(
                "user",
                "  human message\n",
                workspace="/user",
                ts="2026-06-01T01:02:03",
                model_name="not-human",
            ),
            *[
                _user(sender, "excluded", sender=sender)
                for sender in ("wake", "system", "mixed", "agent", "compaction")
            ],
            _user("legacy-agent", "excluded", origin_session_id="elsewhere"),
            _user("legacy-compact", "excluded", unzip_last_uuid="past"),
            _user("media", "", media=[{"name": "media-secret"}]),
            {"type": "notice", "content": "event-secret"},
            {"role": "system", "uuid": "rewind", "content": "[rewind_to_root]"},
            _assistant(
                "assistant",
                TextBlock(text="visible answer"),
                ThinkingBlock(thinking="thought-secret", signature="signature-secret"),
                *calls,
                ts="2026-06-01T01:03:00",
                usage={"model": "actual-model"},
                model_name="fallback-unused",
                workspace="/first",
            ),
            _tool("grep-result", "grep", "matched", True),
            _tool("bash-result", "bash", "failed output", False)
            | {"ts": "2026-06-01T01:03:01"},
            _tool("edit-result", "edit", "edited"),
            _tool("unknown-result", "unknown", "ordinary result"),
            _tool("memory-result", "internal", "retrieved secret", True),
            _tool("memory-write-result", "internal-write", "new receipt", True),
            _assistant(
                "fallback",
                TextBlock(text="later"),
                _call("bash", command="pwd"),
                usage={"model": ""},
                model_name="fallback-model",
                workspace="/second",
            ),
            _tool("fallback-result", "bash", "working dir", True),
            _assistant("old", TextBlock(text="legacy text"))
            | {"content": "raw-assistant-secret"},
        ]
    )
    index, memory = _index(rig)
    assert "尚未追平" in (await memory.browse(text="miss")).warnings[0]
    try:
        await _steps(index)
        docs = {doc.message_uuid: doc for doc in kernel.docs.values()}
        assert set(docs) == {
            "user",
            "assistant",
            "grep-result",
            "bash-result",
            "edit-result",
            "unknown-result",
            "fallback",
            "fallback-result",
            "old",
        }
        assert docs["user"].content == "User\n  human message\n"
        assert docs["user"].model_name is None
        assert docs["user"].workspace == "/user"
        assert docs["assistant"].content == "Assistant\nvisible answer"
        assert docs["old"].content == "Assistant\nlegacy text"
        assert docs["old"].workspace is docs["old"].model_name is docs["old"].ts is None
        assert (
            docs["bash-result"].content == "Bash · 失败\n$ echo visible\nfailed output"
        )
        assert docs["bash-result"].ts == "2026-06-01T01:03:01"
        assert (
            docs["grep-result"].content
            == "Grep · 成功\npattern: needle\npath: src\nmatched"
        )
        assert docs["edit-result"].content == "Edit · 未知\npath: target.py\nedited"
        assert docs["unknown-result"].content == "Other · 未知\nordinary result"
        for uuid in (
            "assistant",
            "grep-result",
            "bash-result",
            "edit-result",
            "unknown-result",
        ):
            assert (docs[uuid].model_name, docs[uuid].workspace) == (
                "actual-model",
                "/first",
            )
        assert (
            docs["fallback-result"].model_name,
            docs["fallback-result"].workspace,
        ) == ("fallback-model", "/second")
        doc = docs["bash-result"]
        public = (await memory.get(doc.id)).model_dump(exclude_none=True)
        assert public == {
            "id": doc.id,
            "ts": "2026-06-01T01:03:01",
            "source": "trace",
            "session_id": "one",
            "message_uuid": "bash-result",
            "segment": 1,
            "content": doc.content,
            "model_name": "actual-model",
            "workspace": "/first",
        }
        assert all(
            doc.history_root == str(store.root.resolve()) for doc in docs.values()
        )
        snapshot = await MemoryService(kernel).get(doc.id)
        assert snapshot.content == doc.content
        assert snapshot.warnings and "采集已关闭" in snapshot.warnings[0]
        assert _cursor(path, "one")[2:] == (0, 0, 7, 8, 8, 9)
    finally:
        await index.close()


@pytest.mark.asyncio
async def test_tool_boundaries_partial_line_and_ambiguous_matches(rig, monkeypatch):
    store, kernel, path, _ = rig
    monkeypatch.setattr(trace, "_READ_LINES", 1)
    log = store.open_log("one")
    log.append([_user("u", "ready")])
    fp = _history(store, "one")
    durable = fp.stat().st_size
    tool = _jsonl(_tool("b", "reuse", "complete it", True))
    with fp.open("ab") as f:
        f.write(
            _jsonl(
                _assistant(
                    "a", TextBlock(text="visible"), _call("reuse", command="first")
                )
            )
        )
        f.write(tool[:-2])
    index, memory = _index(rig)
    try:
        await _steps(index)
        assert _cursor(path, "one")[0] == durable
        assert [doc.message_uuid for doc in kernel.docs.values()] == ["u"]
        with fp.open("ab") as f:
            f.write(tool[-2:])
        log.append(
            [
                _assistant(
                    "a2",
                    TextBlock(text="second"),
                    _call("reuse", command="second"),
                    _call("lost"),
                    _call("amb"),
                    _call("amb"),
                ),
                _tool("duplicate1", "reuse", "ambiguous"),
                _tool("duplicate2", "reuse", "ambiguous"),
                _tool("duplicate-call", "amb", "ambiguous"),
                {"type": "notice"},
                _tool("orphan", "lost", "cannot cross an event"),
                _assistant("a3", _call("lost", command="third")),
                _tool("ok", "lost", "paired", True),
            ]
        )
        await _steps(index)
        docs = {doc.message_uuid: doc.content for doc in kernel.docs.values()}
        assert set(docs) == {"u", "a", "b", "a2", "ok"}
        assert "$ first\ncomplete it" in docs["b"]
        assert "$ third\npaired" in docs["ok"]
        assert _cursor(path, "one")[0] == fp.stat().st_size
        assert _cursor(path, "one")[3] > 0
        assert any("未配对" in warning for warning in memory.trace_warnings)
    finally:
        await index.close()


@pytest.mark.asyncio
async def test_reader_does_not_index_an_uncertain_append(rig, monkeypatch):
    store, kernel, path, _ = rig
    log = store.open_log("one")
    log.append([_user("confirmed", "durable")])
    durable = _history(store, "one").stat().st_size

    def fail(*args):
        raise OSError("injected fsync/rollback failure")

    with monkeypatch.context() as patch:
        patch.setattr("wing.store.file.os.fsync", fail)
        patch.setattr(FileMessageLog, "_restore_tail", staticmethod(fail))
        with pytest.raises(HistoryWriteUncertain):
            log.append([_user("uncertain", "unconfirmed")])
    assert _history(store, "one").stat().st_size > durable
    index, _ = _index(rig)
    try:
        await _steps(index)
        assert _cursor(path, "one")[0] == durable
        assert [doc.message_uuid for doc in kernel.docs.values()] == ["confirmed"]
        log.append([_user("next", "accepted after recovery")])
        await _steps(index)
        assert [doc.message_uuid for doc in kernel.docs.values()] == [
            "confirmed",
            "next",
        ]
    finally:
        await index.close()


@pytest.mark.asyncio
async def test_long_documents_and_oversized_or_malformed_lines(rig, monkeypatch):
    store, kernel, path, _ = rig
    monkeypatch.setattr(history, "_MAX_LINE_BYTES", 40_000)
    monkeypatch.setattr(trace, "_READ_BYTES", 4096)
    log = store.open_log("one")
    command = "first line\n" + "字" * 9000
    log.append(
        [
            _assistant("a", _call("id", command=command)),
            _tool("result", "id", "end", True),
            {"type": "notice"},
        ]
    )
    with _history(store, "one").open("ab") as f:
        f.write(b"x" * 30_000 + b"\n{broken}\n[]\n")
    log.append([_user("next", "still readable")])
    index, memory = _index(rig)
    try:
        await _steps(index)
        docs = [doc for doc in kernel.docs.values() if doc.message_uuid == "result"]
        assert [doc.segment for doc in docs] == [1, 2, 3]
        assert all(len(doc.content) <= 8192 for doc in docs)
        assert [doc.content.split("\n", 1)[0] for doc in docs] == [
            f"Bash · 成功 · 第 {i} 段" for i in range(1, 4)
        ]
        assert (
            "".join(doc.content.split("\n", 1)[1] for doc in docs)
            == f"$ {command}\nend"
        )
        assert any(doc.message_uuid == "next" for doc in kernel.docs.values())
        assert _cursor(path, "one")[2] == 3
        assert any("3 条异常" in warning for warning in memory.trace_warnings)
    finally:
        await index.close()


@pytest.mark.asyncio
async def test_failures_before_and_after_last_save_leave_replayable_cursor(
    rig, monkeypatch
):
    store, kernel, path, _ = rig
    store.open_log("one").append(
        [
            _assistant(
                "a", _call("id1", command="first"), _call("id2", command="second")
            ),
            _tool("one", "id1", "one"),
            _tool("two", "id2", "two"),
        ]
    )
    store.open_log("other").append([_user("other", "still indexed")])
    kernel.fail.add("two")
    index, memory = _index(rig)
    try:
        await _steps(index)
        assert any("暂时不可用" in warning for warning in memory.trace_warnings)
        pending = await index._cursors.load("one")
        assert pending.offset == 0
        assert pending.pending_offset == _history(store, "one").stat().st_size
        assert {doc.message_uuid for doc in kernel.docs.values()} == {"one", "other"}
        first_ids = {coordinate: doc.id for coordinate, doc in kernel.docs.items()}
        kernel.fail.clear()
        with monkeypatch.context() as patch:
            save = index._cursors.save

            async def fail_checkpoint(session_id, cursor):
                if session_id == "one" and not cursor.pending_offset:
                    raise sqlite3.OperationalError("injected cursor failure")
                await save(session_id, cursor)

            patch.setattr(index._cursors, "save", fail_checkpoint)
            await _steps(index)
            assert {doc.message_uuid for doc in kernel.docs.values()} == {
                "one",
                "two",
                "other",
            }
            after_failure = await index._cursors.load("one")
            assert after_failure.offset == pending.offset
            assert after_failure.pending_prefix == pending.pending_prefix
    finally:
        await index.close()
    restarted, memory = _index(rig)
    try:
        await _steps(restarted)
        assert len(kernel.docs) == 3
        assert {
            coordinate: kernel.docs[coordinate].id for coordinate in first_ids
        } == first_ids
        assert len([doc for doc in kernel.attempts if doc.message_uuid == "one"]) == 3
        assert _cursor(path, "one")[0] == _history(store, "one").stat().st_size
        assert memory.trace_warnings == []
    finally:
        await restarted.close()


@pytest.mark.asyncio
async def test_live_archive_gzip_restart_crc_and_restore(rig, monkeypatch):
    store, kernel, path, _ = rig
    log = store.open_log("one")
    log.append([_user(f"row-{i}", "evidence " + "a" * 1000) for i in range(12)])
    monkeypatch.setattr(trace, "_READ_BYTES", 1300)
    index, _ = _index(rig)
    try:
        await _step(index)
        assert 0 < _cursor(path, "one")[0] < _history(store, "one").stat().st_size
        store.archive("one")
        assert store.compress_archived() == 1
        archived = store.root / ".archive" / "one" / "history.jsonl.gz"
        original = archived.read_bytes()
        # Replace the decoded evidence while leaving the original checksum in place.
        changed = gzip.decompress(original).replace(b"evidence ", b"bad-data ")
        archived.write_bytes(gzip.compress(changed)[:-8] + original[-8:])
        original_count = len(kernel.docs)
    finally:
        await index.close()
    restarted, memory = _index(rig)
    try:
        await _steps(restarted)
        assert any("暂时不可用" in warning for warning in memory.trace_warnings)
        assert len(kernel.docs) == original_count
        archived.write_bytes(original)
        opens = 0
        gzip_open = gzip.GzipFile

        def count_open(*args, **kwargs):
            nonlocal opens
            opens += 1
            return gzip_open(*args, **kwargs)

        with monkeypatch.context() as patch:
            patch.setattr(gzip, "GzipFile", count_open)

            def forbid_staging(*args, **kwargs):
                pytest.fail("gzip trace wrote an unbounded temporary copy")

            patch.setattr(history, "TemporaryFile", forbid_staging, raising=False)
            await _steps(restarted)
            assert opens == 1
            await _step(restarted)
            assert opens == 1
        assert len(kernel.docs) == 12
        assert all("evidence " in doc.content for doc in kernel.docs.values())
        assert not memory.trace_warnings
        store.unarchive("one")
        log.append([_user("after", "restored")])
        await _steps(restarted)
        assert len(kernel.docs) == 13
        assert _cursor(path, "one")[0] == _history(store, "one").stat().st_size
    finally:
        await restarted.close()


@pytest.mark.asyncio
async def test_pauses_conflict_and_shrink_and_keeps_other_sources_moving(rig):
    store, kernel, path, _ = rig
    store.open_log("shrink").append([_user("s", "confirmed")])
    index, memory = _index(rig)
    try:
        await _steps(index)
        _history(store, "shrink").write_bytes(b"")
        store.open_log("one").append([_user("uuid", "first"), _user("uuid", "changed")])
        store.open_log("other").append([_user("test", "should proceed")])
        await _steps(index)
        assert _cursor(path, "shrink")[1] == 1
        assert _cursor(path, "one")[:2] == (0, 1)
        assert any("已暂停 2" in warning for warning in memory.trace_warnings)
        assert {doc.message_uuid for doc in kernel.docs.values()} == {
            "s",
            "uuid",
            "test",
        }
    finally:
        await index.close()
    restarted, memory = _index(rig)
    try:
        before = len(kernel.attempts)
        await _steps(restarted)
        assert before == len(kernel.attempts)
        assert any("已暂停 2" in warning for warning in memory.trace_warnings)
    finally:
        await restarted.close()


@pytest.mark.asyncio
async def test_job_is_nonblocking_nonreentrant_and_close_waits(rig, monkeypatch):
    store, kernel, path, _ = rig
    monkeypatch.setattr(trace, "_SAVE_LIMIT", 1)
    store.open_log("one").append(
        [
            _assistant("a", TextBlock(text="discussion"), _call("id", command="open")),
            _tool("t", "id", "output"),
        ]
    )
    started, resume = asyncio.Event(), asyncio.Event()
    save = kernel.index_trace
    main_thread = threading.get_ident()
    reader = store.open_history_reader

    def open_history(sid):
        assert threading.get_ident() != main_thread
        return reader(sid)

    async def slow_save(doc):
        started.set()
        await resume.wait()
        return await save(doc)

    monkeypatch.setattr(store, "open_history_reader", open_history)
    monkeypatch.setattr(kernel, "index_trace", slow_save)
    index, _ = _index(rig)
    job = trace_job(index)
    assert (job.name, job.interval_seconds, job.initial_delay_seconds) == (
        "memory-trace",
        5.0,
        0,
    )
    try:
        job.callback()
        await asyncio.wait_for(started.wait(), 5)
        task = index._task
        job.callback()
        assert index._task is task
        closing_task = asyncio.create_task(index.close())
        await asyncio.sleep(0)
        assert not closing_task.done()
        resume.set()
        await asyncio.wait_for(closing_task, 5)
        job.callback()
        assert index._task is task and task.done()
        assert not index._active
        assert {doc.message_uuid for doc in kernel.docs.values()} == {"a", "t"}
        assert _cursor(path, "one")[0] == _history(store, "one").stat().st_size
    finally:
        resume.set()
        await index.close()


@pytest.mark.asyncio
async def test_discovery_plain_preferred_and_same_uuid_distinct_sources(
    rig, monkeypatch
):
    store, kernel, path, _ = rig
    monkeypatch.setattr(trace, "_DISCOVERY_LIMIT", 1)
    store.open_log("archived").append([_user("same", "plain")])
    store.archive("archived")
    archived = store.root / ".archive" / "archived"
    (archived / "history.jsonl.gz").write_bytes(
        gzip.compress(_jsonl(_user("other", "ignored gzip")))
    )
    (archived / "history.jsonl.tmp").write_bytes(_jsonl(_user("temp", "ignored temp")))
    store.open_log("fork").append([_user("same", "live")])
    index, _ = _index(rig)
    try:
        await _steps(index)
        assert len(kernel.docs) == 2
        assert {doc.content for doc in kernel.docs.values()} == {
            "User\nplain",
            "User\nlive",
        }
    finally:
        await index.close()
    foreign = FileSessionStore(store.root.parent / "foreign")
    foreign.open_log("fork").append([_user("same", "other root")])
    second, _ = _index((foreign, kernel, path, rig[3]))
    try:
        await _steps(second)
        assert len(kernel.docs) == 3
    finally:
        await second.close()


@pytest.mark.asyncio
async def test_partial_tail_does_not_hide_complete_assistant_text(rig):
    store, kernel, path, _ = rig
    store.open_log("one").append([_assistant("a", TextBlock(text="standalone"))])
    fp = _history(store, "one")
    complete_offset = fp.stat().st_size
    pending = _jsonl(_user("u", "partial"))
    with fp.open("ab") as f:
        f.write(pending[:-1])
    index, memory = _index(rig)
    try:
        for _ in range(3):
            await _step(index)
            assert [doc.message_uuid for doc in kernel.docs.values()] == ["a"]
            assert _cursor(path, "one")[0] == complete_offset
            assert any("尚未追平" in warning for warning in memory.trace_warnings)
        with fp.open("ab") as f:
            f.write(pending[-1:])
        await _steps(index)
        assert {doc.message_uuid for doc in kernel.docs.values()} == {"a", "u"}
        assert memory.trace_warnings == []
    finally:
        await index.close()


@pytest.mark.asyncio
async def test_whitespace_between_tool_rows_preserves_pairing(rig, monkeypatch):
    store, kernel, path, _ = rig
    monkeypatch.setattr(trace, "_READ_LINES", 1)
    log = store.open_log("one")
    log.append([_assistant("a", _call("t", command="run"))])
    with _history(store, "one").open("ab") as f:
        f.write(b" \r\t\n")
    log.append([_tool("result", "t", "visible", True)])
    index, memory = _index(rig)
    try:
        await _steps(index)
        assert [doc.content for doc in kernel.docs.values()] == [
            "Bash · 成功\n$ run\nvisible"
        ]
        assert _cursor(path, "one")[2:4] == (0, 0)
        assert not memory.trace_warnings
    finally:
        await index.close()


@pytest.mark.asyncio
async def test_large_legal_records_and_groups_are_segmented(rig):
    store, kernel, path, _ = rig
    log = store.open_log("one")
    big_user = "字" * 2_800_000
    result = "x" * 2_900_000
    log.append(
        [
            _user("u", big_user),
            _assistant("a", _call("a"), _call("b"), _call("c")),
        ]
    )
    # One long JSON row and a separate group whose aggregate text exceeds 8 MiB.
    for call_id in ("a", "b", "c"):
        log.append([_tool("tool-" + call_id, call_id, result)])
    index, memory = _index(rig)
    try:
        await _steps(index, ticks=200)
        grouped = {uuid: [] for uuid in ("u", "tool-a", "tool-b", "tool-c")}
        for doc in kernel.docs.values():
            assert len(doc.content) <= 8192
            grouped[doc.message_uuid].append(doc.content.partition("\n")[2])
        assert "".join(grouped["u"]) == big_user
        assert all(
            "".join(grouped[key]) == result for key in ("tool-a", "tool-b", "tool-c")
        )
        assert _cursor(path, "one")[0] == _history(store, "one").stat().st_size
        assert memory.trace_warnings == []
    finally:
        await index.close()


@pytest.mark.asyncio
@pytest.mark.parametrize("limit", ["row", "group"])
async def test_resource_limit_keeps_cursor_and_retries_changed_history(
    rig, monkeypatch, limit
):
    store, kernel, path, _ = rig
    if limit == "row":
        monkeypatch.setattr(history, "_MAX_LINE_BYTES", 350)
    else:
        monkeypatch.setattr("wing.memory.trace_projection._MAX_TOOL_CHARS", 160)
    log = store.open_log("one")
    log.append([_user("u", "confirmed")])
    index, memory = _index(rig)
    try:
        await _steps(index)
        fp = _history(store, "one")
        original = fp.read_bytes()
        log.append(
            [
                _assistant("a", _call("call", command="run")),
                _tool("result", "call", "x" * 400),
                _user("next", "must wait"),
            ]
        )
        await _steps(index)
        assert _cursor(path, "one")[0] == len(original)
        assert any("超出读取容量" in warning for warning in memory.trace_warnings)
        assert [doc.message_uuid for doc in kernel.docs.values()] == ["u"]
        fp.write_bytes(original + _jsonl(_user("next", "readable source")))
        await _steps(index)
        assert {doc.message_uuid for doc in kernel.docs.values()} == {"u", "next"}
        assert not memory.trace_warnings
    finally:
        await index.close()


@pytest.mark.asyncio
async def test_live_discovery_fault_stays_visible_and_archive_progresses(
    rig, monkeypatch
):
    store, kernel, _, _ = rig
    monkeypatch.setattr(trace, "_DISCOVERY_LIMIT", 2)
    for i in range(4):
        store.open_log(f"live-{i}").append([_user(f"live-{i}", "still readable")])
    store.open_log("archived").append([_user("archived", "cold evidence")])
    store.archive("archived")
    original = store.iter_history_session_ids
    fails = True

    def scan(*, archived):
        if archived:
            yield from original(archived=True)
            return
        yield "live-0"
        yield "live-1"
        if fails:
            raise OSError("injected discovery fault")
        yield "live-2"
        yield "live-3"

    monkeypatch.setattr(store, "iter_history_session_ids", scan)
    index, memory = _index(rig)
    try:
        await _step(index)
        assert "archived" in {doc.message_uuid for doc in kernel.docs.values()}
        for _ in range(4):
            await _step(index)
            assert any("无法扫描" in warning for warning in memory.trace_warnings)
        fails = False
        await _steps(index)
        assert not memory.trace_warnings
        assert len(kernel.docs) == 5
    finally:
        await index.close()


@pytest.mark.asyncio
async def test_busy_sources_do_not_starve_a_later_discovery_page(rig, monkeypatch):
    store, kernel, path, _ = rig
    ids = [f"hot-{i:02}" for i in range(16)] + ["cold"]

    def scan(*, archived):
        if not archived:
            yield from ids

    monkeypatch.setattr(store, "iter_history_session_ids", scan)
    for sid in ids:
        store.open_log(sid).append([_user(sid, "initial evidence")])
    index, _ = _index(rig)
    try:
        for tick in range(12):
            for sid in ids[:-1]:
                store.open_log(sid).append(
                    [_user(f"{sid}-{tick}-{i}", "still busy") for i in range(64)]
                )
            await _step(index)
            if _cursor(path, "cold"):
                break
        assert _cursor(path, "cold") is not None
        assert any(doc.message_uuid == "cold" for doc in kernel.docs.values())
    finally:
        await index.close()


@pytest.mark.asyncio
async def test_reconcile_detects_a_missing_directory_but_not_archive_move(rig):
    store, _, path, _ = rig
    for sid in ("gone", "moved"):
        store.open_log(sid).append([_user(sid, "indexed evidence")])
    index, memory = _index(rig)
    try:
        await _steps(index)
        (store.root / "gone").rename(store.root.parent / "removed")
        store.archive("moved")
        await _step(index)
        assert _cursor(path, "gone")[1] == 0
        assert any("将重试" in warning for warning in memory.trace_warnings)
        await _step(index)
        assert _cursor(path, "gone")[1] == 1
        assert _cursor(path, "moved")[1] == 0
        assert any("已暂停 1" in warning for warning in memory.trace_warnings)
    finally:
        await index.close()


@pytest.mark.asyncio
async def test_empty_gzip_member_is_valid_but_empty_file_and_truncation_retry(rig):
    store, _, path, _ = rig
    for sid, data in (
        ("valid", gzip.compress(b"")),
        ("empty", b""),
        ("truncated", b"\x1f"),
    ):
        store.open_log(sid).append([_user(sid, "temporary source")])
        store.archive(sid)
        archived = store.root / ".archive" / sid
        (archived / "history.jsonl").unlink()
        (archived / "history.jsonl.gz").write_bytes(data)
    index, memory = _index(rig)
    try:
        await _steps(index)
        assert _cursor(path, "valid")[0] == 0
        assert _cursor(path, "truncated") is _cursor(path, "empty") is None
        assert any("2 个来源暂时不可用" in warning for warning in memory.trace_warnings)
        for sid in ("empty", "truncated"):
            (store.root / ".archive" / sid / "history.jsonl.gz").write_bytes(
                gzip.compress(b"")
            )
        await _steps(index)
        assert not memory.trace_warnings
    finally:
        await index.close()


@pytest.mark.asyncio
async def test_close_drains_a_batch_parked_between_ticks(rig, monkeypatch):
    store, kernel, path, _ = rig
    monkeypatch.setattr(trace, "_SAVE_LIMIT", 1)
    store.open_log("one").append(
        [
            _assistant("a", TextBlock(text="discussion"), _call("id", command="open")),
            _tool("t", "id", "output"),
        ]
    )
    index, _ = _index(rig)
    try:
        await _step(index)
        assert len(kernel.docs) == 1
        cursor = await index._cursors.load("one")
        assert cursor.offset == 0 < cursor.pending_offset
    finally:
        await index.close()
    assert {doc.message_uuid for doc in kernel.docs.values()} == {"a", "t"}
    assert _cursor(path, "one")[0] == _history(store, "one").stat().st_size


@pytest.mark.asyncio
async def test_trace_preserves_raw_legacy_times_and_confirms_the_batch(rig):
    store, kernel, path, _ = rig
    stamp = "2026-06-01T10:20:00"
    history_path = _history(store, "one")
    history_path.parent.mkdir(parents=True)
    records = [
        _user("legacy-user", "Old user text", ts="legacy timezone"),
        _assistant(
            "legacy-assistant", TextBlock(text="Old answer"), _call("call"), ts=42
        ),
        {**_tool("legacy-tool", "call", "Old result"), "ts": "2026-13-01T00:00:00"},
        _user("valid", "Later user text", ts=stamp),
    ]
    history_path.write_bytes(b"".join(map(_jsonl, records)))
    index, memory = _index(rig)
    try:
        await _steps(index)
        assert _cursor(path, "one")[0] == history_path.stat().st_size
        assert {doc.message_uuid: doc.ts for doc in kernel.docs.values()} == {
            "legacy-user": "legacy timezone",
            "legacy-assistant": None,
            "legacy-tool": "2026-13-01T00:00:00",
            "valid": stamp,
        }
        assert memory.trace_warnings == []
    finally:
        await index.close()


@pytest.mark.asyncio
async def test_trace_and_kernel_keep_a_shared_database_private(tmp_path):
    path = tmp_path / "memory" / "memory.db"
    kernel = SQLiteKernel(path)
    memory = MemoryService(kernel, index_history=True)
    store = FileSessionStore(tmp_path / "sessions")
    index = TraceIndexer(store, memory, kernel.trace_cursors(store.root))
    try:
        await _step(index)
        assert S_IMODE(path.parent.stat().st_mode) & 0o077 == 0
        assert S_IMODE(path.stat().st_mode) & 0o077 == 0
    finally:
        await index.close()
        await kernel.close()

    path.chmod(0o644)
    restarted = SQLiteKernel(path)
    try:
        await MemoryService(restarted).create(
            summary="A private note", content="Private details"
        )
        for suffix in ("", "-wal", "-shm"):
            file = path.with_name(path.name + suffix)
            assert S_IMODE(file.stat().st_mode) & 0o077 == 0
    finally:
        await restarted.close()


@pytest.mark.asyncio
async def test_trace_storage_fault_warns_then_retries_from_the_same_history(rig):
    store, kernel, path, _ = rig
    store.open_log("one").append([_user("first", "Still available after recovery")])
    path.mkdir()
    index, memory = _index(rig)
    try:
        await _step(index)
        assert any("暂时无法扫描历史" in warning for warning in memory.trace_warnings)
        assert not kernel.attempts

        path.rmdir()
        await _steps(index)
        assert memory.trace_warnings == []
        assert [doc.message_uuid for doc in kernel.attempts] == ["first"]
        assert _cursor(path, "one")[0] == _history(store, "one").stat().st_size
    finally:
        await index.close()


@pytest.mark.asyncio
async def test_close_during_trace_read_leaves_unsaved_batch_for_restart(
    rig, monkeypatch
):
    store, kernel, path, _ = rig
    store.open_log("one").append([_user("first", "Read but not submitted")])
    index, _ = _index(rig)
    loop = asyncio.get_running_loop()
    reading = asyncio.Event()
    resume = threading.Event()
    original_read = trace._Work.read

    def held_read(work, root, session_id):
        loop.call_soon_threadsafe(reading.set)
        assert resume.wait(5)
        return original_read(work, root, session_id)

    with monkeypatch.context() as patch:
        patch.setattr(trace._Work, "read", held_read)
        try:
            index.tick()
            await asyncio.wait_for(reading.wait(), 5)
            shutdown = asyncio.create_task(index.close())
            await asyncio.sleep(0)
            assert not shutdown.done()
            resume.set()
            await asyncio.wait_for(shutdown, 5)
        finally:
            resume.set()
            await index.close()
    assert not kernel.attempts
    assert _cursor(path, "one") is None

    restarted, _ = _index(rig)
    try:
        await _steps(restarted)
        assert [doc.message_uuid for doc in kernel.attempts] == ["first"]
        assert _cursor(path, "one")[0] == _history(store, "one").stat().st_size
    finally:
        await restarted.close()


def _replace_bytes(path, data):
    staged = path.with_suffix(".replacement")
    staged.write_bytes(data)
    staged.replace(path)


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "replacement", ["same", "larger", "in-place", "gzip", "gzip-larger"]
)
async def test_changed_prefix_pauses_across_restart_and_original_prefix_recovers(
    tmp_path, replacement
):
    path = tmp_path / "memory.db"
    store = FileSessionStore(tmp_path / "sessions")
    kernel = SQLiteKernel(path)
    memory = MemoryService(kernel, index_history=True)
    sid = "replaced-history"
    log = store.open_log(sid)
    log.append([_user("original", "--original-zircon")])
    original_file = _history(store, sid)
    original = original_file.read_bytes()
    index = TraceIndexer(store, memory, kernel.trace_cursors(store.root))
    try:
        await _steps(index)
        (old,) = (await memory.browse(text="--original-zircon")).items
    finally:
        await index.close()
        await kernel.close()

    different = _jsonl(_user("replaced", "--modified-zircon"))
    assert len(different) == len(original)
    suffix = _jsonl(_user("suffix", "--new-tail-zircon"))
    candidate = different + suffix if replacement.endswith("larger") else different
    target = original_file
    if replacement.startswith("gzip"):
        store.archive(sid)
        target = store.root / ".archive" / sid / "history.jsonl.gz"
        target.write_bytes(gzip.compress(candidate))
        target.with_suffix("").unlink()
    elif replacement == "in-place":
        target.write_bytes(candidate)
        log.append([_user("suffix", "--new-tail-zircon")])
    else:
        _replace_bytes(target, candidate)

    store = FileSessionStore(store.root)
    kernel = SQLiteKernel(path)
    memory = MemoryService(kernel, index_history=True)
    index = TraceIndexer(store, memory, kernel.trace_cursors(store.root))
    try:
        await _steps(index)
        assert _cursor(path, sid)[:2] == (len(original), 1)
        response = await memory.browse(text="--modified-zircon")
        assert not response.items
        assert response.warnings is not None
        assert any(sid in warning for warning in response.warnings)
        assert (await memory.browse(text="--new-tail-zircon")).items == []
        with pytest.raises(MemoryNotFound):
            await memory.get(old.id)
        assert (await memory.browse(text="--original-zircon")).items == []
        await _step(index)
        assert any(sid in warning for warning in memory.trace_warnings)

        restored = original + suffix
        _replace_bytes(
            target,
            gzip.compress(restored) if replacement.startswith("gzip") else restored,
        )
        await _steps(index)
        assert _cursor(path, sid)[:2] == (len(restored), 0)
        assert (await memory.browse(text="--new-tail-zircon")).items[
            0
        ].message_uuid == "suffix"
        assert (await memory.get(old.id)).id == old.id
        assert memory.trace_warnings == []
    finally:
        await index.close()
        await kernel.close()


@pytest.mark.asyncio
async def test_trusted_append_reads_only_a_bounded_prefix_suffix(rig, monkeypatch):
    store, kernel, path, _ = rig
    log = store.open_log("one")
    log.append(
        [_user(f"u-{i}", "many ordinary log bytes " + "x" * 1000) for i in range(450)]
    )
    index, memory = _index(rig)
    try:
        await _steps(index)
        original = _cursor(path, "one")[0]
        assert original > 6 * history._PREFIX_BLOCK
        reads = []
        resume_plain = history.HistoryReader._resume_plain

        def measure(reader, max_bytes):
            ready, count = resume_plain(reader, max_bytes)
            reads.append(count)
            return ready, count

        monkeypatch.setattr(history.HistoryReader, "_resume_plain", measure)
        for i in range(3):
            log.append([_user(f"more-{i}", "new evidence")])
            await _steps(index)
        assert len(reads) == 3
        assert max(reads) < history._PREFIX_BLOCK
        assert _cursor(path, "one")[0] == _history(store, "one").stat().st_size
        assert len(kernel.docs) == 453
        assert memory.trace_warnings == []

        # An edit outside the suffix invalidates the append lineage even with later appends.
        with _history(store, "one").open("r+b") as f:
            f.seek(history._PREFIX_BLOCK + 255)
            assert f.read(1) == b"x"
            f.seek(-1, 1)
            f.write(b"y")
        log.append([_user("must-wait", "unverified prefix")])
        await _steps(index)
        assert _cursor(path, "one")[1] == 1
        assert all(doc.message_uuid != "must-wait" for doc in kernel.docs.values())
    finally:
        await index.close()


@pytest.mark.asyncio
@pytest.mark.parametrize("compressed", [False, True])
@pytest.mark.parametrize("malformed", [False, True])
async def test_archived_final_row_distinguishes_missing_newline_from_damage(
    rig, compressed, malformed
):
    store, kernel, path, _ = rig
    log = store.open_log("one")
    log.append(
        [
            _assistant("a", _call("id", command="run")),
        ]
    )
    result = _jsonl(_tool("tool", "id", "complete evidence", True))
    fp = _history(store, "one")
    with fp.open("ab") as f:
        f.write(result if malformed else result[:-1])
        if malformed:
            f.write(b'{"role":"tool",')
    index, memory = _index(rig)
    try:
        if not malformed:
            await _steps(index)
            assert not kernel.docs
            assert any("尚未追平" in warning for warning in memory.trace_warnings)
        store.archive("one")
        archived = store.root / ".archive" / "one" / fp.name
        data = archived.read_bytes()
        if compressed:
            archived.with_suffix(".jsonl.gz").write_bytes(gzip.compress(data))
            archived.unlink()
        await _steps(index)
        assert [doc.message_uuid for doc in kernel.docs.values()] == ["tool"]
        confirmed = len(data) - len(b'{"role":"tool",') if malformed else len(data)
        assert _cursor(path, "one")[:4] == (confirmed, 0, 0, 0)
        assert len(memory.trace_warnings) == int(malformed)
        if malformed:
            assert "末条记录损坏" in memory.trace_warnings[0]
            repaired = data[:confirmed] + _jsonl(
                _user("repaired", "repaired final row")
            )
            target = archived.with_suffix(".jsonl.gz") if compressed else archived
            _replace_bytes(target, gzip.compress(repaired) if compressed else repaired)
            await _steps(index)
            assert _cursor(path, "one")[0] == len(repaired)
            assert {doc.message_uuid for doc in kernel.docs.values()} == {
                "tool",
                "repaired",
            }
            assert memory.trace_warnings == []
    finally:
        await index.close()


@pytest.mark.asyncio
@pytest.mark.parametrize("compressed", [False, True], ids=["plain", "gzip"])
async def test_restore_and_append_after_unterminated_archive_matches_cold_index(
    tmp_path, compressed
):
    store = FileSessionStore(tmp_path / "sessions")
    sid = "one"
    prefix = _jsonl(_user("orig", "archive evidence", workspace="/work"))[:-1]
    fp = _history(store, sid)
    fp.parent.mkdir(parents=True)
    fp.write_bytes(prefix)
    store.archive(sid)
    if compressed:
        archived = store.root / ".archive" / sid / fp.name
        archived.with_suffix(".jsonl.gz").write_bytes(gzip.compress(prefix))
        archived.unlink()

    kernel = SQLiteKernel(tmp_path / "incremental.db")
    cold_kernel = SQLiteKernel(tmp_path / "cold.db")
    memory = MemoryService(kernel, index_history=True)
    cold_memory = MemoryService(cold_kernel, index_history=True)
    index = TraceIndexer(store, memory, kernel.trace_cursors(store.root))
    cold_index = TraceIndexer(store, cold_memory, cold_kernel.trace_cursors(store.root))
    try:
        await _steps(index)
        archived_page = await memory.browse(session_id=sid)
        (original,) = archived_page.items
        assert original.message_uuid == "orig" and archived_page.warnings is None
        assert (await index._cursors.load(sid)).offset == len(prefix)

        store.unarchive(sid)
        assert fp.read_bytes() == prefix
        log = store.open_log(sid)
        chain = TrackedList.load(log, Message)
        after = Message(role="user", content="restored evidence", workspace="/work")
        chain.append(after)

        await _steps(index)
        await _steps(cold_index)
        incremental = await memory.browse(session_id=sid)
        cold = await cold_memory.browse(session_id=sid)
        assert {hit.message_uuid for hit in incremental.items} == {"orig", after.uuid}
        assert original in incremental.items
        assert [
            (await cold_memory.get(hit.id)).model_dump(exclude={"id"})
            for hit in cold.items
        ] == [
            (await memory.get(hit.id)).model_dump(exclude={"id"})
            for hit in incremental.items
        ]
        assert incremental.warnings is None and cold.warnings is None
        assert fp.read_bytes().startswith(prefix + b"\n")
        assert [row["uuid"] for row in log.iter_all()] == ["orig", after.uuid]
    finally:
        await index.close()
        await cold_index.close()
        await kernel.close()
        await cold_kernel.close()


@pytest.mark.asyncio
@pytest.mark.parametrize("failure", ["partial", "oversized", "read-error"])
async def test_removed_source_without_checkpoint_clears_transient_warning(
    rig, monkeypatch, failure
):
    store, kernel, path, _ = rig
    store.open_log("gone").append([_user("gone", "transient" * 60)])
    target = _history(store, "gone")
    if failure == "partial":
        target.write_bytes(target.read_bytes()[:-1])
    elif failure == "oversized":
        monkeypatch.setattr(history, "_MAX_LINE_BYTES", 128)
    else:
        read_history = store.open_history_reader

        def unreadable(sid):
            if sid == "gone" and target.exists():
                raise OSError("fixture I/O failure")
            return read_history(sid)

        monkeypatch.setattr(store, "open_history_reader", unreadable)
    index, memory = _index(rig)
    try:
        await _steps(index)
        assert memory.trace_warnings and _cursor(path, "gone") is None
        target.parent.rename(store.root.parent / "removed-history")
        store.open_log("live").append([_user("live", "healthy")])
        await _steps(index)
        assert [doc.message_uuid for doc in kernel.docs.values()] == ["live"]
        assert memory.trace_warnings == []
    finally:
        await index.close()


@pytest.mark.asyncio
@pytest.mark.parametrize("compressed", [False, True])
@pytest.mark.parametrize("last_tool", ["Bash", "MemoryQuery"])
async def test_repairing_truncated_archive_result_finishes_incomplete_group(
    rig, compressed, last_tool
):
    store, kernel, path, _ = rig
    log = store.open_log("one")
    log.append([_user("previous", "confirmed")])
    previous = _history(store, "one").stat().st_size
    log.append(
        [
            _assistant("a", _call("first"), _call("last", last_tool)),
            _tool("first-result", "first", "first tool output"),
        ]
    )
    fp = _history(store, "one")
    last = _jsonl(_tool("last-result", "last", "last tool output"))
    with fp.open("ab") as f:
        f.write(last[:30])
    store.archive("one")
    archived = store.root / ".archive" / "one" / fp.name
    truncated = archived.read_bytes()
    if compressed:
        archived.unlink()
        archived = archived.with_suffix(".jsonl.gz")
        archived.write_bytes(gzip.compress(truncated))
    index, memory = _index(rig)
    try:
        await _steps(index)
        assert _cursor(path, "one")[0] == previous
        assert [doc.message_uuid for doc in kernel.docs.values()] == ["previous"]
        assert any("末条记录损坏" in warning for warning in memory.trace_warnings)
        complete = truncated + last[30:]
        archived.write_bytes(gzip.compress(complete) if compressed else complete)
        await _steps(index)
        assert _cursor(path, "one")[:4] == (len(complete), 0, 0, 0)
        expected = {"previous", "first-result"}
        if last_tool == "Bash":
            expected.add("last-result")
        assert {doc.message_uuid for doc in kernel.docs.values()} == expected
        assert memory.trace_warnings == []
    finally:
        await index.close()


@pytest.mark.asyncio
@pytest.mark.parametrize("archived", [False, True])
async def test_later_discovery_warns_until_a_changed_directory_is_covered(
    rig, monkeypatch, archived
):
    store, kernel, _, _ = rig
    monkeypatch.setattr(trace, "_DISCOVERY_LIMIT", 2)
    ids = [f"covered-{i}" for i in range(4)]
    for sid in ids:
        store.open_log(sid).append([_user(sid, "already covered")])
        if archived:
            store.archive(sid)

    def discover(*, archived: bool):
        if archived == scope:
            yield from tuple(ids)

    scope = archived
    monkeypatch.setattr(store, "iter_history_session_ids", discover)
    index, memory = _index(rig)
    try:
        await _steps(index)
        assert not memory.trace_warnings
        await _step(index)
        assert not memory.trace_warnings

        store.open_log("later").append([_user("later", "new source")])
        if archived:
            store.archive("later")
        ids.append("later")
        for _ in range(2):
            await _step(index)
            assert (
                TRACE_LAGGING_WARNING in (await memory.browse(text="source")).warnings
            )
            assert all(doc.message_uuid != "later" for doc in kernel.docs.values())

        await _steps(index)
        assert {doc.message_uuid for doc in kernel.docs.values()} == set(ids)
        for _ in range(5):
            await _step(index)
            assert (await memory.browse(text="source")).warnings is None
    finally:
        await index.close()


@pytest.mark.asyncio
async def test_dense_documents_share_the_tick_budget_and_rotate_across_sources(rig):
    store, kernel, path, _ = rig
    sessions = ("first", "second", "third")
    body = "字" * (8192 - len("User\n"))
    for sid in sessions:
        store.open_log(sid).append([_user(f"{sid}-{i}", body) for i in range(14)])
    index, memory = _index(rig)
    try:
        for tick in range(6):
            before = len(kernel.attempts)
            await _step(index)
            added = kernel.attempts[before:]
            assert (
                sum(len(doc.content.encode("utf-8")) for doc in added)
                <= trace._SAVE_BYTES
            )
            if tick == 0:
                assert len(added) == 10
                assert (await index._cursors.load(added[0].session_id)).offset == 0
                assert TRACE_LAGGING_WARNING in memory.trace_warnings
            if tick == 2:
                assert {doc.session_id for doc in kernel.attempts} == set(sessions)
        assert len(kernel.docs) == 42
        assert not memory.trace_warnings
        for sid in sessions:
            assert _cursor(path, sid)[0] == _history(store, sid).stat().st_size
    finally:
        await index.close()


@pytest.mark.asyncio
async def test_live_tool_group_ends_only_after_all_results_are_present(rig):
    store, kernel, path, _ = rig
    log = store.open_log("one")
    log.append([_user("u", "prior evidence")])
    prior_offset = _history(store, "one").stat().st_size
    log.append(
        [
            _assistant(
                "a", TextBlock(text="answer"), _call("t"), _call("m", "MemoryQuery")
            ),
            _tool("tool", "t", "paired evidence"),
        ]
    )
    index, memory = _index(rig)
    try:
        await _steps(index)
        assert _cursor(path, "one")[0] == prior_offset
        assert {doc.message_uuid for doc in kernel.docs.values()} == {"u"}
        assert memory.trace_warnings == [TRACE_LAGGING_WARNING]
        log.append([_tool("memory", "m", "private recall")])
        await _steps(index)
        assert {doc.message_uuid for doc in kernel.docs.values()} == {"u", "a", "tool"}
        assert _cursor(path, "one")[0] == _history(store, "one").stat().st_size
        assert memory.trace_warnings == []
    finally:
        await index.close()


@pytest.mark.asyncio
async def test_rewind_copies_are_not_searchable_as_new_messages(tmp_path):
    store = FileSessionStore(tmp_path / "sessions")
    sid = "one"
    log = store.open_log(sid)
    user_text = "userheliodor"
    assistant_text = "assistantheliodor"
    original_ts = "2026-01-01T00:00:00+00:00"
    log.append(
        [
            _user("user", user_text, ts=original_ts),
            _assistant(
                "assistant",
                TextBlock(text=assistant_text),
                parent_uuid="user",
                ts=original_ts,
            ),
            _user(
                "discarded",
                "discardedheliodor",
                parent_uuid="assistant",
                ts=original_ts,
            ),
        ]
    )
    chain = TrackedList.load(log, Message)
    context = ContextManager(sid, chain, "", default_compactor())
    kernel = SQLiteKernel(tmp_path / "memory.db")
    memory = MemoryService(kernel, index_history=True)
    index = TraceIndexer(store, memory, kernel.trace_cursors(store.root))
    try:
        await _steps(index)
        originals = {
            text: await memory.browse(text=text) for text in (user_text, assistant_text)
        }
        assert context.rewind("discarded") == "discardedheliodor"
        assert context.rewind("assistant") == assistant_text
        assistant_copy, user_copy = list(log.iter_all())[-2:]
        assert [assistant_copy["role"], user_copy["role"]] == ["assistant", "user"]
        assert all(
            row["usage_boundary_uuid"] == row["uuid"]
            for row in (assistant_copy, user_copy)
        )
        since_rewind = (
            datetime.fromisoformat(assistant_copy["ts"]).astimezone().isoformat()
        )

        repeat = Message(role="user", content=user_text)
        context.add_message(repeat)
        await _steps(index)
        assert await memory.browse(text=assistant_text) == originals[assistant_text]
        assert (
            await memory.browse(text=assistant_text, since=since_rewind)
        ).items == []
        assert (
            await memory.browse(text=user_text, until=since_rewind)
            == originals[user_text]
        )
        recent = await memory.browse(text=user_text, since=since_rewind)
        (hit,) = recent.items
        assert hit.message_uuid == repeat.uuid
        assert hit.id != originals[user_text].items[0].id
        assert recent.warnings is None
        assert (await memory.browse(text="discardedheliodor")).items[
            0
        ].message_uuid == "discarded"
    finally:
        await index.close()
        await kernel.close()


@pytest.mark.asyncio
async def test_incremental_history_matches_cold_projection_after_relink(
    rig, monkeypatch
):
    store, kernel, _, _ = rig
    monkeypatch.setattr(trace, "_READ_LINES", 1)
    log = store.open_log("one")
    initial = [
        _user("u", "prior evidence " + "x" * 8300, workspace="/work"),
        _assistant(
            "a",
            TextBlock(text="answer"),
            _call("t"),
            parent_uuid="u",
            usage={"model": "m"},
        ),
        _tool("tool", "t", "paired evidence", False) | {"parent_uuid": "a"},
        _user("skipped", "evidence in discarded branch", parent_uuid="tool"),
    ]
    log.append(initial)
    index, memory = _index(rig)
    try:
        await _steps(index)
        ids = {coord: doc.id for coord, doc in kernel.docs.items()}
        log.append(
            [
                initial[2] | {"uuid": "rewind", "usage_boundary_uuid": "rewind"},
                _user(
                    "compact",
                    "synthetic summary",
                    sender="compaction",
                    unzip_last_uuid="u",
                ),
                initial[1] | {"uuid": "relinked-a", "parent_uuid": "compact"},
                initial[2] | {"uuid": "relinked-tool", "parent_uuid": "relinked-a"},
            ]
        )
        await _steps(index)
        assert {coord: kernel.docs[coord].id for coord in ids} == ids
        assert {doc.message_uuid for doc in kernel.docs.values()} == {
            "u",
            "a",
            "tool",
            "skipped",
            "relinked-a",
            "relinked-tool",
        }
        assert memory.trace_warnings == []
    finally:
        await index.close()

    cold_kernel = _Kernel()
    cold_cursor_kernel = SQLiteKernel(store.root.parent / "cold.db")
    cold_index, _ = _index((store, cold_kernel, None, cold_cursor_kernel))
    try:
        await _steps(cold_index)
        assert cold_kernel.docs.keys() == kernel.docs.keys()
        for coordinate, doc in kernel.docs.items():
            cold = cold_kernel.docs[coordinate]
            assert asdict(cold) | {"id": doc.id} == asdict(doc)
    finally:
        await cold_index.close()
        await cold_cursor_kernel.close()


@pytest.mark.asyncio
async def test_ambiguous_tool_ids_at_live_eof_still_release_valid_evidence(rig):
    store, kernel, path, _ = rig
    log = store.open_log("one")
    log.append(
        [
            _assistant(
                "a", TextBlock(text="visible"), _call("x"), _call("x"), _call("y")
            ),
            _tool("paired", "y", "usable result"),
        ]
    )
    index, memory = _index(rig)
    try:
        await _steps(index)
        assert not kernel.docs and _cursor(path, "one") is None
        assert memory.trace_warnings == [TRACE_LAGGING_WARNING]
        log.append(
            [
                _tool("x-first", "x", "ambiguous result"),
                _tool("x-second", "x", "ambiguous result"),
            ]
        )
        await _steps(index)
        assert {doc.message_uuid for doc in kernel.docs.values()} == {"a", "paired"}
        assert _cursor(path, "one")[:4] == (
            _history(store, "one").stat().st_size,
            0,
            0,
            4,
        )
        assert (
            len(memory.trace_warnings) == 1 and "4 条未配对" in memory.trace_warnings[0]
        )
    finally:
        await index.close()


@pytest.mark.asyncio
@pytest.mark.parametrize("external_change", ["replacement", "missing", "archive"])
async def test_pending_sqlite_batch_is_verified_across_restart(
    tmp_path, monkeypatch, external_change
):
    path = tmp_path / "memory.db"
    store = FileSessionStore(tmp_path / "sessions")
    sid = "first-batch"
    history_file = _history(store, sid)
    log = store.open_log(sid)
    kernel = SQLiteKernel(path)
    memory = MemoryService(kernel, index_history=True)
    index = TraceIndexer(store, memory, kernel.trace_cursors(store.root))
    if external_change == "replacement":
        log.append([_user("confirmed", "anchorheliodor")])
    try:
        await _steps(index)
        confirmed = history_file.read_bytes() if history_file.exists() else b""
        log.append([_user("old", "pendingheliodor"), _user("also-old", "pending tail")])
        original = history_file.read_bytes()
        save = index._cursors.save

        async def fail_checkpoint(session_id, cursor):
            if session_id == sid and not cursor.pending_offset:
                raise OSError("injected cursor failure")
            await save(session_id, cursor)

        with monkeypatch.context() as patch:
            patch.setattr(index._cursors, "save", fail_checkpoint)
            await _steps(index)
        (old,) = (await memory.browse(text="pendingheliodor")).items
        cursor = await index._cursors.load(sid)
        assert (cursor.offset, cursor.pending_offset) == (len(confirmed), len(original))
    finally:
        await index.close()
        await kernel.close()

    if external_change == "replacement":
        _replace_bytes(
            history_file,
            confirmed + _jsonl(_user("new", "replacementheliodor " + "x" * 300)),
        )
        assert history_file.stat().st_size > len(original)
    elif external_change == "missing":
        history_file.parent.rename(store.root.parent / "removed-first-batch")
    else:
        store.archive(sid)
        archived = store.root / ".archive" / sid / history_file.name
        archived.with_suffix(".jsonl.gz").write_bytes(
            gzip.compress(archived.read_bytes())
        )
        archived.unlink()

    kernel = SQLiteKernel(path)
    memory = MemoryService(kernel, index_history=True)
    index = TraceIndexer(store, memory, kernel.trace_cursors(store.root))
    try:
        await _step(index)
        await _steps(index)
        if external_change != "archive":
            cursor = await index._cursors.load(sid)
            assert cursor.paused and cursor.pending_offset == len(original)
            page = await memory.browse(session_id=sid)
            assert not page.items
            assert page.warnings and any(
                "已暂停" in warning for warning in page.warnings
            )
            with pytest.raises(MemoryNotFound):
                await memory.get(old.id)
            history_file.parent.mkdir(exist_ok=True)
            _replace_bytes(history_file, original)
            await _steps(index)
        cursor = await index._cursors.load(sid)
        assert (cursor.offset, cursor.pending_offset, cursor.paused) == (
            len(original),
            0,
            False,
        )
        assert (await memory.get(old.id)).message_uuid == "old"
        assert (await memory.browse(text="replacementheliodor")).items == []
        assert memory.trace_warnings == []
    finally:
        await index.close()
        await kernel.close()


@pytest.mark.asyncio
async def test_paused_source_recovers_after_append_restores_the_prefix(rig):
    store, kernel, path, _ = rig
    log = store.open_log("one")
    preserved = _user("original", "evidence")
    log.append([preserved])
    file = _history(store, "one")
    index, memory = _index(rig)
    try:
        await _steps(index)
        size = file.stat().st_size
        file.write_bytes(b"")
        await _steps(index)
        assert _cursor(path, "one")[:2] == (size, 1)
        log.append([preserved, _user("after", "more evidence")])
        await _steps(index)
        assert _cursor(path, "one")[:2] == (file.stat().st_size, 0)
        assert {doc.message_uuid for doc in kernel.docs.values()} == {
            "original",
            "after",
        }
        assert memory.trace_warnings == []
    finally:
        await index.close()
