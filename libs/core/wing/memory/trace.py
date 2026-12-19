"""Incrementally index file session history through the shared memory service."""

from __future__ import annotations

import asyncio
import sqlite3
from collections.abc import Generator
from contextlib import ExitStack, closing
from dataclasses import astuple, dataclass, field
from itertools import islice
from pathlib import Path

from wing.common.logger import log
from wing.memory.service import MemoryService
from wing.memory.sqlite import prepare_memory_database
from wing.memory.trace_projection import TraceCounts, TraceProjection
from wing.memory.types import Document, MemoryConflict
from wing.store.base import UNREADABLE_HISTORY_ERRORS
from wing.store.file import FileSessionStore
from wing.store.history import HistoryReader, HistoryShrank, HistoryTooLarge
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
        prepare_memory_database(self.path)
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

    def session_ids(self, after: str) -> list[str]:
        with closing(self._connect()) as db:
            rows = db.execute(
                """SELECT session_id FROM trace_cursors
                WHERE root = ? AND session_id > ? AND offset > 0 AND paused = 0
                ORDER BY session_id LIMIT ?""",
                (self.root, after, _DISCOVERY_LIMIT),
            )
            return [row[0] for row in rows]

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
    partial: bool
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
        return _Batch(self.projection.offset, docs, counts, result.eof, result.partial)


_Discovery = Generator[str | None, None, None]


def _discover_page(scan: _Discovery) -> tuple[list[str], bool, OSError | None]:
    ids = []
    for _ in range(_DISCOVERY_LIMIT):
        try:
            session_id = next(scan)
        except StopIteration:
            return ids, True, None
        except OSError as error:
            return ids, False, error
        if session_id is not None:
            ids.append(session_id)
    return ids, False, None


class TraceIndexer:
    """Own one non-reentrant trace step and the readers it advances."""

    def __init__(
        self, store: FileSessionStore, memory: MemoryService, path: Path
    ) -> None:
        self._store = store
        self._memory = memory
        self._cursors = _Cursors(path)
        self._scans: dict[bool, _Discovery] = {}
        self._scan_faults: set[bool] = set()
        self._pending_scan = {False, True}
        self._cursor_after = ""
        self._waiting: dict[str, None] = {}
        self._task: asyncio.Task[None] | None = None
        self._closing: asyncio.Task[None] | None = None
        self._active: dict[str, _Work] = {}
        self._retrying: dict[str, str] = {}
        self._partial: dict[str, str] = {}
        self._oversized: dict[str, str] = {}
        self._fault: str | None = None
        self._counts = TraceCounts()
        self._paused = 0
        self._ready = False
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
        try:
            if self._task is not None:
                await self._task
            for session_id, work in self._active.copy().items():
                if work.batch is not None and work.batch.saved:
                    await self._visit(session_id)
        finally:
            await asyncio.to_thread(self._close_readers)

    def _close_readers(self) -> None:
        with ExitStack() as resources:
            for scan in self._scans.values():
                resources.callback(scan.close)
            for work in self._active.values():
                resources.callback(work.reader.close)
            self._scans.clear()
            self._active.clear()

    async def _step(self) -> None:
        try:
            if not self._ready:
                self._paused, self._counts = await asyncio.to_thread(
                    self._cursors.initialize, self._store.root
                )
                self._ready = True
            visited = set(self._active)
            for session_id in self._active.copy():
                if self._closing is not None:
                    return
                await self._visit(session_id)
            if self._closing is not None:
                return
            for archived in (False, True):
                self._enqueue(await self._discover(archived), visited)
            ids = await asyncio.to_thread(self._cursors.session_ids, self._cursor_after)
            self._cursor_after = ids[-1] if len(ids) == _DISCOVERY_LIMIT else ""
            self._enqueue(ids, visited)
            for session_id in list(islice(self._waiting, 3 * _DISCOVERY_LIMIT)):
                if self._closing is not None:
                    return
                if session_id in visited:
                    continue
                self._waiting.pop(session_id)
                if not await self._visit(session_id):
                    self._waiting[session_id] = None
            self._fault = None
        except Exception as exc:
            reason = type(exc).__name__
            if self._fault != reason:
                log.warning(f"Trace reconciliation failed ({reason})")
            self._fault = reason
        finally:
            self._publish()

    def _enqueue(self, ids: list[str], visited: set[str]) -> None:
        for session_id in ids:
            if session_id not in visited:
                self._waiting.setdefault(session_id, None)

    async def _discover(self, archived: bool) -> list[str]:
        scan = self._scans.get(archived)
        if scan is None:
            scan = self._store.iter_history_session_ids(archived=archived)
            self._scans[archived] = scan
        ids, done, failure = await asyncio.to_thread(_discover_page, scan)
        if done or failure is not None:
            await asyncio.to_thread(self._scans.pop(archived).close)
        if failure is not None:
            if archived not in self._scan_faults:
                log.warning(
                    f"Trace discovery failed ({type(failure).__name__}, archived={archived})"
                )
            self._scan_faults.add(archived)
            self._publish()
        elif done:
            self._scan_faults.discard(archived)
            self._pending_scan.discard(archived)
        return ids

    async def _visit(self, session_id: str) -> bool:
        cursor = None
        work = self._active.get(session_id)
        try:
            if work is None:
                cursor = await asyncio.to_thread(self._cursors.load, session_id)
                if cursor.paused:
                    self._healthy(session_id)
                    return True
                reader = await asyncio.to_thread(
                    self._store.open_history_reader, session_id
                )
                if reader is None:
                    if cursor.offset:
                        raise HistoryShrank
                    self._healthy(session_id)
                    return True
                if reader.key in (
                    self._partial.get(session_id),
                    self._oversized.get(session_id),
                ):
                    await asyncio.to_thread(reader.close)
                    return True
                if (
                    reader.gzip_key is not None
                    and reader.gzip_key == cursor.gzip_key
                    or reader.upper is not None
                    and reader.upper == cursor.offset
                ):
                    await asyncio.to_thread(reader.close)
                    self._healthy(session_id)
                    return True
                compressed = reader.gzip_key is not None
                if (
                    sum(
                        (item.reader.gzip_key is not None) == compressed
                        for item in self._active.values()
                    )
                    >= _ACTIVE_PER_FORMAT
                ):
                    await asyncio.to_thread(reader.close)
                    return False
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
                self._healthy(session_id)
                log.warning(f"Trace source paused ({type(exc).__name__})")
                self._publish()
            await self._drop(session_id)
        except HistoryTooLarge as exc:
            assert work is not None
            self._oversized[session_id] = work.reader.key
            log.warning(str(exc))
            self._publish()
            await self._drop(session_id)
        except Exception as exc:
            self._retry(session_id, exc)
            await self._drop(session_id)
        return True

    async def _advance(self, session_id: str, work: _Work) -> None:
        if work.batch is None:
            work.batch = await asyncio.to_thread(
                work.read, self._cursors.root, session_id
            )
        batch = work.batch
        if self._closing is not None and batch.docs and not batch.saved:
            return
        stop = min(len(batch.docs), batch.saved + _SAVE_LIMIT)
        while batch.saved < len(batch.docs):
            if batch.saved >= stop and self._closing is None:
                return
            await self._memory.save(batch.docs[batch.saved])
            batch.saved += 1
        key = work.reader.gzip_key if batch.eof and not batch.partial else None
        if batch.offset != work.cursor.offset or (
            batch.eof and key != work.cursor.gzip_key
        ):
            cursor = _Cursor(
                batch.offset, key, False, _add_counts(work.cursor.counts, batch.counts)
            )
            await asyncio.to_thread(self._cursors.save, session_id, cursor)
            work.cursor = cursor
            self._counts = _add_counts(self._counts, batch.counts)
        work.batch = None
        if batch.eof:
            await self._drop(session_id)
            self._healthy(session_id)
            if batch.partial:
                self._partial[session_id] = work.reader.key
        elif work.reader.gzip_key is None and work.reader.at_offset(batch.offset):
            await self._drop(session_id)
            self._waiting[session_id] = None

    def _healthy(self, session_id: str) -> None:
        self._retrying.pop(session_id, None)
        self._oversized.pop(session_id, None)
        self._partial.pop(session_id, None)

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
        if self._pending_scan or self._waiting or self._active or self._partial:
            warnings.append(_BACKFILL)
        if self._fault is not None or self._scan_faults:
            warnings.append("轨迹索引暂时无法扫描历史，将重试")
        if self._retrying:
            warnings.append(
                f"轨迹索引有 {len(self._retrying)} 个来源暂时不可用，将重试"
            )
        if self._oversized:
            warnings.append(
                f"轨迹索引有 {len(self._oversized)} 个来源的单条记录或工具组超出读取容量，日志变更后会重试"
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
