"""管理 WS 列表订阅，在事件循环上合并变更并读取受影响的会话摘要。"""

from __future__ import annotations

import asyncio
import threading
from collections.abc import Callable
from dataclasses import dataclass, field
from secrets import compare_digest, token_hex

from starlette.websockets import WebSocket

from wing.common.logger import log
from wing.event import SessionInfo
from wing.session.manager import session_sort_time

from .frames import SOFT_LIMIT_BYTES
from .protocol import (
    SessionListChanged,
    SessionListReset,
    SessionListRow,
    SessionListSnapshot,
)

_COALESCE_SECONDS = 0.025
_ROWS_PER_BATCH = 8


def _list_row(row: SessionInfo) -> SessionListRow:
    return SessionListRow(**row.model_dump(), sort_time=session_sort_time(row))


@dataclass
class _Subscription:
    token: str
    generation: int = 0
    seq: int | None = None
    visible: set[str] = field(default_factory=set)


@dataclass
class _Generation:
    generation: int
    changed: dict[str, None] = field(default_factory=dict)
    archive_dirty: bool = False
    cancelled: threading.Event = field(default_factory=threading.Event)


class SessionListWatch:
    def __init__(
        self,
        read_row: Callable[[str], SessionInfo | None],
        send: Callable[[WebSocket, str, str], bool],
    ) -> None:
        self._read_row = read_row
        self._send = send
        self._connections: dict[WebSocket, _Subscription] = {}
        self._scans: dict[WebSocket, _Generation] = {}
        self._active: dict[WebSocket, _Generation] = {}
        self._pending: dict[str, None] = {}
        self._flush_handle: asyncio.TimerHandle | None = None

    def attach(self, ws: WebSocket) -> str:
        token = token_hex(16)
        self._connections[ws] = _Subscription(token)
        return token

    def authorize(self, ws: WebSocket, token: str) -> None:
        sub = self._connections.get(ws)
        if sub is None:
            raise LookupError("client is not connected for session list events")
        if not compare_digest(token, sub.token):
            raise PermissionError("invalid session list subscription token")

    def detach(self, ws: WebSocket) -> None:
        self._cancel_scan(ws)
        self._connections.pop(ws, None)
        self._active.pop(ws, None)
        if not self._active:
            self._clear_pending()

    def _cancel_scan(self, ws: WebSocket) -> None:
        scan = self._scans.pop(ws, None)
        if scan is not None:
            scan.cancelled.set()

    async def subscribe(
        self,
        ws: WebSocket | None,
        generation: int,
        read_all: Callable[[], list[SessionInfo]],
    ) -> SessionListSnapshot:
        sub = self._connections.get(ws) if ws is not None else None
        if ws is None or sub is None:
            raise LookupError("client is not connected for session list events")
        current = self._scans.get(ws)
        if generation <= (current.generation if current else sub.generation):
            raise ValueError("session list generation is obsolete")

        def snapshot() -> list[SessionListRow]:
            if scan.cancelled.is_set():
                raise ValueError("session list snapshot invalidated")
            return [_list_row(row) for row in read_all()]

        # 扫描期间旧订阅照常消费增量。为新快照单独记脏，避免漏掉已 flush 的变更。
        self._cancel_scan(ws)
        scan = self._scans[ws] = _Generation(generation)
        try:
            rows = await asyncio.to_thread(snapshot)
            if self._scans.get(ws) is not scan:
                raise ValueError("session list snapshot invalidated")
        except BaseException:
            if self._scans.get(ws) is scan:
                self._cancel_scan(ws)
            raise
        del self._scans[ws]
        sub.generation = generation
        sub.seq = 0
        sub.visible = {row.id for row in rows}
        self._active[ws] = scan
        if scan.changed or scan.archive_dirty:
            self._pending.update(scan.changed)
            self._schedule_flush()
        return SessionListSnapshot(generation=generation, sessions=rows)

    def unsubscribe(self, ws: WebSocket, generation: int) -> None:
        sub = self._connections.get(ws)
        scan = self._scans.get(ws)
        if scan is not None and scan.generation <= generation:
            self._cancel_scan(ws)
        if sub is not None and sub.generation <= generation:
            sub.generation = generation
            sub.seq = None
            sub.visible.clear()
            self._active.pop(ws, None)
            if not self._active:
                self._clear_pending()

    def changed(self, session_id: str) -> None:
        for scan in self._scans.values():
            scan.changed[session_id] = None
        if self._active:
            for active in self._active.values():
                active.changed[session_id] = None
            self._pending[session_id] = None
            self._schedule_flush()

    def archive_changed(self) -> None:
        for scan in self._scans.values():
            scan.archive_dirty = True
        if self._active:
            for active in self._active.values():
                active.archive_dirty = True
            self._schedule_flush()

    def reset(self) -> None:
        for ws in tuple(self._scans):
            self._cancel_scan(ws)
        for ws in tuple(self._active):
            self._reset_subscription(ws)
        self._clear_pending()

    def _clear_pending(self) -> None:
        if self._flush_handle is not None:
            self._flush_handle.cancel()
            self._flush_handle = None
        self._pending.clear()

    def _schedule_flush(self, delay: float = _COALESCE_SECONDS) -> None:
        if self._flush_handle is None:
            self._flush_handle = asyncio.get_running_loop().call_later(
                delay, self._flush
            )

    def _flush(self) -> None:
        self._flush_handle = None
        ids = []
        for session_id in self._pending:
            ids.append(session_id)
            if len(ids) == _ROWS_PER_BATCH:
                break
        for session_id in ids:
            del self._pending[session_id]
        try:
            upsert = []
            remove = []
            for session_id in ids:
                row = self._read_row(session_id)
                if row is None:
                    remove.append(session_id)
                else:
                    upsert.append(_list_row(row))
            for ws, active in tuple(self._active.items()):
                sub = self._connections[ws]
                archive_dirty, active.archive_dirty = active.archive_dirty, False
                updates = [row for row in upsert if row.id in active.changed]
                removed = [
                    sid
                    for sid in remove
                    if sid in active.changed and sid in sub.visible
                ]
                for sid in ids:
                    active.changed.pop(sid, None)
                if updates or removed or archive_dirty:
                    if self._send_changes(ws, updates, removed, archive_dirty):
                        sub.visible.difference_update(removed)
                        sub.visible.update(row.id for row in updates)
                    else:
                        self._reset_subscription(ws)
        except Exception:
            log.exception("Failed to project session list changes")
            self.reset()
        if self._active and self._pending:
            self._schedule_flush(0)

    def _send_changes(
        self,
        ws: WebSocket,
        upsert: list[SessionListRow],
        remove: list[str],
        archive_dirty: bool,
    ) -> bool:
        sub = self._connections[ws]
        assert sub.seq is not None
        frame = SessionListChanged(
            generation=sub.generation,
            seq=sub.seq + 1,
            upsert=upsert,
            remove=remove,
            archive_changed=True if archive_dirty else None,
        )
        encoded = frame.model_dump_json(
            ensure_ascii=True, exclude=None if archive_dirty else {"archive_changed"}
        )
        if len(encoded) > SOFT_LIMIT_BYTES:
            if len(upsert) < 2:
                return False
            middle = len(upsert) // 2
            return self._send_changes(
                ws, upsert[:middle], [], False
            ) and self._send_changes(ws, upsert[middle:], remove, archive_dirty)
        if not self._send(ws, frame.type, encoded):
            return False
        sub.seq += 1
        return True

    def _reset_subscription(self, ws: WebSocket) -> None:
        sub = self._connections[ws]
        if sub.seq is None:
            return
        frame = SessionListReset(generation=sub.generation, seq=sub.seq + 1)
        self._send(ws, frame.type, frame.model_dump_json())
        self.unsubscribe(ws, sub.generation)
