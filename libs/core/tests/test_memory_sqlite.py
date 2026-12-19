import asyncio
import sqlite3
import threading
from contextlib import closing
from dataclasses import replace

import pytest
import pytest_asyncio
import wing.memory.sqlite as storage
from wing.memory.analyzer import index_text, search_stages
from wing.memory.service import MemoryService
from wing.memory.sqlite import SQLiteKernel
from wing.memory.types import (
    Document,
    InvalidMemory,
    Lookup,
    MemoryBusy,
    MemoryConflict,
    MemoryKernel,
    MemoryNotFound,
    MemoryUnavailable,
    Search,
    Source,
)

ALL: frozenset[Source] = frozenset({"explicit", "dream", "trace"})
NOTES: frozenset[Source] = frozenset({"explicit", "dream"})


@pytest_asyncio.fixture
async def kernel(tmp_path):
    db = SQLiteKernel(tmp_path / "memory.db")
    try:
        yield db
    finally:
        await db.close()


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
async def test_lazy_wal_persistence_exact_replay_and_restart(tmp_path, caplog):
    path = tmp_path / "special #?%" / "memory.db"
    db = SQLiteKernel(path)
    unused = SQLiteKernel(path)
    await unused.close()
    assert not path.parent.exists()
    kernel: MemoryKernel = db
    doc = Document(
        id="private-id",
        source="explicit",
        summary="原样保留",
        content="  第一段\n\tHTTPServer2\n",
        ts="2026-12-19T12:00:00",
        session_id="session1",
        message_uuid="message1",
        model_name="private-model",
        workspace="/private-workspace",
    )
    try:
        try:
            await asyncio.gather(*(kernel.save(doc) for _ in range(8)))
            with pytest.raises(MemoryConflict, match="ID is already in use"):
                await kernel.save(replace(doc, workspace="/new-private-workspace"))
            assert "Immutable memory document conflict" in caplog.text
            assert "private-" not in caplog.text
            assert await kernel.query(Lookup(doc.id, ALL)) == doc
            hits = await kernel.query(Search("http server 2", 5, ALL))
            assert [hit.model_dump(exclude_none=True) for hit in hits] == [
                dict(
                    id=doc.id,
                    source=doc.source,
                    ts=doc.ts,
                    session_id=doc.session_id,
                    message_uuid=doc.message_uuid,
                    summary=doc.summary,
                ),
            ]
        finally:
            await db.close()
        await db.close()
        with pytest.raises(MemoryUnavailable, match="closed"):
            await kernel.save(doc)

        with closing(sqlite3.connect(path)) as conn:
            assert conn.execute("PRAGMA journal_mode").fetchone() == ("wal",)
            assert conn.execute("SELECT count(*) FROM memory_fts").fetchone() == (1,)
        reopened = SQLiteKernel(path)
        try:
            assert await reopened.query(Lookup(doc.id, ALL)) == doc
            assert [hit.id for hit in await reopened.query(Search("原样", 5, ALL))] == [
                doc.id
            ]
        finally:
            await reopened.close()
    finally:
        await db.close()


@pytest.mark.asyncio
async def test_shared_database_visibility_and_trace_cursor(kernel, tmp_path):
    path = tmp_path / "memory.db"
    with closing(sqlite3.connect(path)) as conn:
        conn.execute("CREATE TABLE trace_cursors (key TEXT PRIMARY KEY)")
        conn.execute("INSERT INTO trace_cursors VALUES ('unrelated')")
        conn.commit()
    alternate = SQLiteKernel(path)
    plain = Document(
        id="note",
        source="explicit",
        summary="Release command",
        content="Archive records",
    )
    trace = Document(
        id="trace", source="trace", content="Bash · failed\nRelease command"
    )
    try:
        await asyncio.gather(kernel.save(plain), alternate.save(trace))
        assert [hit.id for hit in await kernel.query(Search("release", 5, NOTES))] == [
            plain.id
        ]
        assert await kernel.query(Lookup(trace.id, NOTES)) is None
        assert await kernel.query(Lookup("absent", ALL)) is None
        assert await kernel.query(Lookup(plain.id, frozenset())) is None
        assert await alternate.query(Lookup(trace.id, ALL)) == trace
        assert await alternate.query(Search("release", 5, frozenset())) == []
        with closing(sqlite3.connect(path)) as conn:
            assert conn.execute("SELECT key FROM trace_cursors").fetchone() == (
                "unrelated",
            )
    finally:
        await alternate.close()


@pytest.mark.asyncio
async def test_hidden_trace_can_change_top_result_without_returning_trace(kernel):
    memory = MemoryService(kernel, index_history=True)
    for id_, content in (("a", "alpha alpha beta"), ("b", "alpha beta beta")):
        await memory.save(
            Document(
                id=id_,
                source="explicit",
                summary="Note",
                content=content,
                ts="2026-06-01T10:20:00",
            )
        )
    before = await MemoryService(kernel).query(text="alpha beta", limit=1)
    assert [(hit.id, hit.source) for hit in before.items] == [("a", "explicit")]

    for number in range(20):
        await memory.save(
            Document(
                id=f"trace-{number}",
                source="trace",
                session_id="history",
                content="alpha",
            )
        )
    visible = MemoryService(kernel)
    after = await visible.query(text="alpha beta", limit=1)
    assert [(hit.id, hit.source) for hit in after.items] == [("b", "explicit")]
    assert (await memory.query(id="trace-0")).items[0].source == "trace"
    with pytest.raises(MemoryNotFound):
        await visible.query(id="trace-0")


@pytest.mark.asyncio
async def test_search_stages_visibility_dedup_and_bm25(kernel):
    documents = [
        Document(
            id="relaxed", source="explicit", summary="Notes", content="gzip gzip gzip"
        ),
        Document(
            id="split", source="explicit", summary="gzip", content="history jsonl gz"
        ),
        Document(
            id="exact-weak",
            source="trace",
            content="gzip history.jsonl.gz and extra filler",
        ),
        Document(id="exact-strong", source="trace", content="gzip history.jsonl.gz"),
        Document(id="exact-other", source="trace", content="history.jsonl.gz"),
    ]
    for doc in documents:
        await kernel.save(doc)
    hits = await kernel.query(Search("gzip history.jsonl.gz", 5, ALL))
    assert [hit.id for hit in hits] == [
        "exact-strong",
        "exact-weak",
        "split",
        "exact-other",
        "relaxed",
    ]
    assert [
        hit.id for hit in await kernel.query(Search("gzip history.jsonl.gz", 2, NOTES))
    ] == ["split", "relaxed"]
    assert await kernel.query(Search("unrepresented", 5, ALL)) == []


@pytest.mark.asyncio
async def test_tiebreakers_and_literal_fts_input(kernel):
    for doc in [
        Document(id="x", source="trace", content="Red blue OR green", ts="2099-01-01"),
        Document(
            id="y",
            source="dream",
            summary="Red blue OR green",
            content=" ",
            ts="2099-01-01",
        ),
        Document(
            id="b",
            source="explicit",
            summary="Red blue OR green",
            content=" ",
            ts="2025-01-01",
        ),
        Document(
            id="a",
            source="explicit",
            summary="Red blue OR green",
            content=" ",
            ts="2025-01-01",
        ),
        Document(id="c", source="explicit", summary="Red blue OR green", content=" "),
    ]:
        await kernel.save(doc)
    assert [
        hit.id for hit in await kernel.query(Search('"red" OR (blue*)', 5, ALL))
    ] == ["a", "b", "c", "y", "x"]
    assert await kernel.query(Search("bl*", 5, ALL)) == []
    with pytest.raises(InvalidMemory, match="No searchable words"):
        await kernel.query(Search("𠀀", 5, ALL))
    with pytest.raises(InvalidMemory, match="limit"):
        await kernel.query(Search("red", 0, ALL))


@pytest.mark.parametrize(
    ("query", "decoy"),
    [
        ("--session-id", "--session-ids session_id session id"),
        ("C++", "C C#"),
        ("foo.py", "foo_test.py foo py foo.py.bak"),
        (".gitignore", "gitignore ./gitignore .gitignore.bak"),
        ("./.gitignore", "gitignore .gitignore ./gitignore"),
        ("/repo/.gitignore", "/repo/gitignore .gitignore /repo/.gitignore.bak"),
        ("wing::store", "wing store wing::stores"),
        ("/api/session/aside", "api session aside /api/session/asides"),
    ],
)
@pytest.mark.asyncio
async def test_punctuated_code_is_exact(kernel, query, decoy):
    await kernel.save(
        Document(id="decoy", source="explicit", summary="Pretender", content=decoy)
    )
    await kernel.save(
        Document(id="actual", source="trace", content=f"An example ({query})")
    )
    assert [hit.id for hit in await kernel.query(Search(query, 5, ALL))] == ["actual"]


@pytest.mark.parametrize("query", ["归档会话", "--session-id", "http server 2"])
@pytest.mark.asyncio
async def test_trace_excerpt_centers_original_match_and_preserves_source_header(
    kernel, query
):
    text = (
        "Bash · failed\n"
        + "early filler " * 40
        + "归档会话HTTPServer2 --session-id"
        + " late filler" * 40
    )
    doc = Document(
        id="old-trace",
        source="trace",
        content=text,
        message_uuid="message-ref",
        session_id="session-ref",
    )
    await kernel.save(doc)
    [hit] = await kernel.query(Search(query, 1, ALL))
    assert hit.summary.startswith("Bash · failed · …")
    assert hit.summary.endswith("…")
    assert "归档会话HTTPServer2 --session-id" in hit.summary
    assert len(hit.summary) <= 240
    assert hit.session_id == doc.session_id
    assert hit.message_uuid == doc.message_uuid
    assert await kernel.query(Lookup(hit.id, ALL)) == doc


@pytest.mark.asyncio
async def test_index_failure_rolls_back_and_does_not_leak(
    kernel, tmp_path, monkeypatch
):
    real_index = storage.index_text
    doc = Document(id="secret-id", source="trace", content="secret-payload")

    def bad_index(summary, content):
        return "\ud800", "not persisted"

    monkeypatch.setattr(storage, "index_text", bad_index)
    with pytest.raises(MemoryUnavailable) as error:
        await kernel.save(doc)
    assert str(error.value) == "Memory storage is unavailable."
    assert error.value.__suppress_context__
    assert await kernel.query(Lookup(doc.id, ALL)) is None
    with closing(sqlite3.connect(tmp_path / "memory.db")) as conn:
        assert conn.execute("SELECT count(*) FROM memory_fts").fetchone() == (0,)
    monkeypatch.setattr(storage, "index_text", real_index)
    await kernel.save(doc)
    assert [hit.id for hit in await kernel.query(Search("payload", 5, ALL))] == [doc.id]


@pytest.mark.asyncio
async def test_storage_failure_and_recovery(tmp_path):
    path = tmp_path / "sensitive-location" / "memory.db"
    path.parent.write_text("private ancestor")
    db = SQLiteKernel(path)
    try:
        with pytest.raises(MemoryUnavailable) as error:
            await db.query(Search("sensitive-query", 5, ALL))
        assert str(error.value) == "Memory storage is unavailable."
        path.parent.unlink()
        assert await db.query(Search("sensitive-query", 5, ALL)) == []
    finally:
        await db.close()


@pytest.mark.asyncio
async def test_writer_lock_leaves_no_write_and_does_not_block_reads(
    kernel, tmp_path, monkeypatch
):
    path = tmp_path / "memory.db"
    monkeypatch.setattr(storage, "_BUSY_SECONDS", 0.05)
    original = Document(
        id="original", source="explicit", summary="Original", content="before"
    )
    pending = replace(original, id="pending", content="after")
    await kernel.save(original)
    with closing(sqlite3.connect(path)) as conn:
        conn.execute("BEGIN IMMEDIATE")
        write = asyncio.create_task(kernel.save(pending))
        assert await kernel.query(Lookup(original.id, ALL)) == original
        with pytest.raises(MemoryBusy, match="Memory storage is busy"):
            await write
        conn.rollback()
    assert await kernel.query(Lookup(pending.id, ALL)) is None
    await kernel.save(pending)


@pytest.mark.asyncio
async def test_busy_after_begin_keeps_the_conservative_timeout_class(
    kernel, monkeypatch
):
    connect = sqlite3.connect
    block_commit = False

    class BusyCommit(sqlite3.Connection):
        def execute(self, sql, parameters=()):
            if block_commit and sql == "COMMIT":
                error = sqlite3.OperationalError("private lock details")
                error.sqlite_errorcode = sqlite3.SQLITE_BUSY
                raise error
            return super().execute(sql, parameters)

    monkeypatch.setattr(
        sqlite3,
        "connect",
        lambda *args, **kwargs: connect(*args, **kwargs, factory=BusyCommit),
    )
    original = Document(id="original", source="trace", content="before")
    pending = replace(original, id="pending", content="after")
    await kernel.save(original)
    block_commit = True
    with pytest.raises(TimeoutError, match=r"^Memory storage is busy\.$"):
        await kernel.save(pending)
    assert await kernel.query(Lookup(pending.id, ALL)) is None
    block_commit = False
    await kernel.save(pending)


@pytest.mark.asyncio
async def test_cancelled_write_drains_and_analyzing_does_not_stall_reads(
    kernel, tmp_path, monkeypatch
):
    original = Document(id="original", source="trace", content="before")
    pending = replace(original, id="pending", content="after")
    await kernel.save(original)
    entered = threading.Event()
    release = threading.Event()
    real_index = storage.index_text

    def blocked_index(summary, content):
        entered.set()
        assert release.wait(5)
        return real_index(summary, content)

    monkeypatch.setattr(storage, "index_text", blocked_index)
    save = asyncio.create_task(kernel.save(pending))
    try:
        assert await asyncio.to_thread(entered.wait, 5)
        save.cancel()
        with pytest.raises(asyncio.CancelledError):
            await save
        assert (
            await asyncio.wait_for(kernel.query(Lookup(original.id, ALL)), 1)
            == original
        )
        close = asyncio.create_task(kernel.close())
        await asyncio.sleep(0)
        assert not close.done()
        with pytest.raises(MemoryUnavailable, match="closed"):
            await kernel.query(Lookup(pending.id, ALL))
        close.cancel()
        with pytest.raises(asyncio.CancelledError):
            await close
    finally:
        release.set()
        await kernel.close()

    db = SQLiteKernel(tmp_path / "memory.db")
    try:
        assert await db.query(Lookup(pending.id, ALL)) == pending
    finally:
        await db.close()


@pytest.mark.asyncio
async def test_search_stages_share_one_snapshot(kernel, monkeypatch):
    original = Document(id="original", source="trace", content="--session-id archived")
    intervening = Document(id="intervening", source="trace", content="session archived")
    await kernel.save(original)
    entered = threading.Event()
    release = threading.Event()
    real_excerpt = storage.trace_excerpt

    def blocked_excerpt(content, stage):
        entered.set()
        assert release.wait(5)
        return real_excerpt(content, stage)

    monkeypatch.setattr(storage, "trace_excerpt", blocked_excerpt)
    request = Search("--session-id archived", 2, ALL)
    search = asyncio.create_task(kernel.query(request))
    try:
        assert await asyncio.to_thread(entered.wait, 5)
        await kernel.save(intervening)
    finally:
        release.set()
    assert [hit.id for hit in await search] == [original.id]
    assert [hit.id for hit in await kernel.query(request)] == [
        original.id,
        intervening.id,
    ]


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "replacement",
    [
        None,
        "CREATE TABLE memory_fts (exact, words)",
        "CREATE VIRTUAL TABLE memory_fts USING fts5(exact, words)",
    ],
)
async def test_incompatible_schema_keeps_originals(tmp_path, replacement):
    path = tmp_path / "memory.db"
    db = SQLiteKernel(path)
    doc = Document(id="original", source="trace", content="recoverable raw content")
    await db.save(doc)
    await db.close()
    with closing(sqlite3.connect(path)) as conn:
        conn.execute("DROP TABLE memory_fts")
        if replacement is not None:
            conn.execute(replacement)

    reopened = SQLiteKernel(path)
    try:
        with pytest.raises(MemoryUnavailable, match="schema is"):
            await reopened.save(replace(doc, id="second"))
        with pytest.raises(MemoryUnavailable, match="schema is"):
            await reopened.query(Search("recoverable", 5, ALL))
        with closing(sqlite3.connect(path)) as conn:
            assert conn.execute("SELECT content FROM memory_documents").fetchall() == [
                (doc.content,)
            ]
    finally:
        await reopened.close()


@pytest.mark.parametrize(
    ("content", "query"),
    [
        ("FileMessageLog", "filemessagelog"),
        ("backgroundscheduler", "BackgroundScheduler"),
        ("HTTPÜberGröße2", "größe 2"),
        ("HTTPÜberGröße2", "httpübergröße2"),
    ],
)
@pytest.mark.asyncio
async def test_folded_originals_and_unicode_splits(kernel, content, query):
    await kernel.save(
        Document(
            id="same", source="trace", content="before " * 60 + content + " after" * 60
        )
    )
    await kernel.save(
        Document(
            id="partial",
            source="trace",
            content="file message log background scheduler größe",
        )
    )
    [hit] = await kernel.query(Search(query, 1, ALL))
    assert hit.id == "same"
    assert content in hit.summary


@pytest.mark.parametrize("lookup_first", [True, False])
@pytest.mark.asyncio
async def test_cold_wal_reader_does_not_need_an_external_writer_lock(
    kernel, tmp_path, monkeypatch, lookup_first
):
    monkeypatch.setattr(storage, "_BUSY_SECONDS", 0.05)
    path = tmp_path / "memory.db"
    original = Document(id="original", source="trace", content="searchable original")
    await kernel.save(original)
    db = SQLiteKernel(path)
    try:
        with closing(sqlite3.connect(path)) as writer:
            writer.execute("CREATE TABLE trace_cursors (id TEXT PRIMARY KEY)")
            writer.execute("BEGIN IMMEDIATE")
            writer.execute("INSERT INTO trace_cursors VALUES ('uncommitted')")
            if lookup_first:
                assert await db.query(Lookup(original.id, ALL)) == original
            else:
                assert [
                    hit.id for hit in await db.query(Search("searchable", 5, ALL))
                ] == [original.id]
    finally:
        await db.close()


@pytest.mark.parametrize("keep_busy", [True, False])
@pytest.mark.asyncio
async def test_wal_upgrade_retries_busy_until_its_deadline(
    kernel, monkeypatch, keep_busy
):
    monkeypatch.setattr(storage, "_BUSY_SECONDS", 0.05)
    connect = sqlite3.connect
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

    monkeypatch.setattr(
        sqlite3,
        "connect",
        lambda *args, **kwargs: connect(*args, **kwargs, factory=BusyConnection),
    )
    document = Document(id="one", source="trace", content="durable content")
    if keep_busy:
        with pytest.raises(MemoryBusy, match=r"^Memory storage is busy\.$"):
            await kernel.save(document)
    else:
        await kernel.save(document)
        assert await kernel.query(Lookup(document.id, ALL)) == document
    assert attempts >= 2


@pytest.mark.asyncio
async def test_invalid_path_is_reported_as_storage_failure(tmp_path):
    db = SQLiteKernel(tmp_path / "private\0file")
    try:
        with pytest.raises(
            MemoryUnavailable, match=r"^Memory storage path is invalid\.$"
        ):
            await db.query(Lookup("one", ALL))
    finally:
        await db.close()


@pytest.mark.asyncio
async def test_rank_index_preserves_source_order_during_an_external_write(
    kernel, tmp_path
):
    path = tmp_path / "memory.db"
    for id_, source, text in (
        ("note", "explicit", "gzip history.jsonl.gz"),
        ("trace", "trace", "gzip history.jsonl.gz"),
        ("split", "trace", "gzip history jsonl gz"),
        ("relaxed", "explicit", "gzip"),
    ):
        await kernel.save(
            Document(
                id=id_,
                source=source,
                summary="Note" if source == "explicit" else None,
                content=text,
            )
        )
    requests = [Search("gzip history.jsonl.gz", 5, sources) for sources in (ALL, NOTES)]
    expected = [await kernel.query(request) for request in requests]
    assert [[hit.id for hit in hits] for hits in expected] == [
        ["trace", "note", "split", "relaxed"],
        ["note", "relaxed"],
    ]
    await kernel.close()

    cold_reader = SQLiteKernel(path)
    try:
        with closing(sqlite3.connect(path)) as writer:
            assert [
                name
                for _, _, name in writer.execute(
                    "PRAGMA index_info(memory_document_rank)"
                )
            ] == ["rowid", "source", "ts", "id"]
            writer.execute("BEGIN IMMEDIATE")
            assert [
                await cold_reader.query(request) for request in requests
            ] == expected
            trace = await cold_reader.query(Lookup("trace", ALL))
            assert trace is not None and trace.id == "trace"
            assert await cold_reader.query(Lookup("trace", NOTES)) is None
    finally:
        await cold_reader.close()
