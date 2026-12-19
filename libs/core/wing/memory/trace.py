"""Incrementally index file session history through the shared memory service."""

from __future__ import annotations

import asyncio
import sqlite3
from collections.abc import Generator
from contextlib import closing
from dataclasses import astuple, dataclass, field
from itertools import islice
from pathlib import Path

from wing.common.logger import log
from wing.memory.service import MemoryService
from wing.memory.trace_projection import TraceCounts, TraceProjection
from wing.memory.types import Document, MemoryConflict
from wing.store.base import UNREADABLE_HISTORY_ERRORS
from wing.store.file import FileSessionStore
from wing.store.history import HistoryReader, HistoryShrank
from wing.telemetry.registry import registry

_DISCOVERY_LIMIT = 16
_ACTIVE_PER_FORMAT = 4
_READ_BYTES = 512 * 1024
_READ_LINES = 32
_SAVE_LIMIT = 32
_BACKFILL = "轨迹索引尚未追平"

_coverage = registry.gauge(
    "wing_memory_trace_attribution_ratio",
    "Fraction of trace actions with recorded attribution",
    ("field",),
)


@dataclass
class _Cursor:
    offset: int = 0
    gzip_key: str | None = None
    paused: bool = False
    counts: TraceCounts = field(default_factory=TraceCounts)


class _Cursors:
    def __init__(self, path: Path) -> None:
        self.path = path
        self.root = ""

    def _connect(self) -> sqlite3.Connection:
        return sqlite3.connect(self.path, timeout=1)

    def initialize(self, root: Path) -> tuple[int, TraceCounts]:
        self.root = str(root.resolve())
        self.path.parent.mkdir(parents=True, exist_ok=True)
        with closing(self._connect()) as db, db:
            db.execute("""CREATE TABLE IF NOT EXISTS trace_cursors (
                root TEXT NOT NULL, session_id TEXT NOT NULL,
                offset INTEGER NOT NULL, gzip_key TEXT, paused INTEGER NOT NULL,
                bad INTEGER NOT NULL, unmatched INTEGER NOT NULL,
                model_known INTEGER NOT NULL, model_total INTEGER NOT NULL,
                workspace_known INTEGER NOT NULL, workspace_total INTEGER NOT NULL,
                PRIMARY KEY (root, session_id)
            ) WITHOUT ROWID""")
            paused, *counts = db.execute(
                """SELECT coalesce(sum(paused), 0),
                coalesce(sum(bad), 0), coalesce(sum(unmatched), 0),
                coalesce(sum(model_known), 0), coalesce(sum(model_total), 0),
                coalesce(sum(workspace_known), 0), coalesce(sum(workspace_total), 0)
                FROM trace_cursors WHERE root = ?""",
                (self.root,),
            ).fetchone()
        return paused, TraceCounts(*counts)

    def load(self, session_id: str) -> _Cursor:
        with closing(self._connect()) as db:
            row = db.execute(
                """SELECT offset, gzip_key, paused, bad, unmatched,
                model_known, model_total, workspace_known, workspace_total
                FROM trace_cursors WHERE root = ? AND session_id = ?""",
                (self.root, session_id),
            ).fetchone()
        if row is None:
            return _Cursor()
        offset, gzip_key, paused, *counts = row
        return _Cursor(offset, gzip_key, bool(paused), TraceCounts(*counts))

    def save(self, session_id: str, cursor: _Cursor) -> None:
        with closing(self._connect()) as db, db:
            db.execute(
                """INSERT INTO trace_cursors VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT (root, session_id) DO UPDATE SET
                    offset = excluded.offset, gzip_key = excluded.gzip_key,
                    paused = excluded.paused, bad = excluded.bad, unmatched = excluded.unmatched,
                    model_known = excluded.model_known, model_total = excluded.model_total,
                    workspace_known = excluded.workspace_known, workspace_total = excluded.workspace_total""",
                (
                    self.root,
                    session_id,
                    cursor.offset,
                    cursor.gzip_key,
                    cursor.paused,
                    *astuple(cursor.counts),
                ),
            )


def _add_counts(total: TraceCounts, delta: TraceCounts) -> TraceCounts:
    return TraceCounts(
        *(
            left + right
            for left, right in zip(astuple(total), astuple(delta), strict=True)
        )
    )


@dataclass
class _Batch:
    offset: int
    docs: list[Document]
    counts: TraceCounts
    eof: bool
    saved: int = 0


@dataclass
class _Work:
    reader: HistoryReader
    cursor: _Cursor
    projection: TraceProjection
    batch: _Batch | None = None

    def read(self, root: str, session_id: str) -> _Batch:
        result = self.reader.read(
            self.cursor.offset, max_bytes=_READ_BYTES, max_lines=_READ_LINES
        )
        counts = TraceCounts()
        evidence = [
            item
            for line in result.lines
            for item in self.projection.consume(line, counts)
        ]
        if result.eof and not result.partial:
            evidence.extend(self.projection.finish(counts))
        docs = []
        for item in evidence:
            counts.model_known += item.model is not None
            counts.model_total += item.title != "User"
            counts.workspace_known += item.workspace is not None
            counts.workspace_total += 1
            docs.extend(item.documents(root, session_id))
        return _Batch(self.projection.offset, docs, counts, result.eof)


class TraceIndexer:
    """Own one non-reentrant trace step and the readers it advances."""

    def __init__(
        self, store: FileSessionStore, memory: MemoryService, path: Path
    ) -> None:
        self._store = store
        self._memory = memory
        self._cursors = _Cursors(path)
        self._scan: Generator[str, None, None] | None = None
        self._task: asyncio.Task[None] | None = None
        self._closing: asyncio.Task[None] | None = None
        self._active: dict[str, _Work] = {}
        self._retrying: dict[str, str] = {}
        self._fault: str | None = None
        self._counts = TraceCounts()
        self._paused = 0
        self._ready = False
        self._pending_scan = True
        self._deferred = False
        self._publish()

    def tick(self) -> None:
        """Start one bounded step when the previous step has settled."""
        if self._closing is None and (self._task is None or self._task.done()):
            self._task = asyncio.create_task(self._step(), name="memory-trace")

    async def close(self) -> None:
        if self._closing is None:
            self._closing = asyncio.create_task(self._shutdown())
        await asyncio.shield(self._closing)

    async def _shutdown(self) -> None:
        if self._task is not None:
            await self._task
        await asyncio.to_thread(self._close_readers)

    def _close_readers(self) -> None:
        if self._scan is not None:
            self._scan.close()
            self._scan = None
        for work in self._active.values():
            work.reader.close()
        self._active.clear()

    async def _step(self) -> None:
        try:
            if not self._ready:
                self._paused, self._counts = await asyncio.to_thread(
                    self._cursors.initialize, self._store.root
                )
                self._ready = True
            active = set(self._active)
            for session_id in self._active.copy():
                if self._closing is not None:
                    return
                await self._visit(session_id)
            if self._closing is not None:
                return
            if self._scan is None:
                self._scan = self._store.iter_history_session_ids()
                self._deferred = False
            scan = self._scan
            session_ids = await asyncio.to_thread(
                lambda: list(islice(scan, _DISCOVERY_LIMIT))
            )
            for session_id in dict.fromkeys(session_ids):
                if self._closing is not None:
                    return
                if session_id not in active:
                    await self._visit(session_id)
            if len(session_ids) < _DISCOVERY_LIMIT:
                self._scan = None
                self._pending_scan = self._deferred
            self._fault = None
        except Exception as exc:
            reason = type(exc).__name__
            if self._fault != reason:
                log.warning(f"Trace discovery failed ({reason})")
            self._fault = reason
            self._pending_scan = True
            if self._scan is not None:
                await asyncio.to_thread(self._scan.close)
                self._scan = None
        finally:
            self._publish()

    async def _visit(self, session_id: str) -> None:
        cursor = None
        try:
            work = self._active.get(session_id)
            if work is None:
                cursor = await asyncio.to_thread(self._cursors.load, session_id)
                if cursor.paused:
                    self._retrying.pop(session_id, None)
                    return
                reader = await asyncio.to_thread(
                    self._store.open_history_reader, session_id
                )
                if reader is None:
                    if cursor.offset:
                        raise HistoryShrank
                    self._retrying.pop(session_id, None)
                    return
                if (
                    reader.gzip_key is not None
                    and reader.gzip_key == cursor.gzip_key
                    or reader.upper is not None
                    and reader.upper == cursor.offset
                ):
                    await asyncio.to_thread(reader.close)
                    self._retrying.pop(session_id, None)
                    return
                compressed = reader.gzip_key is not None
                if (
                    sum(
                        (item.reader.gzip_key is not None) == compressed
                        for item in self._active.values()
                    )
                    >= _ACTIVE_PER_FORMAT
                ):
                    await asyncio.to_thread(reader.close)
                    self._deferred = True
                    return
                work = _Work(reader, cursor, TraceProjection(cursor.offset))
                self._active[session_id] = work
            cursor = work.cursor
            await self._advance(session_id, work)
        except (HistoryShrank, MemoryConflict) as exc:
            assert cursor is not None
            try:
                await asyncio.to_thread(
                    self._cursors.save,
                    session_id,
                    _Cursor(cursor.offset, cursor.gzip_key, True, cursor.counts),
                )
            except (OSError, sqlite3.Error) as save_error:
                self._retry(session_id, save_error)
            else:
                self._paused += 1
                self._retrying.pop(session_id, None)
                log.warning(f"Trace source paused ({type(exc).__name__})")
                self._publish()
            await self._drop(session_id)
        except Exception as exc:
            self._retry(session_id, exc)
            await self._drop(session_id)

    async def _advance(self, session_id: str, work: _Work) -> None:
        if work.batch is None:
            work.batch = await asyncio.to_thread(
                work.read, self._cursors.root, session_id
            )
        batch = work.batch
        for document in batch.docs[batch.saved : batch.saved + _SAVE_LIMIT]:
            if self._closing is not None:
                return
            await self._memory.save(document)
            batch.saved += 1
        if batch.saved != len(batch.docs):
            return
        key = work.reader.gzip_key if batch.eof else None
        if batch.offset != work.cursor.offset or key != work.cursor.gzip_key:
            cursor = _Cursor(
                batch.offset, key, False, _add_counts(work.cursor.counts, batch.counts)
            )
            await asyncio.to_thread(self._cursors.save, session_id, cursor)
            work.cursor = cursor
            self._counts = _add_counts(self._counts, batch.counts)
        work.batch = None
        if batch.eof:
            await self._drop(session_id)
            self._retrying.pop(session_id, None)

    async def _drop(self, session_id: str) -> None:
        if (work := self._active.pop(session_id, None)) is not None:
            await asyncio.to_thread(work.reader.close)

    def _retry(self, session_id: str, error: Exception) -> None:
        reason = (
            "history read"
            if isinstance(error, UNREADABLE_HISTORY_ERRORS)
            else type(error).__name__
        )
        if self._retrying.get(session_id) != reason:
            log.warning(f"Trace source will retry ({reason})")
        self._retrying[session_id] = reason
        self._publish()

    def _publish(self) -> None:
        warnings = []
        if self._pending_scan or self._deferred or self._active:
            warnings.append(_BACKFILL)
        if self._fault is not None:
            warnings.append("轨迹索引暂时无法扫描历史，将重试")
        if self._retrying:
            warnings.append(
                f"轨迹索引有 {len(self._retrying)} 个来源暂时不可用，将重试"
            )
        if self._paused:
            warnings.append(
                f"轨迹索引已暂停 {self._paused} 个历史来源，请检查日志并重建轨迹索引"
            )
        if self._counts.bad or self._counts.unmatched:
            warnings.append(
                f"轨迹索引已跳过 {self._counts.bad} 条异常记录和 {self._counts.unmatched} 条未配对工具记录"
            )
        self._memory.trace_warnings = warnings
        for name, known, total in (
            ("model_name", self._counts.model_known, self._counts.model_total),
            ("workspace", self._counts.workspace_known, self._counts.workspace_total),
        ):
            if total:
                _coverage.set(known / total, field=name)
