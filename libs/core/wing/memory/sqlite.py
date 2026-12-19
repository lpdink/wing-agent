"""Local WAL-backed memory kernel."""

import asyncio
import os
import sqlite3
import stat
import threading
from collections.abc import Callable, Generator
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager
from functools import partial
from pathlib import Path
from time import monotonic, sleep
from typing import TypeVar, get_args, overload

from wing.common.logger import log

from .analyzer import index_text, search_stages, trace_excerpt
from .types import (
    Document,
    Hit,
    InvalidMemory,
    Lookup,
    MemoryConflict,
    MemoryUnavailable,
    Search,
    Source,
)

_T = TypeVar("_T")
_BUSY_SECONDS = 5.0
_CREATE_FILE_LOCK = threading.Lock()
_ALL_SOURCES = frozenset(get_args(Source))
_FIELDS = (
    "id, source, content, summary, ts, session_id, message_uuid, model_name, workspace"
)
_CREATE_DOCUMENTS = """
CREATE TABLE memory_documents (
    rowid INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    source TEXT NOT NULL CHECK (source IN ('explicit', 'dream', 'trace')),
    content TEXT NOT NULL,
    summary TEXT CHECK ((source = 'trace') = (summary IS NULL)),
    ts TEXT,
    session_id TEXT,
    message_uuid TEXT,
    model_name TEXT,
    workspace TEXT
)
"""
_CREATE_FTS = "CREATE VIRTUAL TABLE memory_fts USING fts5(exact, words, content='')"
_CREATE_RANK_INDEX = """
CREATE INDEX IF NOT EXISTS memory_document_rank ON memory_documents (rowid, source, ts, id)
"""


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


def _checked(operation: Callable[[], _T]) -> _T:
    try:
        return operation()
    except sqlite3.Error as exc:
        if _is_busy(exc):
            raise TimeoutError("Memory storage is busy.") from None
        raise MemoryUnavailable("Memory storage is unavailable.") from None
    except (OSError, UnicodeError):
        raise MemoryUnavailable("Memory storage is unavailable.") from None


@contextmanager
def _write_transaction(conn: sqlite3.Connection) -> Generator[None]:
    conn.execute("BEGIN IMMEDIATE")
    try:
        yield
        conn.execute("COMMIT")
    except BaseException:
        if conn.in_transaction:
            conn.execute("ROLLBACK")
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


def _has_schema(conn: sqlite3.Connection) -> bool:
    schema = {
        name: (kind, sql)
        for name, kind, sql in conn.execute(
            "SELECT name, type, sql FROM sqlite_schema WHERE name IN ('memory_documents', 'memory_fts')"
        )
    }
    if not schema:
        return False
    if len(schema) != 2:
        raise MemoryUnavailable("Memory storage schema is incomplete.")
    # A same-named ordinary index table could accept inserts but cannot answer MATCH.
    if schema != {
        "memory_documents": ("table", _CREATE_DOCUMENTS.strip()),
        "memory_fts": ("table", _CREATE_FTS),
    }:
        raise MemoryUnavailable("Memory storage schema is incompatible.")
    return True


def _prepare_rank_index(conn: sqlite3.Connection) -> bool:
    if conn.execute(
        "SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = 'memory_document_rank'"
    ).fetchone():
        return True
    # An older database is still readable while another connection holds the writer lock.
    conn.execute("PRAGMA busy_timeout = 0")
    try:
        conn.execute(_CREATE_RANK_INDEX)
    except sqlite3.Error as exc:
        if not _is_busy(exc):
            raise
        return False
    finally:
        conn.execute(f"PRAGMA busy_timeout = {round(_BUSY_SECONDS * 1000)}")
    return True


def _lookup(conn: sqlite3.Connection, request: Lookup) -> Document | None:
    sources = sorted(request.sources)
    if not sources:
        return None
    row = conn.execute(
        f"SELECT {_FIELDS} FROM memory_documents WHERE id = ? AND source IN ({_marks(len(sources))})",
        (request.id, *sources),
    ).fetchone()
    return Document(**dict(row)) if row is not None else None


def _search(
    conn: sqlite3.Connection, request: Search, *, rank_index: bool
) -> list[Hit]:
    if not 1 <= request.limit <= 10:
        raise InvalidMemory("Memory search limit must be between 1 and 10.")
    stages = search_stages(request.text)
    sources = sorted(request.sources)
    if not sources:
        return []

    hits: list[Hit] = []
    seen: list[int] = []
    scoped = () if request.sources == _ALL_SOURCES else tuple(sources)
    visibility = f"AND d.source IN ({_marks(len(scoped))})" if scoped else ""
    # Rank candidates from the covering index before fetching the winning documents.
    index = "INDEXED BY memory_document_rank" if rank_index else ""
    for stage in stages:
        exclude = f"AND d.rowid NOT IN ({_marks(len(seen))})" if seen else ""
        rows = conn.execute(
            f"""
            SELECT d.rowid
            FROM memory_fts JOIN memory_documents AS d {index} ON d.rowid = memory_fts.rowid
            WHERE memory_fts MATCH ? {visibility} {exclude}
            ORDER BY bm25(memory_fts),
                CASE d.source WHEN 'explicit' THEN 0 WHEN 'dream' THEN 1 ELSE 2 END,
                d.ts DESC, d.id
            LIMIT ?
            """,
            (stage.expression, *scoped, *seen, request.limit - len(hits)),
        ).fetchall()
        for (rowid,) in rows:
            row = conn.execute(
                """
                SELECT id, source, ts, session_id, message_uuid, summary,
                    CASE WHEN source = 'trace' THEN content END AS trace_content
                FROM memory_documents WHERE rowid = ?
                """,
                (rowid,),
            ).fetchone()
            hits.append(
                Hit(
                    id=row["id"],
                    source=row["source"],
                    ts=row["ts"],
                    session_id=row["session_id"],
                    message_uuid=row["message_uuid"],
                    summary=row["summary"]
                    if row["trace_content"] is None
                    else trace_excerpt(row["trace_content"], stage),
                )
            )
            seen.append(rowid)
        if len(hits) == request.limit:
            break
    return hits


class SQLiteKernel:
    def __init__(self, path: Path) -> None:
        self._path = path
        self._writer = ThreadPoolExecutor(
            max_workers=1, thread_name_prefix="wing-memory-writer"
        )
        self._connection: sqlite3.Connection | None = None
        self._read_uri: str | None = None
        self._rank_index = False
        self._ready: asyncio.Future[None] | None = None
        self._pending: set[asyncio.Task[object]] = set()
        self._closing: asyncio.Task[None] | None = None

    async def save(self, document: Document) -> None:
        await self._submit(partial(self._save, document), write=True)

    @overload
    async def query(self, request: Search) -> list[Hit]: ...

    @overload
    async def query(self, request: Lookup) -> Document | None: ...

    async def query(self, request: Search | Lookup) -> list[Hit] | Document | None:
        return await self._submit(partial(self._query, request))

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
            self._ready = loop.run_in_executor(self._writer, _checked, self._open)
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

    def _open(self) -> None:
        path = self._path.absolute()
        if "\0" in str(path):
            raise MemoryUnavailable("Memory storage path is invalid.")
        prepare_memory_database(path)
        conn = sqlite3.connect(path, timeout=0, autocommit=True)
        try:
            _enable_wal(conn)
            conn.execute(f"PRAGMA busy_timeout = {round(_BUSY_SECONDS * 1000)}")
            conn.execute("PRAGMA synchronous = FULL")
            if not _has_schema(conn):
                with _write_transaction(conn):
                    if not _has_schema(conn):
                        conn.execute(_CREATE_DOCUMENTS)
                        conn.execute(_CREATE_FTS)
                        conn.execute(_CREATE_RANK_INDEX)
            self._rank_index = _prepare_rank_index(conn)
        except BaseException:
            conn.close()
            raise
        self._connection = conn
        self._read_uri = f"{path.as_uri()}?mode=ro"

    def _save(self, document: Document) -> None:
        conn = self._connection
        assert conn is not None
        index = index_text(document.summary, document.content)
        values = (
            document.id,
            document.source,
            document.content,
            document.summary,
            document.ts,
            document.session_id,
            document.message_uuid,
            document.model_name,
            document.workspace,
        )
        with _write_transaction(conn):
            row = conn.execute(
                f"""
                INSERT INTO memory_documents ({_FIELDS}) VALUES ({_marks(len(values))})
                ON CONFLICT(id) DO NOTHING RETURNING rowid
                """,
                values,
            ).fetchone()
            if row is not None:
                conn.execute(
                    "INSERT INTO memory_fts(rowid, exact, words) VALUES (?, ?, ?)",
                    (row[0], *index),
                )
            else:
                existing = conn.execute(
                    f"SELECT {_FIELDS} FROM memory_documents WHERE id = ?",
                    (document.id,),
                ).fetchone()
                if existing != values:
                    log.warning("Immutable memory document conflict.")
                    raise MemoryConflict("Memory document ID is already in use.")

    def _query(self, request: Search | Lookup) -> list[Hit] | Document | None:
        uri = self._read_uri
        assert uri is not None
        with closing(
            sqlite3.connect(uri, uri=True, timeout=_BUSY_SECONDS, autocommit=True)
        ) as conn:
            conn.row_factory = sqlite3.Row
            if isinstance(request, Lookup):
                return _lookup(conn, request)
            conn.execute("BEGIN")
            return _search(conn, request, rank_index=self._rank_index)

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
            self._connection.close()
            self._connection = None
