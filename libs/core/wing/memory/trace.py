"""Incrementally index file session history through the shared memory service."""

from __future__ import annotations

import asyncio
from collections.abc import Generator
from contextlib import ExitStack
from dataclasses import astuple, dataclass, replace
from itertools import islice
from pathlib import Path

from wing.common.logger import log
from wing.memory.service import MemoryService
from wing.memory.trace_cursor import (
    TRACE_LAGGING_WARNING,
    TraceCounts,
    TraceCursor,
    TraceCursors,
    TraceSourceSnapshot,
)
from wing.memory.trace_projection import TraceProjection
from wing.memory.types import (
    MemoryConflict,
    MemoryTraceRepairInProgress,
    MemoryTraceRootMismatch,
    MemoryTraceSourceNotFound,
    MemoryTraceStateUnavailable,
    MemoryUnavailable,
    MemoryWriteUnconfirmed,
    TraceRepairPlan,
    TraceRepairResult,
    TraceSegment,
    TraceSourceStatus,
)
from wing.store.base import UNREADABLE_HISTORY_ERRORS
from wing.store.file import FileSessionStore
from wing.store.history import (
    HistoryChanged,
    HistoryReader,
    HistoryShrank,
    HistoryTooLarge,
)
from wing.telemetry.registry import registry

_DISCOVERY_LIMIT = 16
_ACTIVE_PER_FORMAT = 4
_READ_BYTES = 512 * 1024
_READ_LINES = 32
_SAVE_LIMIT = 32
_SAVE_BYTES = 256 * 1024
_REPAIR_TIMEOUT = 30
_coverage = registry.gauge(
    "wing_memory_trace_attribution_ratio",
    "Fraction of trace actions with recorded attribution",
    ("field",),
)


def _add_counts(total: TraceCounts, delta: TraceCounts) -> TraceCounts:
    return TraceCounts(
        *(
            left + right
            for left, right in zip(astuple(total), astuple(delta), strict=True)
        )
    )


@dataclass
class _SaveBudget:
    remaining: int

    def take(self, segment: TraceSegment) -> bool:
        size = len(segment.content.encode("utf-8"))
        if size > self.remaining:
            return False
        self.remaining -= size
        return True


@dataclass
class _Batch:
    offset: int
    prefix: bytes | None
    segments: list[TraceSegment]
    counts: TraceCounts
    eof: bool
    partial: bool
    damaged_tail: bool
    saved: int = 0


@dataclass
class _Work:
    reader: HistoryReader
    cursor: TraceCursor
    projection: TraceProjection
    verifying_pending: bool = False
    batch: _Batch | None = None

    def read(self, root: str, session_id: str) -> _Batch:
        result = self.reader.read(max_bytes=_READ_BYTES, max_lines=_READ_LINES)
        counts = TraceCounts()
        evidence = [
            item
            for line in result.lines
            for item in self.projection.consume(line, counts)
        ]
        partial = result.partial or (
            result.eof and not self.reader.frozen and self.projection.pending_tools
        )
        if result.eof and not partial:
            evidence.extend(
                self.projection.finish(counts, damaged_tail=result.damaged_tail)
            )
        segments = []
        for item in evidence:
            counts.model_known += item.model is not None
            counts.model_total += item.title != "User"
            counts.workspace_known += item.workspace is not None
            counts.workspace_total += 1
            segments.extend(item.segments(root, session_id))
        return _Batch(
            self.projection.offset,
            self.projection.prefix,
            segments,
            counts,
            result.eof,
            partial,
            result.damaged_tail,
        )


_Discovery = Generator[str | None, None, None]


@dataclass
class _Scan:
    entries: _Discovery
    version: str | None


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
        self, store: FileSessionStore, memory: MemoryService, cursors: TraceCursors
    ) -> None:
        self._store = store
        self._memory = memory
        self._cursors = cursors
        self._root = ""
        self._scans: dict[bool, _Scan] = {}
        self._covered: dict[bool, str | None] = {}
        self._source_ids: set[str] = set()
        self._source_ids_by_root: dict[bool, set[str]] = {False: set(), True: set()}
        self._source_versions: dict[bool, str | None] = {}
        self._scan_faults: set[bool] = set()
        self._pending_scan = {False, True}
        self._cursor_after = ""
        self._waiting: dict[str, None] = {}
        self._task: asyncio.Task[None] | None = None
        self._closing: asyncio.Task[None] | None = None
        self._repair_barrier = asyncio.Lock()
        self._repair_pending: set[str] = set()
        self._active: dict[str, _Work] = {}
        self._retrying: dict[str, str] = {}
        self._missing: set[str] = set()
        self._recheck: dict[str, None] = {}
        self._tails: dict[str, tuple[str, bool]] = {}
        self._oversized: dict[str, str] = {}
        self._fault: str | None = None
        self._counts = TraceCounts()
        self._paused: set[str] = set()
        self._ready = False
        self._publish()

    def tick(self) -> None:
        """Start one bounded step when the previous step has settled."""
        if (
            self._closing is None
            and not self._repair_barrier.locked()
            and (self._task is None or self._task.done())
        ):
            self._task = asyncio.create_task(self._step(), name="memory-trace")

    async def close(self) -> None:
        if self._closing is None:
            self._closing = asyncio.create_task(self._shutdown())
        await asyncio.shield(self._closing)

    async def _ensure_ready(self) -> None:
        if self._ready:
            return
        self._root, self._paused, self._counts = await self._cursors.initialize()
        self._ready = True
        self._publish()

    async def _history_exists(self, session_id: str) -> bool:
        try:
            reader = await asyncio.to_thread(
                self._store.open_history_reader, session_id
            )
        except OSError:
            raise MemoryUnavailable(
                "Trace history source state is unavailable."
            ) from None
        if reader is None:
            return False
        try:
            await asyncio.to_thread(reader.close)
        except OSError:
            raise MemoryUnavailable(
                "Trace history source state is unavailable."
            ) from None
        return True

    def _status(
        self, snapshot: TraceSourceSnapshot, source_exists: bool
    ) -> TraceSourceStatus:
        cursor = snapshot.cursor
        if self._fault is not None or self._scan_faults:
            raise MemoryTraceStateUnavailable(
                "Trace source state is unavailable while history scanning is failing."
            )
        if (
            snapshot.session_id in self._missing
            or not source_exists
            and cursor is not None
        ):
            state = "missing"
            reason = "history source is missing"
        elif snapshot.session_id in self._retrying:
            state = "retrying"
            reason = self._retrying[snapshot.session_id]
        elif snapshot.session_id in self._oversized:
            state = "oversized"
            reason = "history record exceeds the trace reader limit"
        elif snapshot.session_id in self._repair_pending:
            state = "lagging"
            reason = "repair queued for reindex"
        elif (
            snapshot.session_id in self._paused or cursor is not None and cursor.paused
        ):
            state = "paused"
            reason = "history prefix changed after the cursor was confirmed"
        elif (
            cursor is None
            or snapshot.session_id in self._active
            or snapshot.session_id in self._waiting
            or snapshot.session_id in self._recheck
            or not cursor.settled
        ):
            state = "lagging"
            reason = "trace source has not reached a settled cursor"
        else:
            state = "healthy"
            reason = None
        return TraceSourceStatus(
            history_root=snapshot.root,
            session_id=snapshot.session_id,
            state=state,
            reason=reason,
            cursor_offset=cursor.offset if cursor is not None else 0,
            pending_offset=cursor.pending_offset if cursor is not None else 0,
            indexed_segments=snapshot.trace_rows,
            projection_version=snapshot.projection_version,
            source_exists=source_exists,
        )

    async def inspect_source(self, session_id: str) -> TraceSourceStatus:
        await self._ensure_ready()
        snapshot = await self._cursors.inspect(session_id)
        source_exists = await self._history_exists(session_id)
        known = (
            source_exists
            or snapshot.cursor is not None
            or snapshot.trace_rows > 0
            or session_id in self._missing
            or session_id in self._repair_pending
        )
        if not known:
            raise MemoryTraceSourceNotFound("Trace history source was not found.")
        return self._status(snapshot, source_exists)

    async def _history_ids(self) -> list[str]:
        def collect(archived: bool) -> set[str]:
            ids: set[str] = set()
            scan = self._store.iter_history_session_ids(archived=archived)
            try:
                ids.update(session_id for session_id in scan if session_id is not None)
            finally:
                scan.close()
            return ids

        try:
            for archived in (False, True):
                version = await asyncio.to_thread(
                    self._store.history_directory_version, archived=archived
                )
                if self._source_versions.get(archived) != version:
                    self._source_ids_by_root[archived] = await asyncio.to_thread(
                        collect, archived
                    )
                    self._source_ids = set().union(*self._source_ids_by_root.values())
                    self._source_versions[archived] = version
            return sorted(self._source_ids)
        except OSError:
            raise MemoryUnavailable(
                "Trace history source state is unavailable."
            ) from None

    async def inspect_sources(
        self, after: str, limit: int
    ) -> tuple[list[TraceSourceStatus], str | None]:
        await self._ensure_ready()
        ids = set(await self._cursors.session_ids(after, limit + 1))
        ids.update(await self._history_ids())
        selected = sorted(session_id for session_id in ids if session_id > after)[
            : limit + 1
        ]
        statuses = []
        snapshots = await self._cursors.inspect_many(selected[:limit])
        for snapshot in snapshots:
            source_exists = await self._history_exists(snapshot.session_id)
            known = (
                source_exists
                or snapshot.cursor is not None
                or snapshot.trace_rows > 0
                or snapshot.session_id in self._missing
                or snapshot.session_id in self._repair_pending
            )
            if known:
                statuses.append(self._status(snapshot, source_exists))
        next_session_id = selected[limit - 1] if len(selected) > limit else None
        return statuses, next_session_id

    async def repair_source(
        self, history_root: str | None, session_id: str, *, confirm: bool, dry_run: bool
    ) -> TraceRepairResult:
        await self._ensure_ready()
        if history_root is not None:
            try:
                normalized_root = str(Path(history_root).expanduser().resolve())
            except (OSError, RuntimeError):
                raise MemoryTraceRootMismatch(
                    "history_root cannot be normalized."
                ) from None
            if normalized_root != self._root:
                raise MemoryTraceRootMismatch(
                    "history_root does not match the configured history root."
                )
        if session_id in self._repair_pending or self._repair_barrier.locked():
            raise MemoryTraceRepairInProgress("Trace repair is already in progress.")
        status = await self.inspect_source(session_id)
        snapshot = await self._cursors.inspect(session_id)
        plan = TraceRepairPlan(
            history_root=status.history_root,
            session_id=session_id,
            trace_rows=status.indexed_segments,
            cursor_present=snapshot.cursor is not None,
            action="reset_and_reindex",
            requires_confirmation=not (confirm and not dry_run),
        )
        if not confirm or dry_run:
            return TraceRepairResult(
                plan=plan,
                executed=False,
                trace_rows_deleted=0,
                cursor_deleted=False,
                queued=False,
                source_exists=status.source_exists,
            )
        async with self._repair_barrier:
            if session_id in self._repair_pending:
                raise MemoryTraceRepairInProgress(
                    "Trace repair is already in progress."
                )
            task = self._task
            if task is not None and not task.done():
                await asyncio.shield(task)
            await self._drop(session_id)
            self._waiting.pop(session_id, None)
            self._retrying.pop(session_id, None)
            self._missing.discard(session_id)
            self._recheck.pop(session_id, None)
            self._tails.pop(session_id, None)
            self._oversized.pop(session_id, None)
            self._paused.discard(session_id)
            try:
                trace_rows, cursor_deleted = await asyncio.wait_for(
                    self._cursors.reset(session_id), timeout=_REPAIR_TIMEOUT
                )
                _, self._paused, self._counts = await self._cursors.initialize()
            except TimeoutError as exc:
                self._retry(session_id, exc)
                raise MemoryWriteUnconfirmed(
                    "Trace repair reset could not be confirmed. It may have committed. "
                    "Run memory doctor before retrying."
                ) from None
            except Exception as exc:
                self._retry(session_id, exc)
                raise
            queued = status.source_exists
            if queued:
                self._repair_pending.add(session_id)
                self._recheck[session_id] = None
            else:
                self._missing.add(session_id)
            self._publish()
            return TraceRepairResult(
                plan=plan,
                executed=True,
                trace_rows_deleted=trace_rows,
                cursor_deleted=cursor_deleted,
                queued=queued,
                source_exists=status.source_exists,
            )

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
                resources.callback(scan.entries.close)
            for work in self._active.values():
                resources.callback(work.reader.close)
            self._scans.clear()
            self._active.clear()

    async def _step(self) -> None:
        try:
            if not self._ready:
                (
                    self._root,
                    self._paused,
                    self._counts,
                ) = await self._cursors.initialize()
                self._ready = True
            budget = _SaveBudget(_SAVE_BYTES)
            visited = set(self._active)
            for session_id in self._active.copy():
                if self._closing is not None:
                    return
                before = budget.remaining
                await self._visit(session_id, budget)
                if budget.remaining < before and session_id in self._active:
                    self._active[session_id] = self._active.pop(session_id)
            if self._closing is not None:
                return
            for archived in (False, True):
                self._enqueue(await self._discover(archived), visited)
            ids = await self._cursors.session_ids(self._cursor_after, _DISCOVERY_LIMIT)
            self._cursor_after = ids[-1] if len(ids) == _DISCOVERY_LIMIT else ""
            self._enqueue(ids, visited)
            transient = list(islice(self._recheck, _DISCOVERY_LIMIT))
            for session_id in transient:
                self._recheck.pop(session_id)
                self._recheck[session_id] = None
            self._enqueue(transient, visited)
            for session_id in list(islice(self._waiting, 4 * _DISCOVERY_LIMIT)):
                if self._closing is not None:
                    return
                if session_id in visited:
                    continue
                self._waiting.pop(session_id)
                if not await self._visit(session_id, budget):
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
        version = None
        ids: list[str] = []
        done = False
        try:
            version = await asyncio.to_thread(
                self._store.history_directory_version, archived=archived
            )
            if archived not in self._covered or self._covered[archived] != version:
                self._pending_scan.add(archived)
            if scan is None:
                scan = _Scan(
                    self._store.iter_history_session_ids(archived=archived), version
                )
                self._scans[archived] = scan
            ids, done, failure = await asyncio.to_thread(_discover_page, scan.entries)
        except OSError as error:
            failure = error
        if scan is not None and (done or failure is not None):
            self._scans.pop(archived)
            await asyncio.to_thread(scan.entries.close)
        if failure is not None:
            if archived not in self._scan_faults:
                log.warning(
                    f"Trace discovery failed ({type(failure).__name__}, archived={archived})"
                )
            self._scan_faults.add(archived)
            self._publish()
        elif done and scan is not None:
            self._scan_faults.discard(archived)
            self._covered[archived] = scan.version
            if scan.version == version:
                self._pending_scan.discard(archived)
        return ids

    async def _visit(self, session_id: str, budget: _SaveBudget | None = None) -> bool:
        work = self._active.get(session_id)
        cursor = work.cursor if work is not None else None
        rejected = work.reader.key if work is not None else ""
        try:
            if work is None:
                cursor = await self._cursors.load(session_id)
                reader = await asyncio.to_thread(
                    self._store.open_history_reader, session_id
                )
                if reader is None:
                    if (cursor.offset or cursor.pending_offset) and not (
                        cursor.paused and not cursor.rejected_version
                    ):
                        if session_id in self._missing:
                            raise HistoryShrank
                        self._retry(session_id, FileNotFoundError())
                        self._missing.add(session_id)
                    else:
                        self._healthy(session_id)
                    return True
                self._missing.discard(session_id)
                rejected = reader.key
                same_rejection = cursor.paused and cursor.rejected_version == rejected
                same_checkpoint = (
                    not cursor.paused
                    and cursor.settled
                    and cursor.version == reader.key
                    and (reader.compressed or reader.upper == cursor.offset)
                )
                unchanged = same_rejection or same_checkpoint
                if unchanged or reader.key in (
                    self._tails.get(session_id, ("", False))[0],
                    self._oversized.get(session_id),
                ):
                    await asyncio.to_thread(reader.close)
                    if unchanged:
                        self._healthy(session_id)
                    return True
                if (
                    sum(
                        item.reader.compressed == reader.compressed
                        for item in self._active.values()
                    )
                    >= _ACTIVE_PER_FORMAT
                ):
                    await asyncio.to_thread(reader.close)
                    return False
                pending = cursor.pending_offset > 0
                reader.resume(
                    cursor.pending_offset if pending else cursor.offset,
                    cursor.pending_prefix if pending else cursor.prefix,
                    cursor.version,
                    cursor.lineage,
                )
                work = _Work(
                    reader,
                    cursor,
                    TraceProjection(cursor.offset, cursor.prefix),
                    verifying_pending=pending,
                )
                self._active[session_id] = work
            await self._advance(session_id, work, budget)
        except (HistoryChanged, HistoryShrank, MemoryConflict) as exc:
            if work is not None:
                cursor = work.cursor
            assert cursor is not None
            try:
                await self._cursors.save(
                    session_id, replace(cursor, paused=True, rejected_version=rejected)
                )
            except (MemoryUnavailable, TimeoutError) as save_error:
                self._retry(session_id, save_error)
            else:
                self._paused.add(session_id)
                self._healthy(session_id)
                log.warning(f"Trace source {session_id} paused ({type(exc).__name__})")
                self._publish()
            await self._drop(session_id)
        except HistoryTooLarge as exc:
            assert work is not None
            self._repair_pending.discard(session_id)
            self._oversized[session_id] = work.reader.key
            self._recheck[session_id] = None
            log.warning(str(exc))
            self._publish()
            await self._drop(session_id)
        except Exception as exc:
            self._missing.discard(session_id)
            self._retry(session_id, exc)
            await self._drop(session_id)
        return True

    async def _verify_pending(self, session_id: str, work: _Work) -> bool:
        reader = work.reader
        cursor = work.cursor
        # Resume checks the pending prefix without consuming additional records.
        await asyncio.to_thread(reader.read, max_bytes=_READ_BYTES, max_lines=0)
        if not reader.at_offset(cursor.pending_offset):
            return False
        replay = await asyncio.to_thread(self._store.open_history_reader, session_id)
        if replay is None:
            raise FileNotFoundError(
                "history disappeared after pending prefix verification"
            )
        same_lineage = reader.lineage is not None and reader.lineage == replay.lineage
        if replay.key != reader.key and not same_lineage:
            await asyncio.to_thread(replay.close)
            raise OSError("history changed after pending prefix verification")
        replay.resume(cursor.offset, cursor.prefix, reader.key, reader.lineage)
        work.reader = replay
        work.verifying_pending = False
        await asyncio.to_thread(reader.close)
        return True

    async def _protect_batch(self, session_id: str, work: _Work, batch: _Batch) -> None:
        if batch.offset <= work.cursor.pending_offset:
            return
        # Persist this prefix before any segment can survive a failed checkpoint.
        cursor = replace(
            work.cursor,
            pending_offset=batch.offset,
            pending_prefix=batch.prefix,
            version=work.reader.key,
            lineage=work.reader.lineage,
            settled=False,
        )
        await self._cursors.save(session_id, cursor)
        work.cursor = cursor

    async def _advance(
        self, session_id: str, work: _Work, budget: _SaveBudget | None
    ) -> None:
        if work.verifying_pending and not await self._verify_pending(session_id, work):
            return
        if work.batch is None:
            work.batch = await asyncio.to_thread(work.read, self._root, session_id)
        batch = work.batch
        if self._closing is not None and batch.segments and not batch.saved:
            return
        stop = min(len(batch.segments), batch.saved + _SAVE_LIMIT)
        while batch.saved < len(batch.segments):
            segment = batch.segments[batch.saved]
            if self._closing is None and (
                batch.saved >= stop or budget is not None and not budget.take(segment)
            ):
                return
            if not batch.saved:
                await self._protect_batch(session_id, work, batch)
                if self._closing is not None:
                    return
            await self._memory.index_trace(segment)
            batch.saved += 1
        advanced = batch.offset != work.cursor.offset
        if advanced or batch.eof:
            still_pending = work.cursor.pending_offset > batch.offset
            cursor = TraceCursor(
                offset=batch.offset,
                prefix=batch.prefix,
                version=work.reader.key,
                lineage=work.reader.lineage,
                settled=batch.eof
                and not (batch.partial or batch.damaged_tail or still_pending),
                counts=_add_counts(work.cursor.counts, batch.counts),
                pending_offset=work.cursor.pending_offset if still_pending else 0,
                pending_prefix=work.cursor.pending_prefix if still_pending else None,
            )
            if cursor != work.cursor:
                if cursor.offset or cursor.settled or work.cursor.paused:
                    await self._cursors.save(session_id, cursor)
                work.cursor = cursor
                self._paused.discard(session_id)
                self._counts = _add_counts(self._counts, batch.counts)
        work.batch = None
        if batch.eof:
            await self._drop(session_id)
            self._healthy(session_id)
            if batch.partial or batch.damaged_tail:
                self._tails[session_id] = (work.reader.key, batch.damaged_tail)
                self._recheck[session_id] = None
        elif (
            advanced
            and not work.cursor.pending_offset
            and not work.reader.compressed
            and work.reader.at_offset(batch.offset)
        ):
            await self._drop(session_id)
            self._waiting[session_id] = None

    def _healthy(self, session_id: str) -> None:
        self._missing.discard(session_id)
        self._repair_pending.discard(session_id)
        self._retrying.pop(session_id, None)
        self._oversized.pop(session_id, None)
        self._tails.pop(session_id, None)
        self._recheck.pop(session_id, None)

    async def _drop(self, session_id: str) -> None:
        if (work := self._active.pop(session_id, None)) is not None:
            await asyncio.to_thread(work.reader.close)

    def _retry(self, session_id: str, error: Exception) -> None:
        self._repair_pending.discard(session_id)
        reason = (
            "history read"
            if isinstance(error, UNREADABLE_HISTORY_ERRORS)
            else type(error).__name__
        )
        if self._retrying.get(session_id) != reason:
            log.warning(f"Trace source will retry ({reason})")
        self._retrying[session_id] = reason
        self._recheck[session_id] = None
        self._publish()

    def _publish(self) -> None:
        warnings = []
        damaged = sum(damaged for _, damaged in self._tails.values())
        if (
            self._pending_scan
            or self._waiting
            or self._active
            or len(self._tails) > damaged
        ):
            warnings.append(TRACE_LAGGING_WARNING)
        if damaged:
            warnings.append(
                f"轨迹索引有 {damaged} 个归档的末条记录损坏，归档变更后会重试"
            )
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
            ids = ", ".join(sorted(self._paused)[:5])
            warnings.append(
                f"当前历史根的轨迹索引已暂停 {len(self._paused)} 个历史来源（{ids}），请恢复原日志前缀或重建轨迹索引"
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
