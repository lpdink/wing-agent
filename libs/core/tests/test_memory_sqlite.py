import asyncio
import os
import random
import sqlite3
import threading
import time
from contextlib import closing
from dataclasses import replace

import pytest
import pytest_asyncio
import wing.memory.sqlite as storage
from wing.memory.analyzer import index_text, search_stages
from wing.memory.service import MemoryService
from wing.memory.sqlite import SQLiteKernel
from wing.memory.trace_cursor import TraceCounts, TraceCursor
from wing.memory.types import (
    SQLITE_MAX_INTEGER,
    Browse,
    BrowseOptions,
    Document,
    DreamNote,
    ExplicitNote,
    Filters,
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
    TraceIndexResult,
    TraceSegment,
    TraceState,
    timestamp_us,
)

TS = "2026-06-01T10:20:00.000001Z"


@pytest_asyncio.fixture
async def kernel(tmp_path):
    db = SQLiteKernel(tmp_path / "memory.db")
    try:
        yield db
    finally:
        await db.close()


def note(content="archive archive", *, summary="Note", ts=TS):
    return ExplicitNote(summary=summary, content=content, ts=ts)


def trace(
    content="archive archive",
    *,
    uuid="m1",
    segment=1,
    root="/history",
    session="s1",
    ts=None,
):
    return TraceSegment(
        history_root=root,
        session_id=session,
        message_uuid=uuid,
        segment=segment,
        content=content,
        ts=ts,
    )


async def page_ids(kernel, text=None, *, filters=Filters(), limit=5, offset=0):
    hits, more = await kernel.browse(
        Browse(text=text, filters=filters, page=PageWindow(limit=limit, offset=offset))
    )
    return [hit.id for hit in hits], more


def test_analyzer_splits_the_same_words_for_writes_and_queries():
    text = "归档会话HTTPServer2 FileMessageLog _commit_user_batch wing::store /api/session/aside"
    exact, words = index_text(None, text)
    assert exact.split() == [
        "ahttpserver2",
        "afilemessagelog",
        "u5f636f6d6d69745f757365725f6261746368",
        "u77696e673a3a73746f7265",
        "u2f6170692f73657373696f6e2f6173696465",
    ]
    assert words.split() == [
        "ue5bd92e6a1a3",
        "ue6a1a3e4bc9a",
        "ue4bc9ae8af9d",
        "ahttp",
        "aserver",
        "a2",
        "afile",
        "amessage",
        "alog",
        "acommit",
        "auser",
        "abatch",
        "awing",
        "astore",
        "aapi",
        "asession",
        "aaside",
    ]
    assert (
        search_stages("http server 2")[0].expression == '"a2" AND "ahttp" AND "aserver"'
    )
    assert search_stages("Straße")[0].words == frozenset({"astrasse"})


@pytest.mark.parametrize(
    "text",
    [
        "",
        "  \n",
        "！ 😀",
        "中",
        "x\0",
        "a\ud800",
        "q" * 513,
        " ".join(f"t{i}" for i in range(40)),
    ],
)
def test_invalid_search_text(text):
    with pytest.raises(InvalidMemory):
        search_stages(text)


@pytest.mark.asyncio
async def test_trace_reset_reports_scope_and_preserves_other_sources(kernel, tmp_path):
    explicit = await kernel.create(note("explicit evidence", summary="Explicit"))
    dream = await kernel.create(
        DreamNote(
            summary="Dream",
            content="dream evidence",
            ts=TS,
            session_id="s1",
            model_name="model",
            message_uuid="dream-1",
        )
    )
    root = str((tmp_path / "history").resolve())
    trace_doc = await kernel.index_trace(trace("trace evidence", root=root))
    cursors = kernel.trace_cursors(tmp_path / "history")
    await cursors.initialize()
    await cursors.save("s1", TraceCursor(offset=10, settled=True))

    assert await cursors.inspect("s1")
    assert await cursors.reset("s1") == (1, True)
    assert await cursors.reset("s1") == (0, False)
    assert await kernel.get(explicit.id) == explicit
    assert await kernel.get(dream.id) == dream
    assert await kernel.get(trace_doc.id) is None
    assert await page_ids(
        kernel, "trace evidence", filters=Filters(sources=frozenset({"trace"}))
    ) == ([], False)
    with closing(sqlite3.connect(tmp_path / "memory.db")) as conn:
        assert conn.execute(
            "SELECT rowid FROM memory_fts ORDER BY rowid"
        ).fetchall() == [
            (explicit.id,),
            (dream.id,),
        ]


@pytest.mark.asyncio
async def test_note_identity_restarts_and_never_reuses_deleted_ids(tmp_path):
    path = tmp_path / "special #?%" / "memory.db"
    unused = SQLiteKernel(path)
    await unused.close()
    assert not path.parent.exists()

    db = SQLiteKernel(path)
    kernel: MemoryKernel = db
    original = note("  第一段\n\tHTTPServer2\n", summary="原样保留")
    try:
        first, second = await asyncio.gather(
            kernel.create(original), kernel.create(original)
        )
        assert second.id > first.id > 0
        assert first.content == original.content
        assert second.ts == original.ts
        assert first.updated_at is None
        assert await page_ids(kernel, "http server 2") == ([first.id, second.id], False)
        assert await kernel.delete(second.id)
    finally:
        await db.close()
    await db.close()
    with pytest.raises(MemoryUnavailable, match="closed"):
        await kernel.create(original)

    with closing(sqlite3.connect(path)) as conn:
        assert conn.execute("PRAGMA journal_mode").fetchone() == ("wal",)
        assert conn.execute("SELECT id, rowid FROM memory_documents").fetchone() == (
            first.id,
            first.id,
        )
        assert conn.execute("SELECT rowid FROM memory_fts").fetchall() == [(first.id,)]
    assert path.stat().st_mode & 0o777 == 0o600
    assert path.parent.stat().st_mode & 0o777 == 0o700
    db = SQLiteKernel(path)
    try:
        assert await db.get(first.id) == first
        assert await db.get(second.id) is None
        assert await page_ids(db, "原样") == ([first.id], False)
        assert (await db.create(original)).id > second.id
    finally:
        await db.close()


@pytest.mark.asyncio
async def test_trace_replay_coordinates_are_unique_shared_and_immutable(
    kernel, tmp_path, caplog
):
    alternate = SQLiteKernel(tmp_path / "memory.db")
    entry = trace("private archive", ts="unknown time")
    try:
        one, two = await asyncio.gather(
            kernel.index_trace(entry), alternate.index_trace(entry)
        )
        assert one.id == two.id
        assert sorted((one.inserted, two.inserted)) == [False, True]
        assert await alternate.get(one.id) == Document(
            id=one.id,
            source="trace",
            summary=None,
            content=entry.content,
            ts=entry.ts,
            session_id=entry.session_id,
            message_uuid=entry.message_uuid,
            history_root=entry.history_root,
            segment=entry.segment,
        )
        for change in (
            {"content": "different private"},
            {"ts": None},
            {"model_name": "private model"},
            {"workspace": "/private workspace"},
        ):
            with pytest.raises(MemoryConflict, match="coordinates conflict") as exc:
                await alternate.index_trace(replace(entry, **change))
            assert "private" not in str(exc.value)
        assert "private" not in caplog.text
        for kwargs in (
            {"segment": 2},
            {"history_root": "/other"},
            {"session_id": "s2"},
            {"message_uuid": "m2"},
        ):
            created = await kernel.index_trace(replace(entry, **kwargs))
            assert created.inserted
            assert created.id > one.id
        assert await alternate.update(one.id + 99, Patch(content="nope")) is None
        assert not await kernel.delete(one.id + 99)
        for action in (
            kernel.update(one.id, Patch(content=entry.content)),
            alternate.delete(one.id),
        ):
            with pytest.raises(MemoryTraceReadOnly):
                await action
        assert await alternate.index_trace(entry) == TraceIndexResult(one.id, False)
        assert await page_ids(kernel, "different") == ([], False)
        assert (await kernel.create(note())).id == one.id + 5
    finally:
        await alternate.close()


@pytest.mark.asyncio
async def test_trace_coordinate_schema_rejects_null_duplicate_and_noninteger_values(
    kernel, tmp_path
):
    one = await kernel.index_trace(trace())
    with closing(sqlite3.connect(tmp_path / "memory.db", autocommit=True)) as conn:
        for invalid in [
            (None, "s1", "m1", 1, None),
            ("/history", None, "m1", 1, None),
            ("/history", "s1", None, 1, None),
            ("/history", "s1", "m1", None, None),
            ("/history", "s1", "m1", 0, None),
            ("/history", "s1", "m1", 1.5, None),
            ("/history", "s1", "m2", 1, "summary"),
            ("/history", "s1", "m1", 1, None),
        ]:
            with pytest.raises(sqlite3.IntegrityError):
                conn.execute(
                    """
                    INSERT INTO memory_documents (source, content, history_root, session_id, message_uuid, segment, summary)
                    VALUES ('trace', 'content', ?, ?, ?, ?, ?)
                    """,
                    invalid,
                )
        assert conn.execute("SELECT id, ts_us FROM memory_documents").fetchall() == [
            (one.id, None)
        ]


@pytest.mark.asyncio
async def test_partial_updates_preserve_origin_and_replace_old_postings(
    kernel, tmp_path
):
    alternate = SQLiteKernel(tmp_path / "memory.db")
    memory = MemoryService(kernel)
    original = DreamNote(
        summary="Oldtitle",
        content="Oldcontent",
        ts=TS,
        session_id="origin",
        workspace="/Root",
        model_name="model",
        message_uuid="message",
    )
    try:
        receipt = await memory.create_dream(original)
        a, b = await asyncio.gather(
            memory.update(receipt.id, summary="Newtitle"),
            alternate.update(receipt.id, Patch(content="Newcontent")),
        )
        assert a.updated_at is not None
        assert b is not None and b.updated_at is not None
        final = await alternate.get(receipt.id)
        assert final == Document(
            **receipt.model_dump(exclude={"updated_at"}),
            summary="Newtitle",
            content="Newcontent",
            updated_at=max(a.updated_at, b.updated_at),
        )
        assert await alternate.update(receipt.id, Patch(summary="Newtitle")) == final
        assert (await memory.browse()).items[0].updated_at == final.updated_at
        for word in ("Oldtitle", "Oldcontent"):
            assert await page_ids(kernel, word) == ([], False)
        for word in ("Newtitle", "Newcontent"):
            assert await page_ids(kernel, word) == ([receipt.id], False)
        assert await memory.delete(receipt.id) == receipt.id
        assert not await alternate.delete(receipt.id)
        assert await alternate.update(receipt.id, Patch(content="resurrected")) is None
        assert await page_ids(kernel, "Newcontent") == ([], False)
        with pytest.raises(MemoryNotFound):
            await memory.get(receipt.id)
    finally:
        await alternate.close()


@pytest.mark.asyncio
async def test_delete_and_update_race_leaves_no_postings(kernel, tmp_path):
    alternate = SQLiteKernel(tmp_path / "memory.db")
    try:
        original = await kernel.create(note("before"))
        updated, deleted = await asyncio.gather(
            alternate.update(original.id, Patch(content="after")),
            kernel.delete(original.id),
        )
        assert deleted
        assert updated is None or updated.content == "after"
        assert await kernel.get(original.id) is None
        assert await page_ids(kernel, "before after") == ([], False)
        with closing(sqlite3.connect(tmp_path / "memory.db")) as conn:
            assert conn.execute("SELECT rowid FROM memory_fts").fetchall() == []
    finally:
        await alternate.close()


@pytest.mark.asyncio
async def test_order_and_filters_use_original_instants_and_exact_metadata(kernel):
    memory = MemoryService(kernel, index_history=True)
    earlier = await kernel.create(note(ts="2026-06-01T18:20:00+08:00"))
    first = await memory.create_dream(
        DreamNote(
            content="archive",
            summary="same",
            ts=TS,
            session_id="s1",
            workspace="/Root",
            model_name="Model",
            message_uuid="m1",
        )
    )
    second = await memory.index_trace(
        replace(
            trace("archive", ts="2026-06-01T06:20:00.000001-04:00"),
            workspace="/Root",
            model_name="Model",
        )
    )
    third = await memory.index_trace(
        replace(
            trace("archive", segment=2, ts=TS), workspace="/Root", model_name="Model"
        )
    )
    later = await memory.create_dream(
        DreamNote(
            content="archive",
            summary="same",
            ts="2026-06-01T10:20:00.000002Z",
            session_id="s1",
            workspace="/root",
            model_name="Model",
            message_uuid="m1",
        )
    )
    unknown = await memory.index_trace(trace("archive", uuid="unknown", ts="bad"))
    assert await page_ids(kernel, limit=100) == (
        [later.id, third.id, second.id, first.id, earlier.id, unknown.id],
        False,
    )
    filters = BrowseOptions(
        sources=["dream", "trace"],
        session_id="s1",
        workspace="/Root",
        model_name="Model",
        message_uuid="m1",
        since="2026-06-01T18:20:00.000001+08:00",
        until="2026-06-01T10:20:00.000002Z",
    )
    filters["limit"] = 2
    page = await memory.browse(**filters)
    assert [hit.id for hit in page.items] == [third.id, second.id]
    assert page.next_offset == 2
    filters["offset"] = 2
    assert [hit.id for hit in (await memory.browse(**filters)).items] == [first.id]
    filters.update(text="archive", limit=5, offset=0)
    assert {hit.id for hit in (await memory.browse(**filters)).items} == {
        first.id,
        second.id,
        third.id,
    }
    assert await page_ids(kernel, offset=SQLITE_MAX_INTEGER) == ([], False)
    assert await page_ids(kernel, "archive same", offset=SQLITE_MAX_INTEGER) == (
        [],
        False,
    )
    assert await page_ids(kernel, "𠀀 missing") == ([], False)
    with pytest.raises(InvalidMemory, match="No searchable words"):
        await page_ids(kernel, "𠀀")


@pytest.mark.asyncio
async def test_local_history_time_uses_first_overlap_and_keeps_raw_text(
    kernel, monkeypatch
):
    previous_tz = os.environ.get("TZ")
    raw = "2026-11-01T01:30:00"
    try:
        monkeypatch.setenv("TZ", "EST5EDT,M3.2.0,M11.1.0")
        time.tzset()
        entry = await kernel.index_trace(trace(ts=raw))
    finally:
        if previous_tz is None:
            monkeypatch.delenv("TZ")
        else:
            monkeypatch.setenv("TZ", previous_tz)
        time.tzset()
    assert (await kernel.get(entry.id)).ts == raw
    start = timestamp_us("2026-11-01T05:30:00Z")
    assert start is not None
    assert await page_ids(
        kernel, filters=Filters(since_us=start, until_us=start + 1)
    ) == ([entry.id], False)
    assert await kernel.index_trace(trace(ts=raw)) == TraceIndexResult(entry.id, False)
    assert await page_ids(
        kernel, filters=Filters(since_us=start, until_us=start + 1)
    ) == ([entry.id], False)


@pytest.mark.parametrize(("paused", "count"), [(False, 136), (True, 136), (True, 420)])
@pytest.mark.asyncio
async def test_search_stages_match_full_ranked_reference(
    kernel, tmp_path, paused, count
):
    rng = random.Random(441)
    phrases = (
        "gzip gzip gzip",
        "gzip history jsonl gz",
        "gzip history.jsonl.gz",
        "history.jsonl.gz",
        "归档会话 gzip",
        "other",
    )
    cursors = kernel.trace_cursors(tmp_path / "paused")
    paused_root, _, _ = await cursors.initialize()
    expected_text = dict()
    for n in range(count):
        content = rng.choice(phrases)
        workspace = rng.choice(("/A", "/B", None))
        ts = rng.choice(
            (TS, "2026-06-01T06:20:00.000001-04:00", "2026-05-01T10:20:00Z")
        )
        if n % 3 == 0:
            entry = await kernel.create(
                replace(note(content, ts=ts), workspace=workspace)
            )
        elif n % 3 == 1:
            entry = await kernel.create(
                DreamNote(
                    summary="Note",
                    content=content,
                    ts=ts,
                    session_id="s1",
                    model_name="Model",
                    message_uuid=f"m{n}",
                    workspace=workspace,
                )
            )
        else:
            indexed = await kernel.index_trace(
                replace(
                    trace(
                        content,
                        uuid=f"m{n}",
                        ts=rng.choice((ts, "unknown")),
                        root=paused_root if n % 2 else "/history",
                    ),
                    workspace=workspace,
                )
            )
            entry = await kernel.get(indexed.id)
        expected_text[entry.id] = entry
    await cursors.save("s1", TraceCursor(paused=paused))
    with closing(sqlite3.connect(tmp_path / "memory.db")) as conn:
        for query in (
            "gzip history.jsonl.gz",
            "归档会话 gzip",
            "gzip",
            '"gzip" OR (other*)',
            "absent",
        ):
            for filters in (
                Filters(),
                Filters(workspace="/A"),
                Filters(
                    sources=frozenset({"trace", "dream"}),
                    session_id="s1",
                    since_us=timestamp_us(TS),
                ),
            ):
                ordered = []
                seen = set()
                for stage in search_stages(query):
                    ranked = conn.execute(
                        "SELECT rowid, bm25(memory_fts) FROM memory_fts WHERE memory_fts MATCH ?",
                        (stage.expression,),
                    ).fetchall()
                    ranked.sort(
                        key=lambda row: (
                            row[1],
                            ("explicit", "dream", "trace").index(
                                expected_text[row[0]].source
                            ),
                            -(
                                timestamp_us(expected_text[row[0]].ts, historical=True)
                                or -(10**30)
                            ),
                            row[0],
                        )
                    )
                    for id, _score in ranked:
                        doc = expected_text[id]
                        if (
                            id in seen
                            or doc.source not in filters.sources
                            or paused
                            and (doc.history_root, doc.session_id)
                            == (paused_root, "s1")
                            or filters.workspace is not None
                            and filters.workspace != doc.workspace
                            or filters.session_id is not None
                            and filters.session_id != doc.session_id
                            or filters.since_us is not None
                            and (timestamp_us(doc.ts, historical=True) or -(10**30))
                            < filters.since_us
                        ):
                            continue
                        ordered.append(id)
                        seen.add(id)
                for limit in (1, 5, 100):
                    for offset in {
                        0,
                        1,
                        3,
                        17,
                        57,
                        max(len(ordered) - 1, 0),
                        len(ordered),
                        len(ordered) + 1,
                    }:
                        assert await page_ids(
                            kernel, query, filters=filters, limit=limit, offset=offset
                        ) == (
                            ordered[offset : offset + limit],
                            offset + limit < len(ordered),
                        ), (query, filters, limit, offset)


@pytest.mark.parametrize(
    ("query", "decoy"),
    [
        ("--session-id", "--session-ids session_id session id"),
        ("C++", "C C#"),
        ("foo.py", "foo_test.py foo py foo.py.bak"),
        (".gitignore", "gitignore ./gitignore .gitignore.bak"),
        ("./.gitignore", "gitignore .gitignore ./gitignore"),
        ("/repo/.gitignore", "/repo/gitignore /repo/.gitignore.bak"),
        ("wing::store", "wing store wing::stores"),
        ("/api/session/aside", "api session aside /api/session/asides"),
    ],
)
@pytest.mark.asyncio
async def test_punctuated_code_is_exact(kernel, query, decoy):
    await kernel.create(note(decoy))
    actual = await kernel.index_trace(trace(f"An example ({query})"))
    assert await page_ids(kernel, query) == ([actual.id], False)


@pytest.mark.parametrize(
    "query", ["归档会话", "--session-id", "http server 2", "größe 2", "httpübergröße2"]
)
@pytest.mark.asyncio
async def test_trace_excerpt_centers_match_and_does_not_project_lookahead(
    kernel, monkeypatch, query
):
    text = (
        "Bash · failed\n"
        + "early filler " * 40
        + "归档会话HTTPServer2 --session-id HTTPÜberGröße2"
        + " late filler" * 40
    )
    for n in range(2):
        await kernel.index_trace(trace(text, segment=n + 1))
    real_excerpt = storage.trace_excerpt
    projected = []

    def count_excerpt(content, stage):
        projected.append(content)
        return real_excerpt(content, stage)

    monkeypatch.setattr(storage, "trace_excerpt", count_excerpt)
    [hit], more = await kernel.browse(Browse(text=query, page=PageWindow(limit=1)))
    assert more
    assert projected == [text]
    assert hit.summary.startswith("Bash · failed · …")
    assert hit.summary.endswith("…")
    assert "归档会话HTTPServer2 --session-id HTTPÜberGröße2" in hit.summary
    assert len(hit.summary) <= 240
    assert (await kernel.get(hit.id)).content == text
    listed, _ = await kernel.browse(Browse())
    assert all(item.summary.startswith("Bash · failed\n") for item in listed)
    assert projected == [text]


@pytest.mark.asyncio
async def test_paused_source_visibility_and_rebuild_are_scoped_to_root_and_session(
    kernel, tmp_path, monkeypatch
):
    first = kernel.trace_cursors(tmp_path / "work" / ".." / "history")
    other = kernel.trace_cursors(tmp_path / "other")
    assert await kernel.trace_state() == TraceState(False, False)
    for operation in (
        first.load("s1"),
        first.session_ids("", 2),
        first.save("s1", TraceCursor(paused=True)),
        first.reset("s1"),
    ):
        with pytest.raises(MemoryUnavailable, match="Initialize"):
            await operation
    assert await kernel.trace_state() == TraceState(False, False)
    root, paused, counts = await first.initialize()
    assert root == str(tmp_path / "history")
    assert paused == set()
    assert counts == TraceCounts()
    other_root, _, _ = await other.initialize()
    note_receipt = await MemoryService(kernel).create(
        summary="note",
        content="shared",
        origin=Origin(session_id="s1", model_name="model"),
    )
    original = trace("shared oldword", root=root, ts=TS)
    a = await kernel.index_trace(original)
    b = await kernel.index_trace(replace(original, segment=2))
    c = await kernel.index_trace(trace("shared", root=other_root, ts=TS))
    d = await kernel.index_trace(trace("shared", root=root, session="s2", ts=TS))
    checkpoint = TraceCursor(
        offset=14, prefix=b"old", lineage="one", settled=True, counts=TraceCounts(bad=1)
    )
    await first.save("s1", checkpoint)
    await first.save("s2", checkpoint)
    await other.save("s1", checkpoint)
    await first.save("s1", replace(checkpoint, paused=True, rejected_version="two"))
    await first.save("s0", TraceCursor(paused=True))
    await first.save("s3", TraceCursor(settled=True))
    assert await first.session_ids("", 2) == ["s0", "s1"]
    assert await first.session_ids("s1", 2) == ["s2"]
    assert (await first.initialize())[1:] == ({"s0", "s1"}, TraceCounts(bad=2))
    assert await kernel.trace_state() == TraceState(True, True)
    assert await kernel.get(a.id) is None
    assert await kernel.get(b.id) is None
    assert await kernel.get(c.id) is not None
    with pytest.raises(MemoryTraceReadOnly):
        await kernel.delete(a.id)
    memory = MemoryService(kernel, index_history=False)
    for text in (None, "shared"):
        opts = BrowseOptions(sources=["trace"], limit=2)
        if text is not None:
            opts["text"] = text
        page = await memory.browse(**opts)
        assert {hit.id for hit in page.items} == {c.id, d.id}
        assert page.next_offset is None
        assert page.warnings and len(page.warnings) == 2
    assert (await memory.browse(sources=["explicit"])).warnings is None

    await first.save("s1", checkpoint)
    assert (await kernel.get(a.id)).id == a.id
    assert await kernel.index_trace(original) == TraceIndexResult(a.id, False)
    await first.save("s1", replace(checkpoint, paused=True))
    delete_terms = storage._delete_terms

    def fail_second(conn, id, summary, content, *, analyzer=None):
        delete_terms(conn, id, summary, content, analyzer=analyzer)
        if id == b.id:
            raise sqlite3.OperationalError("private reset fault")

    with monkeypatch.context() as patch:
        patch.setattr(storage, "_delete_terms", fail_second)
        with pytest.raises(
            MemoryUnavailable, match=r"^Memory storage is unavailable\.$"
        ):
            await first.reset("s1")
    assert (await first.load("s1")).paused
    with closing(sqlite3.connect(tmp_path / "memory.db")) as conn:
        assert conn.execute(
            "SELECT rowid FROM memory_fts WHERE memory_fts MATCH 'aoldword' ORDER BY rowid"
        ).fetchall() == [(a.id,), (b.id,)]
    await first.reset("s1")
    await first.reset("s1")
    assert await first.load("s1") == TraceCursor()
    assert await first.load("s2") == checkpoint
    assert await other.load("s1") == checkpoint
    assert (await first.initialize())[1:] == ({"s0"}, TraceCounts(bad=1))
    assert await kernel.get(note_receipt.id) is not None
    assert await kernel.get(c.id) is not None
    assert await kernel.get(d.id) is not None
    assert await page_ids(kernel, "oldword") == ([], False)
    rebuilt = await kernel.index_trace(replace(original, content="shared newword"))
    assert rebuilt.inserted and rebuilt.id > max(a.id, b.id, c.id, d.id)
    assert await page_ids(kernel, "newword") == ([rebuilt.id], False)


@pytest.mark.asyncio
async def test_pending_trace_batch_survives_reopen_and_is_discoverable_at_zero_offset(
    kernel, tmp_path
):
    root_path = tmp_path / "history"
    cursors = kernel.trace_cursors(root_path)
    root, _, _ = await cursors.initialize()
    guard = TraceCursor(pending_offset=21, pending_prefix=b"\x00batch-prefix\xff")
    await cursors.save("s0", TraceCursor(settled=True))
    await cursors.save("s1", TraceCursor(offset=3, prefix=b"confirmed"))
    await cursors.save("s2", guard)
    entry = await kernel.index_trace(trace("indexed", root=root, session="s2"))
    await kernel.close()

    reopened = SQLiteKernel(tmp_path / "memory.db")
    try:
        cursors = reopened.trace_cursors(root_path)
        assert await cursors.initialize() == (root, set(), TraceCounts())
        assert await cursors.session_ids("", 1) == ["s1"]
        assert await cursors.session_ids("s1", 1) == ["s2"]
        assert await cursors.session_ids("s2", 1) == []
        pending = await cursors.load("s2")
        assert pending == guard
        await cursors.save(
            "s2", replace(pending, paused=True, rejected_version="changed")
        )
        paused = await cursors.load("s2")
        assert paused.pending_offset == guard.pending_offset
        assert paused.pending_prefix == guard.pending_prefix
        assert await reopened.get(entry.id) is None
        confirmed = TraceCursor(
            offset=guard.pending_offset,
            prefix=guard.pending_prefix,
            settled=True,
            counts=TraceCounts(model_known=1, model_total=1),
        )
        await cursors.save("s2", confirmed)
        assert await cursors.load("s2") == confirmed
        assert await reopened.get(entry.id) is not None
        await cursors.save(
            "s2", replace(confirmed, pending_offset=35, pending_prefix=b"next")
        )
        await cursors.reset("s2")
        assert await cursors.load("s2") == TraceCursor()
        assert await cursors.session_ids("", 10) == ["s1"]
    finally:
        await reopened.close()


@pytest.mark.asyncio
async def test_paused_trace_still_contributes_to_global_bm25(kernel, tmp_path):
    a = await kernel.create(note("alpha alpha beta"))
    b = await kernel.create(note("alpha beta beta"))
    assert await page_ids(kernel, "alpha beta", limit=1) == ([a.id], True)
    cursors = kernel.trace_cursors(tmp_path / "history")
    root, _, _ = await cursors.initialize()
    await cursors.save("s1", TraceCursor(paused=True))
    for index in range(20):
        await kernel.index_trace(trace("alpha", root=root, segment=index + 1))
    assert await page_ids(kernel, "alpha beta", limit=1) == ([b.id], True)
    assert await page_ids(kernel, "alpha beta") == ([b.id, a.id], False)


def patch_connections(monkeypatch, factory):
    connect = sqlite3.connect
    monkeypatch.setattr(
        sqlite3, "connect", lambda *args, **kw: connect(*args, **kw, factory=factory)
    )


@pytest.mark.parametrize(
    "fault", ["UPDATE memory_documents", "INSERT INTO memory_fts(rowid", "COMMIT"]
)
@pytest.mark.asyncio
async def test_update_fault_rolls_back_at_every_write_boundary(
    kernel, monkeypatch, fault
):
    fail = False

    class FaultConnection(sqlite3.Connection):
        def execute(self, sql, parameters=()):
            if fail and sql.startswith(fault):
                error = sqlite3.OperationalError("private failure")
                if fault == "COMMIT":
                    error.sqlite_errorcode = sqlite3.SQLITE_BUSY
                raise error
            return super().execute(sql, parameters)

    patch_connections(monkeypatch, FaultConnection)
    original = await kernel.create(note("oldcontent"))
    fail = True
    expected = MemoryBusy if fault == "COMMIT" else MemoryUnavailable
    with pytest.raises(expected) as raised:
        await kernel.update(original.id, Patch(content="newcontent"))
    if fault == "COMMIT":
        assert str(raised.value) == "Memory storage is busy."
    else:
        assert type(raised.value) is MemoryUnavailable
    assert await kernel.get(original.id) == original
    assert await page_ids(kernel, "oldcontent") == ([original.id], False)
    assert await page_ids(kernel, "newcontent") == ([], False)
    fail = False
    assert (
        await kernel.update(original.id, Patch(content="newcontent"))
    ).content == "newcontent"


@pytest.mark.parametrize("commit_executed", [True, False])
@pytest.mark.asyncio
async def test_create_reports_unconfirmed_commit_and_recovers(
    kernel, monkeypatch, commit_executed
):
    fault = False

    class FaultConnection(sqlite3.Connection):
        def execute(self, sql, parameters=()):
            if fault and sql == "COMMIT":
                if commit_executed:
                    super().execute(sql, parameters)
                raise sqlite3.OperationalError("private commit fault")
            if fault and not commit_executed and sql == "ROLLBACK":
                raise sqlite3.OperationalError("private rollback fault")
            return super().execute(sql, parameters)

    patch_connections(monkeypatch, FaultConnection)
    memory = MemoryService(kernel)
    assert (await memory.browse()).items == []
    fault = True
    with pytest.raises(
        MemoryWriteUnconfirmed, match="may have committed.*before retrying"
    ):
        await memory.create(summary="Note", content="firsttoken")
    fault = False

    matches = (await memory.browse(text="firsttoken")).items
    assert [hit.id for hit in matches] == ([1] if commit_executed else [])
    recovered = await memory.create(summary="Note", content="latertoken")
    assert recovered.id == (2 if commit_executed else 1)
    assert await page_ids(kernel, "latertoken") == ([recovered.id], False)


@pytest.mark.asyncio
async def test_create_index_failure_keeps_documents_and_terms_empty(
    kernel, tmp_path, monkeypatch
):
    with monkeypatch.context() as patch:
        patch.setattr(storage, "index_text", lambda *_: ("\ud800", "invalid"))
        with pytest.raises(
            MemoryUnavailable, match=r"^Memory storage is unavailable\.$"
        ) as error:
            await kernel.create(note("private payload"))
        assert error.value.__suppress_context__
    with closing(sqlite3.connect(tmp_path / "memory.db")) as conn:
        assert conn.execute("SELECT id FROM memory_documents").fetchall() == []
        assert conn.execute("SELECT rowid FROM memory_fts").fetchall() == []
    assert (await kernel.create(note())).id == 1


@pytest.mark.asyncio
async def test_search_stages_and_page_projection_share_a_snapshot(
    kernel, tmp_path, monkeypatch
):
    original = await kernel.create(note("gzip history.jsonl.gz"))
    cursors = kernel.trace_cursors(tmp_path / "history")
    root, _, _ = await cursors.initialize()
    trace_hit = await kernel.index_trace(trace("gzip history jsonl gz", root=root))
    request = Browse(text="gzip history.jsonl.gz")
    old_hits, _ = await kernel.browse(request)
    assert [hit.id for hit in old_hits] == [original.id, trace_hit.id]
    gate = threading.Event()
    release = threading.Event()
    stage = search_stages("gzip history.jsonl.gz")[1]

    class GateConnection(sqlite3.Connection):
        def execute(self, sql, parameters=()):
            if "ORDER BY bm25" in sql and parameters[:1] == (stage.expression,):
                gate.set()
                assert release.wait(5)
            return super().execute(sql, parameters)

    patch_connections(monkeypatch, GateConnection)
    search = asyncio.create_task(kernel.browse(request))
    try:
        assert await asyncio.to_thread(gate.wait, 5)
        later = await kernel.create(note("gzip history jsonl gz"))
        await kernel.update(original.id, Patch(summary="Changed"))
        await cursors.save("s1", TraceCursor(paused=True))
    finally:
        release.set()
    assert await search == (old_hits, False)
    hits, more = await kernel.browse(request)
    assert not more
    assert [(hit.id, hit.summary) for hit in hits] == [
        (original.id, "Changed"),
        (later.id, "Note"),
    ]


@pytest.mark.parametrize("text", [None, "archive"])
@pytest.mark.asyncio
async def test_pause_probe_and_first_page_share_a_snapshot(
    kernel, tmp_path, monkeypatch, text
):
    cursors = kernel.trace_cursors(tmp_path / "history")
    root, _, _ = await cursors.initialize()
    original = trace(root=root, ts=TS)
    latest = await kernel.index_trace(original)
    await kernel.index_trace(replace(original, segment=2, ts=None))
    gate = threading.Event()
    release = threading.Event()

    class GateConnection(sqlite3.Connection):
        def execute(self, sql, parameters=()):
            cursor = super().execute(sql, parameters)
            if sql == storage._PAUSED_TRACE_IDS:
                assert cursor.fetchone() is None
                gate.set()
                assert release.wait(5)
            return cursor

    with monkeypatch.context() as patch:
        patch_connections(patch, GateConnection)
        read = asyncio.create_task(page_ids(kernel, text, limit=1))
        try:
            assert await asyncio.to_thread(gate.wait, 5)
            await kernel.index_trace(
                replace(original, segment=3, ts="2026-07-01T00:00:00Z")
            )
            await cursors.save("s1", TraceCursor(paused=True))
        finally:
            release.set()
        assert await read == ([latest.id], True)
    assert await page_ids(kernel, text, limit=1) == ([], False)


@pytest.mark.asyncio
async def test_browse_uses_covering_indexes_with_small_pauses(
    kernel, tmp_path, monkeypatch
):
    cursors = kernel.trace_cursors(tmp_path / "unrelated")
    paused_root, _, _ = await cursors.initialize()
    await cursors.save("s1", TraceCursor(paused=True))
    entry = replace(trace(ts=TS), workspace="/work")
    visible = await kernel.index_trace(entry)
    statements = []

    class TracedConnection(sqlite3.Connection):
        def __init__(self, *args, **kwargs):
            super().__init__(*args, **kwargs)
            self.set_trace_callback(statements.append)

    with closing(sqlite3.connect(tmp_path / "memory.db")) as db:
        patch_connections(monkeypatch, TracedConnection)

        def plan_for(prefix):
            (sql,) = [stmt for stmt in statements if stmt.lstrip().startswith(prefix)]
            return [detail for *_, detail in db.execute(f"EXPLAIN QUERY PLAN {sql}")]

        for filters, index in (
            (Filters(), "time"),
            (Filters(session_id="s1"), "session"),
            (Filters(workspace="/work"), "workspace"),
            (Filters(sources=frozenset({"trace"})), "source"),
        ):
            statements.clear()
            assert await page_ids(kernel, filters=filters) == ([visible.id], False)
            plan = plan_for("SELECT d.id")
            assert any(f"COVERING INDEX memory_document_{index}" in row for row in plan)
            assert all("TEMP B-TREE" not in row for row in plan)
            pause_plan = plan_for("SELECT paused.id")
            assert any(
                "COVERING INDEX trace_cursor_paused" in row for row in pause_plan
            )
            assert any(
                "COVERING INDEX memory_trace_origin" in row for row in pause_plan
            )

        await kernel.index_trace(replace(entry, history_root=paused_root))
        statements.clear()
        assert await page_ids(kernel, "archive") == ([visible.id], False)
        assert any(
            "COVERING INDEX memory_document_rank" in row
            for row in plan_for("SELECT d.id")
        )


@pytest.mark.asyncio
async def test_cancelled_update_drains_and_uncommitted_terms_remain_invisible(
    kernel, tmp_path, monkeypatch
):
    original = await kernel.create(note("before"))
    gate = threading.Event()
    release = threading.Event()
    real_index = storage.index_text

    def blocked_index(summary, content):
        if content == "after":
            gate.set()
            assert release.wait(5)
        return real_index(summary, content)

    monkeypatch.setattr(storage, "index_text", blocked_index)
    update = asyncio.create_task(kernel.update(original.id, Patch(content="after")))
    try:
        assert await asyncio.to_thread(gate.wait, 5)
        update.cancel()
        with pytest.raises(asyncio.CancelledError):
            await update
        assert await asyncio.wait_for(kernel.get(original.id), 1) == original
        assert await page_ids(kernel, "before") == ([original.id], False)
        assert await page_ids(kernel, "after") == ([], False)
        close = asyncio.create_task(kernel.close())
        await asyncio.sleep(0)
        assert not close.done()
        with pytest.raises(MemoryUnavailable, match="closed"):
            await kernel.get(original.id)
        close.cancel()
        with pytest.raises(asyncio.CancelledError):
            await close
    finally:
        release.set()
        await kernel.close()

    db = SQLiteKernel(tmp_path / "memory.db")
    try:
        assert await page_ids(db, "before") == ([], False)
        assert await page_ids(db, "after") == ([original.id], False)
    finally:
        await db.close()


@pytest.mark.asyncio
async def test_storage_failure_and_recovery(tmp_path):
    path = tmp_path / "sensitive-location" / "memory.db"
    path.parent.write_text("private ancestor")
    db = SQLiteKernel(path)
    try:
        with pytest.raises(
            MemoryUnavailable, match=r"^Memory storage is unavailable\.$"
        ):
            await db.browse(Browse())
        path.parent.unlink()
        assert await db.browse(Browse()) == ([], False)
    finally:
        await db.close()


@pytest.mark.parametrize("suffix", ["", "-wal", "-shm", "-journal"])
@pytest.mark.asyncio
async def test_storage_rejects_nonregular_database_files(tmp_path, suffix):
    target = tmp_path / "secret"
    target.write_text("private")
    path = tmp_path / "memory.db"
    (tmp_path / f"memory.db{suffix}").symlink_to(target)
    db = SQLiteKernel(path)
    try:
        with pytest.raises(
            MemoryUnavailable, match=r"^Memory storage is unavailable\.$"
        ):
            await db.browse(Browse())
        assert target.read_text() == "private"
    finally:
        await db.close()


@pytest.mark.asyncio
async def test_writer_lock_is_busy_but_cold_readers_keep_the_committed_wal_view(
    kernel, tmp_path, monkeypatch
):
    monkeypatch.setattr(storage, "_BUSY_SECONDS", 0.05)
    path = tmp_path / "memory.db"
    original = await kernel.create(note("before"))
    reader = SQLiteKernel(path)
    try:
        with closing(sqlite3.connect(path)) as conn:
            conn.execute("BEGIN IMMEDIATE")
            conn.execute("UPDATE memory_documents SET content = 'uncommitted'")
            pending = asyncio.create_task(kernel.create(note("after")))
            assert await reader.get(original.id) == original
            assert await page_ids(reader, "before") == ([original.id], False)
            with pytest.raises(MemoryBusy, match="Memory storage is busy"):
                await pending
            conn.rollback()
        assert await page_ids(kernel, "after") == ([], False)
        assert (await kernel.create(note("after"))).id > original.id
    finally:
        await reader.close()


@pytest.mark.parametrize("keep_busy", [True, False])
@pytest.mark.asyncio
async def test_wal_upgrade_retries_busy_until_its_deadline(
    kernel, monkeypatch, keep_busy
):
    monkeypatch.setattr(storage, "_BUSY_SECONDS", 0.05)
    attempts = 0

    class BusyConnection(sqlite3.Connection):
        def execute(self, sql, parameters=()):
            nonlocal attempts
            if sql == "PRAGMA journal_mode = WAL":
                attempts += 1
                if keep_busy or attempts == 1:
                    error = sqlite3.OperationalError("private lock details")
                    error.sqlite_errorcode = sqlite3.SQLITE_BUSY
                    raise error
            return super().execute(sql, parameters)

    patch_connections(monkeypatch, BusyConnection)
    if keep_busy:
        with pytest.raises(MemoryBusy, match=r"^Memory storage is busy\.$"):
            await kernel.create(note())
    else:
        document = await kernel.create(note())
        assert await kernel.get(document.id) == document
    assert attempts >= 2


@pytest.mark.asyncio
async def test_invalid_path_is_reported_as_storage_failure(tmp_path):
    db = SQLiteKernel(tmp_path / "private\0file")
    try:
        with pytest.raises(
            MemoryUnavailable, match=r"^Memory storage path is invalid\.$"
        ):
            await db.get(1)
    finally:
        await db.close()


@pytest.mark.parametrize(
    ("drop", "replacement"),
    [
        ("DROP TABLE memory_fts", None),
        ("DROP TABLE memory_fts", "CREATE TABLE memory_fts (exact, words)"),
        (
            "DROP TABLE memory_fts",
            "CREATE VIRTUAL TABLE memory_fts USING fts5(exact, words)",
        ),
        (
            "DROP INDEX memory_document_rank",
            "CREATE INDEX memory_document_rank ON memory_documents "
            "(id, source, ts_us, session_id, workspace, model_name, message_uuid, history_root)",
        ),
    ],
)
@pytest.mark.asyncio
async def test_incompatible_schema_keeps_originals(kernel, tmp_path, drop, replacement):
    path = tmp_path / "memory.db"
    original = await kernel.create(note("recoverable raw content"))
    await kernel.close()
    with closing(sqlite3.connect(path)) as conn:
        conn.execute(drop)
        if replacement is not None:
            conn.execute(replacement)
    reopened = SQLiteKernel(path)
    try:
        with pytest.raises(MemorySchemaError, match="schema is incompatible"):
            await reopened.create(note())
        with pytest.raises(
            MemorySchemaError, match="Stop the gateway, back up the entire"
        ):
            await MemoryService(reopened).browse()
        with closing(sqlite3.connect(path)) as conn:
            assert conn.execute("SELECT content FROM memory_documents").fetchall() == [
                (original.content,)
            ]
    finally:
        await reopened.close()


@pytest.mark.asyncio
async def test_legacy_schema_is_diagnosed_before_enabling_wal(tmp_path):
    path = tmp_path / "memory.db"
    with closing(sqlite3.connect(path, autocommit=True)) as conn:
        conn.execute(
            "CREATE TABLE memory_documents (rowid INTEGER PRIMARY KEY, id TEXT NOT NULL UNIQUE, content TEXT)"
        )
        conn.execute(
            "INSERT INTO memory_documents(id, content) VALUES('legacy', 'kept')"
        )
    db = SQLiteKernel(path)
    try:
        with pytest.raises(MemorySchemaError):
            await db.trace_state()
        with closing(sqlite3.connect(path)) as conn:
            assert conn.execute("PRAGMA journal_mode").fetchone() == ("delete",)
            assert conn.execute(
                "SELECT id, content FROM memory_documents"
            ).fetchall() == [("legacy", "kept")]
    finally:
        await db.close()


@pytest.mark.asyncio
async def test_fts_rebuild_keeps_documents_sequence_and_cursors(
    kernel, tmp_path, monkeypatch
):
    path = tmp_path / "memory.db"
    cursors = kernel.trace_cursors(tmp_path / "history")
    root, _, _ = await cursors.initialize()
    await cursors.save("s1", TraceCursor(offset=10))
    original = await kernel.create(note("newwords"))
    entry = await kernel.index_trace(trace("newwords", root=root))
    await kernel.close()
    previous_fingerprint = storage._INDEX_VERSION ^ 0x10000
    with closing(sqlite3.connect(path, autocommit=True)) as conn:
        conn.execute(f"PRAGMA user_version = {previous_fingerprint}")
        conn.execute("INSERT INTO memory_fts(memory_fts) VALUES ('delete-all')")
        for id in (original.id, entry.id):
            conn.execute(
                "INSERT INTO memory_fts(rowid, exact, words) VALUES (?, 'aoldwords', '')",
                (id,),
            )

    db = SQLiteKernel(path)
    index = storage.index_text

    def fail_trace(summary, content):
        if summary is None:
            return "\ud800", "invalid"
        return index(summary, content)

    try:
        with monkeypatch.context() as patch:
            patch.setattr(storage, "index_text", fail_trace)
            with pytest.raises(MemoryUnavailable):
                await db.browse(Browse())
        with closing(sqlite3.connect(path)) as conn:
            assert conn.execute("PRAGMA user_version").fetchone() == (
                previous_fingerprint,
            )
            assert conn.execute(
                "SELECT rowid FROM memory_fts WHERE memory_fts MATCH 'aoldwords' ORDER BY rowid"
            ).fetchall() == [(original.id,), (entry.id,)]
        assert await db.get(original.id) == original
        assert await page_ids(db, "oldwords") == ([], False)
        assert set((await page_ids(db, "newwords"))[0]) == {original.id, entry.id}
        cursors = db.trace_cursors(tmp_path / "history")
        await cursors.initialize()
        assert await cursors.load("s1") == TraceCursor(offset=10)
        updated = await db.update(original.id, Patch(content="updatedword"))
        assert updated is not None and updated.content == "updatedword"
        assert await page_ids(db, "updatedword") == ([original.id], False)
        assert await db.delete(original.id)
        await cursors.reset("s1")
        assert await cursors.load("s1") == TraceCursor()
        assert await page_ids(db, "newwords") == ([], False)
        assert await page_ids(db, "updatedword") == ([], False)
        assert (await db.create(note())).id == entry.id + 1
        with closing(sqlite3.connect(path)) as conn:
            assert conn.execute("PRAGMA user_version").fetchone() == (
                storage._INDEX_VERSION,
            )
    finally:
        await db.close()


@pytest.mark.asyncio
async def test_open_old_tokenizer_cannot_write_or_search_after_fts_rebuild(
    kernel, tmp_path, monkeypatch
):
    path = tmp_path / "memory.db"
    history = tmp_path / "history"
    old_fingerprint = storage._INDEX_VERSION ^ 0x10000

    def old_terms(summary, content):
        return f"alegacy{content}", ""

    with monkeypatch.context() as old:
        old.setattr(storage, "_INDEX_VERSION", old_fingerprint)
        old.setattr(storage, "index_text", old_terms)
        old_kernel = SQLiteKernel(path)
        old_cursor = old_kernel.trace_cursors(history)
        root, _, _ = await old_cursor.initialize()
        original = await old_kernel.create(note("alpha"))
        segment = trace("tracealpha", root=root)
        entry = await old_kernel.index_trace(segment)
        checkpoint = TraceCursor(offset=10, prefix=b"prefix", settled=True)
        await old_cursor.save("s1", checkpoint)
    old_kernel._analyzer = old_terms

    current = SQLiteKernel(path)
    try:
        assert await page_ids(current, "alpha") == ([original.id], False)
        assert await page_ids(current, "tracealpha") == ([entry.id], False)
        for operation in (
            old_kernel.update(original.id, Patch(content="beta")),
            old_kernel.create(note("beta")),
            old_kernel.delete(original.id),
            old_kernel.index_trace(replace(segment, segment=2, content="beta")),
            old_cursor.reset("s1"),
            page_ids(old_kernel, "alpha"),
        ):
            with pytest.raises(MemoryUnavailable, match="index rules changed"):
                await operation
        assert await current.get(original.id) == original
        assert set((await page_ids(current))[0]) == {original.id, entry.id}
        cursors = current.trace_cursors(history)
        await cursors.initialize()
        assert await cursors.load("s1") == checkpoint
        assert await current.get(original.id) == original
        assert await page_ids(current, "alpha") == ([original.id], False)
        assert await page_ids(current, "beta") == ([], False)
        assert await page_ids(current, "tracealpha") == ([entry.id], False)
        updated = await current.update(original.id, Patch(content="beta"))
        assert updated is not None and updated.content == "beta"
        assert await page_ids(current, "alpha") == ([], False)
        assert await page_ids(current, "beta") == ([original.id], False)
    finally:
        await current.close()
        await old_kernel.close()


@pytest.mark.asyncio
async def test_new_projection_rebuilds_all_trace_roots_and_fences_old_collectors(
    kernel, tmp_path, monkeypatch
):
    path = tmp_path / "memory.db"
    history, other_history = tmp_path / "history", tmp_path / "other"
    cursors, other = kernel.trace_cursors(history), kernel.trace_cursors(other_history)
    root, _, _ = await cursors.initialize()
    other_root, _, _ = await other.initialize()
    explicit = await kernel.create(note("noteterm"))
    dream = await kernel.create(
        DreamNote(
            summary="Note",
            content="noteterm",
            ts=TS,
            session_id="s1",
            model_name="model",
            message_uuid="dream",
        )
    )
    original = trace("oldtrace", root=root)
    await kernel.index_trace(original)
    second = await kernel.index_trace(replace(original, history_root=other_root))
    checkpoint = TraceCursor(offset=10, prefix=b"prefix", settled=True)
    paused = replace(checkpoint, paused=True, pending_offset=20, pending_prefix=b"more")
    await cursors.save("s1", checkpoint)
    await other.save("s1", paused)
    new_version = storage.TRACE_PROJECTION_VERSION + 1
    current = SQLiteKernel(path)
    upgraded = None
    try:
        with monkeypatch.context() as patch:
            patch.setattr(storage, "TRACE_PROJECTION_VERSION", new_version)
            upgraded = SQLiteKernel(path)
            next_cursors = upgraded.trace_cursors(history)
            next_other = upgraded.trace_cursors(other_history)
            assert (await next_cursors.initialize())[1:] == (set(), TraceCounts())
            assert (await next_other.initialize())[1:] == (set(), TraceCounts())
            assert await next_cursors.load("s1") == TraceCursor()
            assert await next_other.load("s1") == TraceCursor()
            assert await upgraded.trace_state() == TraceState(False, False)
            assert await page_ids(upgraded, "oldtrace") == ([], False)
            rebuilt = await upgraded.index_trace(replace(original, content="newtrace"))
            assert rebuilt.id > second.id
            await next_cursors.save("s1", checkpoint)

        for operation in (
            cursors.load("s1"),
            other.load("s1"),
            cursors.session_ids("", 10),
            cursors.save("s1", paused),
            cursors.reset("s1"),
            kernel.index_trace(replace(original, segment=2)),
        ):
            with pytest.raises(MemoryUnavailable, match="projection rules changed"):
                await operation
        with pytest.raises(MemoryUnavailable, match="newer trace projection"):
            await current.get(explicit.id)
        assert await upgraded.get(explicit.id) == explicit
        assert await upgraded.get(dream.id) == dream
        assert {hit.id for hit in (await upgraded.browse(Browse()))[0]} == {
            explicit.id,
            dream.id,
            rebuilt.id,
        }
        outdated = SQLiteKernel(path)
        try:
            with pytest.raises(MemoryUnavailable, match="newer trace projection"):
                await outdated.browse(Browse())
        finally:
            await outdated.close()
        assert await next_cursors.load("s1") == checkpoint
        assert await page_ids(upgraded, "oldtrace") == ([], False)
        assert await page_ids(upgraded, "newtrace") == ([rebuilt.id], False)
    finally:
        await current.close()
        if upgraded is not None:
            await upgraded.close()


@pytest.mark.asyncio
async def test_managed_table_trigger_makes_schema_incompatible(kernel, tmp_path):
    path = tmp_path / "memory.db"
    original = await kernel.create(note("original"))
    await kernel.close()
    with closing(sqlite3.connect(path, autocommit=True)) as conn:
        conn.execute("""
            CREATE TRIGGER custom_normalizer AFTER UPDATE ON MEMORY_DOCUMENTS BEGIN
                UPDATE memory_documents SET content = 'normalized' WHERE id = NEW.id;
            END
            """)
    db = SQLiteKernel(path)
    try:
        with pytest.raises(MemorySchemaError):
            await db.update(original.id, Patch(content="replacement"))
        with closing(sqlite3.connect(path)) as conn:
            assert conn.execute("SELECT content FROM memory_documents").fetchall() == [
                ("original",)
            ]
            assert conn.execute(
                "SELECT rowid FROM memory_fts WHERE memory_fts MATCH 'aoriginal'"
            ).fetchall() == [(original.id,)]
    finally:
        await db.close()
