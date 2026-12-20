"""Local WAL-backed memory kernel."""

import asyncio
import os
import sqlite3
import stat
import threading
from collections.abc import Callable, Generator
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager
from dataclasses import astuple, replace
from datetime import UTC, datetime
from functools import partial
from pathlib import Path
from time import monotonic, sleep
from typing import TypeVar
from unicodedata import unidata_version

from .analyzer import MatchStage, index_text, search_stages, trace_excerpt
from .trace_cursor import (
    TRACE_PROJECTION_VERSION,
    TraceCounts,
    TraceCursor,
    TraceCursors,
    TraceSourceSnapshot,
)
from .types import (
    SOURCES,
    SUMMARY_LIMIT,
    Browse,
    Document,
    DreamNote,
    ExplicitNote,
    Filters,
    Hit,
    MemoryBusy,
    MemoryConflict,
    MemorySchemaError,
    MemoryTraceReadOnly,
    MemoryUnavailable,
    MemoryWriteUnconfirmed,
    Patch,
    TraceIndexResult,
    TraceSegment,
    TraceState,
    timestamp_us,
)

_T = TypeVar("_T")
_BUSY_SECONDS = 5.0
_CREATE_FILE_LOCK = threading.Lock()
_ALL_SOURCES = frozenset(SOURCES)
# Bump the rules revision on index_text changes. Python's Unicode tables also affect its tokens.
_ANALYZER_REVISION = 1
_REVISION_SHIFT = 24
_UNICODE_VERSION = bytes(int(part) for part in unidata_version.split("."))
_INDEX_VERSION = (_ANALYZER_REVISION << _REVISION_SHIFT) | int.from_bytes(
    _UNICODE_VERSION, "big"
)
_SCHEMA_ERROR = "Memory storage schema is incompatible."
_RECEIPT_FIELDS = (
    "id, source, ts, updated_at, session_id, workspace, model_name, message_uuid"
)
_FIELDS = f"{_RECEIPT_FIELDS}, summary, content, history_root, segment"
_TRACE_COUNTS = (
    "bad, unmatched, model_known, model_total, workspace_known, workspace_total"
)
_TRACE_FIELDS = "offset, prefix, version, lineage, settled, paused, rejected_version, pending_offset, pending_prefix"
_TABLES = {
    "memory_documents": """CREATE TABLE memory_documents (
    id INTEGER PRIMARY KEY AUTOINCREMENT CHECK (id > 0),
    source TEXT NOT NULL CHECK (source IN ('explicit', 'dream', 'trace')),
    content TEXT NOT NULL,
    summary TEXT CHECK ((source = 'trace') = (summary IS NULL)),
    ts TEXT,
    ts_us INTEGER,
    updated_at TEXT,
    session_id TEXT,
    workspace TEXT,
    model_name TEXT,
    message_uuid TEXT,
    history_root TEXT,
    segment INTEGER,
    CHECK (CASE WHEN source = 'trace' THEN
        history_root IS NOT NULL AND session_id IS NOT NULL AND message_uuid IS NOT NULL
        AND typeof(segment) = 'integer' AND segment > 0 AND updated_at IS NULL
        ELSE history_root IS NULL AND segment IS NULL AND ts IS NOT NULL AND ts_us IS NOT NULL
    END)
)""",
    "memory_fts": "CREATE VIRTUAL TABLE memory_fts USING fts5(exact, words, content='')",
    "memory_metadata": """CREATE TABLE memory_metadata (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    trace_projection INTEGER NOT NULL CHECK (typeof(trace_projection) = 'integer' AND trace_projection > 0)
)""",
    "trace_cursors": """CREATE TABLE trace_cursors (
    root TEXT NOT NULL CHECK (root <> ''), session_id TEXT NOT NULL,
    offset INTEGER NOT NULL, prefix BLOB, version TEXT, lineage TEXT,
    settled INTEGER NOT NULL, paused INTEGER NOT NULL, rejected_version TEXT,
    bad INTEGER NOT NULL, unmatched INTEGER NOT NULL,
    model_known INTEGER NOT NULL, model_total INTEGER NOT NULL,
    workspace_known INTEGER NOT NULL, workspace_total INTEGER NOT NULL,
    pending_offset INTEGER NOT NULL DEFAULT 0 CHECK (typeof(pending_offset) = 'integer' AND pending_offset >= 0),
    pending_prefix BLOB,
    CHECK ((pending_offset = 0 AND pending_prefix IS NULL) OR
           (pending_offset > 0 AND typeof(pending_prefix) = 'blob')),
    PRIMARY KEY (root, session_id)
) WITHOUT ROWID""",
}
_INDEXES = {
    "trace_cursor_paused": """CREATE INDEX trace_cursor_paused
ON trace_cursors (root, session_id) WHERE paused = 1""",
    "memory_trace_origin": """CREATE UNIQUE INDEX memory_trace_origin
ON memory_documents (history_root, session_id, message_uuid, segment) WHERE source = 'trace'""",
    # Reverse scans supply ts_us DESC and the implicit rowid (id) DESC.
    "memory_document_time": "CREATE INDEX memory_document_time ON memory_documents (ts_us)",
    "memory_document_session": """CREATE INDEX memory_document_session
ON memory_documents (session_id, ts_us)""",
    "memory_document_workspace": """CREATE INDEX memory_document_workspace
ON memory_documents (workspace, ts_us)""",
    "memory_document_source": """CREATE INDEX memory_document_source
ON memory_documents (source, ts_us)""",
    "memory_document_rank": """CREATE INDEX memory_document_rank
ON memory_documents (id, source, ts_us, session_id, workspace)""",
}
_SCHEMA = {
    **{name: ("table", sql) for name, sql in _TABLES.items()},
    **{name: ("index", sql) for name, sql in _INDEXES.items()},
}
_HAS_PAUSED_TRACE = "SELECT 1 FROM trace_cursors WHERE paused = 1"
_PAUSED_ID_LIMIT = 64
# Start at paused cursors so the trace-origin index can find their documents directly.
_PAUSED_TRACE_IDS = """
    SELECT paused.id FROM trace_cursors AS c
    CROSS JOIN memory_documents AS paused
        ON paused.history_root = c.root AND paused.session_id = c.session_id
    WHERE c.paused = 1 AND paused.source = 'trace'
    LIMIT ?
"""
_VISIBLE_TRACE = """(d.source <> 'trace' OR NOT EXISTS (
    SELECT 1 FROM trace_cursors AS c
    WHERE c.root = d.history_root AND c.session_id = d.session_id AND c.paused = 1
))"""


def prepare_memory_database(path: Path) -> None:
    """Keep the shared note database private whichever writer opens it first."""
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    # Closing a raw fd on an open SQLite inode can release this process's locks.
    # Only open a fresh inode here, and let competing initializers wait for its close.
    with _CREATE_FILE_LOCK:
        try:
            fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        except FileExistsError:
            pass
        else:
            os.close(fd)

    for suffix in ("", "-wal", "-shm", "-journal"):
        file = path.with_name(path.name + suffix)
        try:
            mode = file.lstat().st_mode
            if not stat.S_ISREG(mode):
                raise OSError("Memory database files must be regular files.")
            permissions = stat.S_IMODE(mode)
            if permissions & ~0o600:
                file.chmod(permissions & 0o600, follow_symlinks=False)
        except FileNotFoundError:
            if not suffix:
                raise


def _is_busy(exc: sqlite3.Error) -> bool:
    return getattr(exc, "sqlite_errorcode", 0) & 0xFF in (
        sqlite3.SQLITE_BUSY,
        sqlite3.SQLITE_LOCKED,
    )


def _checked(operation: Callable[[], _T], *, before_write: bool = False) -> _T:
    try:
        return operation()
    except sqlite3.Error as exc:
        if _is_busy(exc):
            error = MemoryBusy if before_write else TimeoutError
            raise error("Memory storage is busy.") from None
        raise MemoryUnavailable("Memory storage is unavailable.") from None
    except (OSError, UnicodeError):
        raise MemoryUnavailable("Memory storage is unavailable.") from None


def _rollback(conn: sqlite3.Connection) -> bool:
    if not conn.in_transaction:
        return False
    try:
        conn.execute("ROLLBACK")
    except (sqlite3.Error, OSError):
        return False
    return True


@contextmanager
def _write_transaction(conn: sqlite3.Connection) -> Generator[None]:
    _checked(lambda: conn.execute("BEGIN IMMEDIATE"), before_write=True)
    committing = False
    try:
        yield
        committing = True
        conn.execute("COMMIT")
    except BaseException as exc:
        rolled_back = _rollback(conn)
        if committing and not rolled_back and isinstance(exc, Exception):
            raise MemoryWriteUnconfirmed(
                "Memory commit could not be confirmed."
            ) from None
        if rolled_back and isinstance(exc, sqlite3.Error) and _is_busy(exc):
            raise MemoryBusy("Memory storage is busy.") from None
        if isinstance(exc, (sqlite3.Error, OSError, UnicodeError)):
            raise MemoryUnavailable("Memory storage is unavailable.") from None
        raise


def _marks(size: int) -> str:
    return ", ".join("?" for _ in range(size))


def _enable_wal(conn: sqlite3.Connection) -> None:
    # SQLite can reject a journal-mode lock upgrade without calling its busy handler.
    deadline = monotonic() + _BUSY_SECONDS
    while True:
        try:
            mode = conn.execute("PRAGMA journal_mode").fetchone()[0]
            if (
                mode != "wal"
                and conn.execute("PRAGMA journal_mode = WAL").fetchone()[0] != "wal"
            ):
                raise MemoryUnavailable("Memory storage requires WAL mode.")
            return
        except sqlite3.Error as exc:
            remaining = deadline - monotonic()
            if not _is_busy(exc) or remaining <= 0:
                raise
            sleep(min(0.01, remaining))


def _index_version(conn: sqlite3.Connection) -> int:
    (version,) = conn.execute("PRAGMA user_version").fetchone()
    return version


def _projection_version(conn: sqlite3.Connection) -> int:
    row = conn.execute(
        "SELECT trace_projection FROM memory_metadata WHERE id = 1"
    ).fetchone()
    if row is None:
        raise MemorySchemaError(_SCHEMA_ERROR)
    return row[0]


def _database_versions(conn: sqlite3.Connection) -> tuple[int, int] | None:
    schema = {}
    for name, kind, sql, table in conn.execute(
        "SELECT name, type, sql, tbl_name FROM sqlite_schema"
    ):
        if kind == "trigger" and (
            table.lower() in _TABLES or table.lower().startswith("memory_fts_")
        ):
            raise MemorySchemaError(_SCHEMA_ERROR)
        schema[name] = (kind, sql)
    if not schema:
        return None
    if any(schema.get(name) != definition for name, definition in _SCHEMA.items()):
        raise MemorySchemaError(_SCHEMA_ERROR)
    index = _index_version(conn)
    if index < 0 or index >> _REVISION_SHIFT > _ANALYZER_REVISION:
        raise MemorySchemaError(_SCHEMA_ERROR)
    projection = _projection_version(conn)
    if projection > TRACE_PROJECTION_VERSION:
        raise MemoryUnavailable("Memory storage uses a newer trace projection version.")
    return index, projection


def _require_index_version(conn: sqlite3.Connection, expected: int) -> None:
    if _index_version(conn) != expected:
        raise MemoryUnavailable("Memory index rules changed after opening storage.")


def _require_projection_version(conn: sqlite3.Connection, expected: int) -> None:
    if _projection_version(conn) != expected:
        raise MemoryUnavailable(
            "Memory trace projection rules changed after opening storage."
        )


def _insert_terms(
    conn: sqlite3.Connection,
    id: int,
    summary: str | None,
    content: str,
    *,
    analyzer: Callable[[str | None, str], tuple[str, str]] | None = None,
) -> None:
    if analyzer is None:
        analyzer = index_text
    conn.execute(
        "INSERT INTO memory_fts(rowid, exact, words) VALUES (?, ?, ?)",
        (id, *analyzer(summary, content)),
    )


def _delete_terms(
    conn: sqlite3.Connection,
    id: int,
    summary: str | None,
    content: str,
    *,
    analyzer: Callable[[str | None, str], tuple[str, str]] | None = None,
) -> None:
    if analyzer is None:
        analyzer = index_text
    conn.execute(
        "INSERT INTO memory_fts(memory_fts, rowid, exact, words) VALUES ('delete', ?, ?, ?)",
        (id, *analyzer(summary, content)),
    )


def _prepare_schema(conn: sqlite3.Connection, versions: tuple[int, int] | None) -> None:
    current = (_INDEX_VERSION, TRACE_PROJECTION_VERSION)
    if versions == current:
        return
    with _write_transaction(conn):
        versions = _database_versions(conn)
        if versions == current:
            return
        if versions is None:
            for _, sql in _SCHEMA.values():
                conn.execute(sql)
            conn.execute(
                "INSERT INTO memory_metadata (id, trace_projection) VALUES (1, ?)",
                (TRACE_PROJECTION_VERSION,),
            )
        else:
            # Projection changes invalidate both trace documents and every history checkpoint.
            if versions[1] != TRACE_PROJECTION_VERSION:
                conn.execute("DELETE FROM memory_documents WHERE source = 'trace'")
                conn.execute("DELETE FROM trace_cursors")
                conn.execute(
                    "UPDATE memory_metadata SET trace_projection = ? WHERE id = 1",
                    (TRACE_PROJECTION_VERSION,),
                )
            conn.execute("INSERT INTO memory_fts(memory_fts) VALUES ('delete-all')")
            for id, summary, content in conn.execute(
                "SELECT id, summary, content FROM memory_documents ORDER BY id"
            ):
                _insert_terms(conn, id, summary, content)
        conn.execute(f"PRAGMA user_version = {_INDEX_VERSION}")


def _insert_document(
    conn: sqlite3.Connection,
    entry: ExplicitNote | DreamNote | TraceSegment,
    *,
    analyzer: Callable[[str | None, str], tuple[str, str]] | None = None,
) -> Document:
    trace = isinstance(entry, TraceSegment)
    if analyzer is None:
        analyzer = index_text
    values = (
        entry.source,
        entry.ts,
        entry.session_id,
        entry.workspace,
        entry.model_name,
        entry.message_uuid,
        entry.summary,
        entry.content,
        entry.history_root if trace else None,
        entry.segment if trace else None,
        timestamp_us(entry.ts, historical=trace),
    )
    row = conn.execute(
        f"""
        INSERT INTO memory_documents (
            source, ts, session_id, workspace, model_name, message_uuid,
            summary, content, history_root, segment, ts_us
        ) VALUES ({_marks(len(values))}) RETURNING {_FIELDS}
        """,
        values,
    ).fetchone()
    _insert_terms(conn, row["id"], entry.summary, entry.content, analyzer=analyzer)
    return Document(**dict(row))


def _editable_note(conn: sqlite3.Connection, id: int) -> Document | None:
    row = conn.execute(
        f"SELECT {_FIELDS} FROM memory_documents WHERE id = ?", (id,)
    ).fetchone()
    if row is None:
        return None
    if row["source"] == "trace":
        raise MemoryTraceReadOnly("Trace documents are read-only.")
    return Document(**dict(row))


def _get(conn: sqlite3.Connection, id: int) -> Document | None:
    row = conn.execute(
        f"SELECT {_FIELDS} FROM memory_documents AS d WHERE d.id = ? AND {_VISIBLE_TRACE}",
        (id,),
    ).fetchone()
    return Document(**dict(row)) if row is not None else None


def _trace_state(conn: sqlite3.Connection) -> TraceState:
    has_trace, paused = conn.execute(f"""
        SELECT EXISTS (SELECT 1 FROM memory_documents WHERE source = 'trace'),
               EXISTS ({_HAS_PAUSED_TRACE})
        """).fetchone()
    return TraceState(bool(has_trace), bool(paused))


def _filters(filters: Filters) -> tuple[str, tuple[str | int, ...]]:
    clauses = []
    values: list[str | int] = []
    if filters.sources != _ALL_SOURCES:
        sources = sorted(filters.sources)
        clauses.append(f"AND d.source IN ({_marks(len(sources))})")
        values.extend(sources)
    for clause, value in (
        ("d.session_id = ?", filters.session_id),
        ("d.workspace = ?", filters.workspace),
        ("d.model_name = ?", filters.model_name),
        ("d.message_uuid = ?", filters.message_uuid),
        ("d.ts_us >= ?", filters.since_us),
        ("d.ts_us < ?", filters.until_us),
    ):
        if value is not None:
            clauses.append(f"AND {clause}")
            values.append(value)
    return " ".join(clauses), tuple(values)


def _search_ids(
    conn: sqlite3.Connection,
    stages: tuple[MatchStage, ...],
    filters: str,
    values: tuple[str | int, ...],
    take: int,
    skip: int,
    *,
    covering: bool,
) -> list[tuple[int, MatchStage | None]]:
    index = "INDEXED BY memory_document_rank" if covering else ""
    matches: list[tuple[int, MatchStage | None]] = []
    earlier: list[str] = []
    for stage in stages:
        exclude = ""
        params = (stage.expression, *values)
        if earlier:
            exclude = "AND d.id NOT IN (SELECT rowid FROM memory_fts WHERE memory_fts MATCH ?)"
            params = (*params, " OR ".join(earlier))
        candidates = f"""
            FROM memory_fts JOIN memory_documents AS d {index}
                ON d.id = memory_fts.rowid
            WHERE memory_fts MATCH ? {filters} {exclude}
        """
        rows = conn.execute(
            f"""
            SELECT d.id {candidates}
            ORDER BY bm25(memory_fts),
                CASE d.source WHEN 'explicit' THEN 0 WHEN 'dream' THEN 1 ELSE 2 END,
                d.ts_us DESC, d.id
            LIMIT ? OFFSET ?
            """,
            (*params, take - len(matches), skip),
        ).fetchall()
        matches.extend((id, stage) for (id,) in rows)
        if len(matches) == take or stage is stages[-1]:
            break
        if not rows and skip:
            (count,) = conn.execute(f"SELECT count(*) {candidates}", params).fetchone()
            skip -= count
        else:
            skip = 0
        earlier.append(f"({stage.expression})")
    return matches


def _browse(conn: sqlite3.Connection, request: Browse) -> tuple[list[Hit], bool]:
    filters, values = _filters(request.filters)
    paused_ids = (
        conn.execute(_PAUSED_TRACE_IDS, (_PAUSED_ID_LIMIT + 1,)).fetchall()
        if "trace" in request.filters.sources
        else []
    )
    # Keep small exclusions covering and large ones bounded to per-candidate source checks.
    check_paused_by_source = len(paused_ids) > _PAUSED_ID_LIMIT
    if check_paused_by_source:
        filters += f" AND {_VISIBLE_TRACE}"
    elif paused_ids:
        filters += f" AND d.id NOT IN ({_marks(len(paused_ids))})"
        values += tuple(id for (id,) in paused_ids)
    limit, skip = request.page.limit, request.page.offset
    if request.text is None:
        rows = conn.execute(
            f"""
            SELECT d.id FROM memory_documents AS d WHERE 1 {filters}
            ORDER BY d.ts_us DESC, d.id DESC LIMIT ? OFFSET ?
            """,
            (*values, limit + 1, skip),
        )
        matches: list[tuple[int, MatchStage | None]] = [(id, None) for (id,) in rows]
    else:
        # These filters need metadata outside the covering rank index.
        covering = (
            not check_paused_by_source
            and request.filters.model_name is None
            and request.filters.message_uuid is None
        )
        matches = _search_ids(
            conn,
            search_stages(request.text),
            filters,
            values,
            limit + 1,
            skip,
            covering=covering,
        )
    page = matches[:limit]
    if not page:
        return [], False
    rows = {
        row["id"]: dict(row)
        for row in conn.execute(
            f"""
            SELECT {_RECEIPT_FIELDS}, summary, CASE WHEN source = 'trace' THEN content END AS trace_content
            FROM memory_documents WHERE id IN ({_marks(len(page))})
            """,
            tuple(id for id, _ in page),
        )
    }
    hits = []
    for id, stage in page:
        fields = rows[id]
        content = fields.pop("trace_content")
        if content is not None:
            fields["summary"] = (
                content.lstrip()[:SUMMARY_LIMIT].rstrip()
                if stage is None
                else trace_excerpt(content, stage)
            )
        hits.append(Hit(**fields))
    return hits, len(matches) > limit


class SQLiteKernel:
    def __init__(self, path: Path) -> None:
        self._path = path.absolute()
        self._expected_index_version = _INDEX_VERSION
        self._expected_projection_version = TRACE_PROJECTION_VERSION
        self._analyzer = lambda summary, content: index_text(summary, content)
        self._writer = ThreadPoolExecutor(
            max_workers=1, thread_name_prefix="wing-memory-writer"
        )
        self._connection: sqlite3.Connection | None = None
        self._read_uri: str | None = None
        self._ready: asyncio.Future[None] | None = None
        self._pending: set[asyncio.Task[object]] = set()
        self._closing: asyncio.Task[None] | None = None

    def trace_cursors(self, root: Path) -> TraceCursors:
        return _SQLiteTraceCursors(self, root)

    async def _write(
        self, operation: Callable[[sqlite3.Connection], _T], *, trace: bool = False
    ) -> _T:
        def run() -> _T:
            if self._connection is None:
                self._connection = self._connect_writer()
            conn = self._connection
            try:
                with _write_transaction(conn):
                    _require_index_version(conn, self._expected_index_version)
                    if trace:
                        _require_projection_version(
                            conn, self._expected_projection_version
                        )
                    return operation(conn)
            finally:
                if conn.in_transaction:
                    self._close_connection()

        return await self._submit(run, write=True)

    async def create(self, note: ExplicitNote | DreamNote) -> Document:
        def run(conn: sqlite3.Connection) -> Document:
            return _insert_document(conn, note, analyzer=self._analyzer)

        return await self._write(run)

    async def index_trace(self, segment: TraceSegment) -> TraceIndexResult:
        def run(conn: sqlite3.Connection) -> TraceIndexResult:
            row = conn.execute(
                """
                SELECT id, content, ts, workspace, model_name FROM memory_documents
                WHERE source = 'trace' AND history_root = ? AND session_id = ?
                    AND message_uuid = ? AND segment = ?
                """,
                (
                    segment.history_root,
                    segment.session_id,
                    segment.message_uuid,
                    segment.segment,
                ),
            ).fetchone()
            if row is None:
                return TraceIndexResult(
                    _insert_document(conn, segment, analyzer=self._analyzer).id, True
                )
            id, *original = row
            if original != [
                segment.content,
                segment.ts,
                segment.workspace,
                segment.model_name,
            ]:
                raise MemoryConflict(
                    "Trace coordinates conflict with an existing segment."
                )
            return TraceIndexResult(id, False)

        return await self._write(run, trace=True)

    async def update(self, id: int, patch: Patch) -> Document | None:
        def run(conn: sqlite3.Connection) -> Document | None:
            old = _editable_note(conn, id)
            if old is None:
                return None
            summary = old.summary if patch.summary is None else patch.summary
            content = old.content if patch.content is None else patch.content
            if (summary, content) == (old.summary, old.content):
                return old
            updated = replace(
                old,
                summary=summary,
                content=content,
                updated_at=datetime.now(UTC).isoformat(),
            )
            _delete_terms(conn, id, old.summary, old.content, analyzer=self._analyzer)
            conn.execute(
                "UPDATE memory_documents SET summary = ?, content = ?, updated_at = ? WHERE id = ?",
                (summary, content, updated.updated_at, id),
            )
            _insert_terms(conn, id, summary, content, analyzer=self._analyzer)
            return updated

        return await self._write(run)

    async def delete(self, id: int) -> bool:
        def run(conn: sqlite3.Connection) -> bool:
            old = _editable_note(conn, id)
            if old is None:
                return False
            _delete_terms(conn, id, old.summary, old.content, analyzer=self._analyzer)
            conn.execute("DELETE FROM memory_documents WHERE id = ?", (id,))
            return True

        return await self._write(run)

    async def browse(self, request: Browse) -> tuple[list[Hit], bool]:
        return await self._submit(
            partial(self._read_memory, partial(_browse, request=request))
        )

    async def get(self, id: int) -> Document | None:
        return await self._submit(partial(self._read_memory, partial(_get, id=id)))

    async def trace_state(self) -> TraceState:
        return await self._submit(partial(self._read_memory, _trace_state))

    def _read_memory(self, operation: Callable[[sqlite3.Connection], _T]) -> _T:
        def run(conn: sqlite3.Connection) -> _T:
            _require_index_version(conn, self._expected_index_version)
            _require_projection_version(conn, self._expected_projection_version)
            return operation(conn)

        return self._read(run)

    async def _read_cursor(self, operation: Callable[[sqlite3.Connection], _T]) -> _T:
        def run(conn: sqlite3.Connection) -> _T:
            _require_index_version(conn, self._expected_index_version)
            _require_projection_version(conn, self._expected_projection_version)
            return operation(conn)

        return await self._submit(partial(self._read, run))

    def _read(self, operation: Callable[[sqlite3.Connection], _T]) -> _T:
        uri = self._read_uri
        assert uri is not None
        with closing(
            sqlite3.connect(uri, uri=True, timeout=_BUSY_SECONDS, autocommit=True)
        ) as conn:
            conn.row_factory = sqlite3.Row
            conn.execute("BEGIN")
            return operation(conn)

    async def close(self) -> None:
        if self._closing is None:
            self._closing = asyncio.create_task(self._close())
        await asyncio.shield(self._closing)

    async def _submit(self, operation: Callable[[], _T], *, write: bool = False) -> _T:
        if self._closing is not None:
            raise MemoryUnavailable("Memory storage is closed.")
        task = asyncio.create_task(self._execute(operation, write=write))
        self._pending.add(task)
        task.add_done_callback(self._forget)
        return await asyncio.shield(task)

    def _forget(self, task: asyncio.Task[object]) -> None:
        self._pending.discard(task)
        if not task.cancelled():
            task.exception()

    async def _execute(self, operation: Callable[[], _T], *, write: bool) -> _T:
        loop = asyncio.get_running_loop()
        if self._ready is None:
            self._ready = loop.run_in_executor(
                self._writer, partial(_checked, self._open, before_write=True)
            )
        ready = self._ready
        try:
            await ready
        except Exception:
            if self._ready is ready:
                self._ready = None
            raise
        return await loop.run_in_executor(
            self._writer if write else None, _checked, operation
        )

    def _connect_writer(self) -> sqlite3.Connection:
        conn = sqlite3.connect(
            f"{self._path.as_uri()}?mode=rw",
            uri=True,
            timeout=_BUSY_SECONDS,
            autocommit=True,
        )
        try:
            conn.execute("PRAGMA synchronous = FULL")
            conn.row_factory = sqlite3.Row
        except BaseException:
            conn.close()
            raise
        return conn

    def _open(self) -> None:
        path = self._path
        if "\0" in str(path):
            raise MemoryUnavailable("Memory storage path is invalid.")
        prepare_memory_database(path)
        conn = self._connect_writer()
        try:
            conn.execute("BEGIN")
            versions = _database_versions(conn)
            conn.execute("ROLLBACK")
            _enable_wal(conn)
            _prepare_schema(conn, versions)
        except MemoryWriteUnconfirmed:
            conn.close()
            raise MemoryUnavailable(
                "Memory storage initialization could not be confirmed."
            ) from None
        except BaseException:
            conn.close()
            raise
        self._connection = conn
        self._read_uri = f"{path.as_uri()}?mode=ro"

    async def _close(self) -> None:
        await asyncio.gather(*self._pending, return_exceptions=True)
        try:
            if self._ready is not None:
                await asyncio.get_running_loop().run_in_executor(
                    self._writer, _checked, self._close_connection
                )
        finally:
            await asyncio.to_thread(self._writer.shutdown)

    def _close_connection(self) -> None:
        if self._connection is not None:
            conn = self._connection
            self._connection = None
            conn.close()


class _SQLiteTraceCursors:
    def __init__(self, kernel: SQLiteKernel, root: Path) -> None:
        self._kernel = kernel
        self._root_path = root
        self._root: str | None = None

    def _initialized_root(self) -> str:
        if self._root is None:
            raise MemoryUnavailable("Initialize the trace cursor store before use.")
        return self._root

    async def initialize(self) -> tuple[str, set[str], TraceCounts]:
        return await self._kernel._read_cursor(self._initialize)

    def _initialize(self, db: sqlite3.Connection) -> tuple[str, set[str], TraceCounts]:
        root = str(self._root_path.resolve())
        sums = ", ".join(
            f"coalesce(sum({field}), 0)" for field in _TRACE_COUNTS.split(", ")
        )
        paused = {
            row[0]
            for row in db.execute(
                "SELECT session_id FROM trace_cursors WHERE root = ? AND paused = 1",
                (root,),
            )
        }
        counts = db.execute(
            f"SELECT {sums} FROM trace_cursors WHERE root = ?", (root,)
        ).fetchone()
        self._root = root
        return root, paused, TraceCounts(*counts)

    async def load(self, session_id: str) -> TraceCursor:
        def run(db: sqlite3.Connection) -> TraceCursor:
            row = db.execute(
                f"SELECT {_TRACE_FIELDS}, {_TRACE_COUNTS} FROM trace_cursors WHERE root = ? AND session_id = ?",
                (self._initialized_root(), session_id),
            ).fetchone()
            if row is None:
                return TraceCursor()
            (
                offset,
                prefix,
                version,
                lineage,
                settled,
                paused,
                rejected_version,
                pending_offset,
                pending_prefix,
                *counts,
            ) = row
            return TraceCursor(
                offset=offset,
                prefix=prefix,
                version=version,
                lineage=lineage,
                settled=bool(settled),
                paused=bool(paused),
                rejected_version=rejected_version,
                counts=TraceCounts(*counts),
                pending_offset=pending_offset,
                pending_prefix=pending_prefix,
            )

        return await self._kernel._read_cursor(run)

    async def session_ids(self, after: str, limit: int) -> list[str]:
        def run(db: sqlite3.Connection) -> list[str]:
            return [
                row[0]
                for row in db.execute(
                    """
                    SELECT session_id FROM trace_cursors
                    WHERE root = ? AND session_id > ? AND (offset > 0 OR paused = 1 OR pending_offset > 0)
                    ORDER BY session_id LIMIT ?
                    """,
                    (self._initialized_root(), after, limit),
                )
            ]

        return await self._kernel._read_cursor(run)

    async def inspect(self, session_id: str) -> TraceSourceSnapshot:
        snapshots = await self.inspect_many([session_id])
        return snapshots[0]

    async def inspect_many(self, session_ids: list[str]) -> list[TraceSourceSnapshot]:
        def run(db: sqlite3.Connection) -> list[TraceSourceSnapshot]:
            root = self._initialized_root()
            projection_version = _projection_version(db)
            snapshots = []
            for session_id in session_ids:
                cursor = db.execute(
                    f"SELECT {_TRACE_FIELDS}, {_TRACE_COUNTS} FROM trace_cursors "
                    "WHERE root = ? AND session_id = ?",
                    (root, session_id),
                ).fetchone()
                parsed = None
                if cursor is not None:
                    values = list(cursor)
                    parsed = TraceCursor(
                        offset=values[0],
                        prefix=values[1],
                        version=values[2],
                        lineage=values[3],
                        settled=bool(values[4]),
                        paused=bool(values[5]),
                        rejected_version=values[6],
                        pending_offset=values[7],
                        pending_prefix=values[8],
                        counts=TraceCounts(*values[9:]),
                    )
                (trace_rows,) = db.execute(
                    "SELECT count(*) FROM memory_documents "
                    "WHERE source = 'trace' AND history_root = ? AND session_id = ?",
                    (root, session_id),
                ).fetchone()
                snapshots.append(
                    TraceSourceSnapshot(
                        root=root,
                        session_id=session_id,
                        cursor=parsed,
                        trace_rows=trace_rows,
                        projection_version=projection_version,
                    )
                )
            return snapshots

        return await self._kernel._read_cursor(run)

    async def save(self, session_id: str, cursor: TraceCursor) -> None:
        def run(db: sqlite3.Connection) -> None:
            values = (
                self._initialized_root(),
                session_id,
                cursor.offset,
                cursor.prefix,
                cursor.version,
                cursor.lineage,
                cursor.settled,
                cursor.paused,
                cursor.rejected_version,
                cursor.pending_offset,
                cursor.pending_prefix,
                *astuple(cursor.counts),
            )
            db.execute(
                f"""INSERT OR REPLACE INTO trace_cursors (root, session_id, {_TRACE_FIELDS}, {_TRACE_COUNTS})
                VALUES ({_marks(len(values))})""",
                values,
            )

        await self._kernel._write(run, trace=True)

    async def reset(self, session_id: str) -> tuple[int, bool]:
        def run(db: sqlite3.Connection) -> tuple[int, bool]:
            origin = (self._initialized_root(), session_id)
            scope = "source = 'trace' AND history_root = ? AND session_id = ?"
            (trace_rows,) = db.execute(
                f"SELECT count(*) FROM memory_documents WHERE {scope}", origin
            ).fetchone()
            cursor_present = (
                db.execute(
                    "SELECT 1 FROM trace_cursors WHERE root = ? AND session_id = ?",
                    origin,
                ).fetchone()
                is not None
            )
            for id, summary, content in db.execute(
                f"SELECT id, summary, content FROM memory_documents WHERE {scope}",
                origin,
            ):
                _delete_terms(db, id, summary, content, analyzer=self._kernel._analyzer)
            db.execute(f"DELETE FROM memory_documents WHERE {scope}", origin)
            db.execute(
                "DELETE FROM trace_cursors WHERE root = ? AND session_id = ?",
                origin,
            )
            return trace_rows, cursor_present

        return await self._kernel._write(run, trace=True)
