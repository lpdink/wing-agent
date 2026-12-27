"""Bounded FIFO for gateway audit writes on a dedicated SQLite connection."""

from __future__ import annotations

import threading
import time
from collections import deque
from dataclasses import dataclass
from typing import Any

from wing.common.logger import log
from wing.db import Database, get_database
from wing.telemetry.errors import record_error

_CAPACITY = 4096
_BATCH_SIZE = 128
_BATCH_SECONDS = 0.05
_FLUSH_TIMEOUT_SECONDS = 5.0


class AuditUnavailable(RuntimeError):
    """The usage read barrier could not reach the requested audit position."""


@dataclass(frozen=True, slots=True)
class AuditRow:
    sql: str
    params: tuple[Any, ...]
    rollup: tuple[str, tuple[Any, ...]] | None


def write_batch(db: Database, rows: list[AuditRow]) -> None:
    """Commit facts and usage together. Isolate a bad row after a rollback."""
    with db.transaction() as txn:
        if not txn.live:
            return
        for row in rows:
            if not db.execute(row.sql, row.params):
                break
            if row.rollup is not None and not db.execute(*row.rollup):
                break
    if txn.committed:
        return
    if len(rows) == 1:
        _retry_fact(db, rows[0])
    else:
        for row in rows:
            write_batch(db, [row])


def _retry_fact(db: Database, row: AuditRow) -> None:
    if row.rollup is None:
        db.execute(row.sql, row.params)
        return

    # 失效与补写必须一起提交，防止并发重建漏掉这条事实。缺表或缺行都表示卷未建。
    for invalidate in (
        "UPDATE usage_rollup_meta SET built = 0 WHERE id = 1 AND built = 1",
        "DELETE FROM usage_rollup_meta WHERE id = 1 AND built = 1",
    ):
        with db.transaction() as retry:
            if not retry.live:
                return
            if db.query(
                "SELECT 1 FROM sqlite_schema WHERE name = 'usage_rollup_meta'"
            ) and not db.execute(invalidate):
                continue
            # 只有失效语句失败才换用删除标记，事实写入或提交失败不重放。
            db.execute(row.sql, row.params)
            return


class AuditWriter:
    def __init__(self, database: Database | None) -> None:
        self._database = database
        self._pending: deque[tuple[float, AuditRow]] = deque()
        self._condition = threading.Condition()
        self._accepted = self._finished = self._flush_to = 0
        self._closing = False
        self._stopped = False
        self._dropped = 0
        self._thread = threading.Thread(
            target=self._run, name="wing-audit", daemon=True
        )
        self._thread.start()

    def submit(self, row: AuditRow) -> None:
        with self._condition:
            # 容量包含在途事务，慢盘时不让生产者等空位。
            if not self._closing and self._accepted - self._finished < _CAPACITY:
                self._pending.append((time.monotonic(), row))
                self._accepted += 1
                if len(self._pending) in (1, _BATCH_SIZE):
                    self._condition.notify_all()
                return
            self._dropped += 1
            first_drop = self._dropped == 1
        record_error("db", "audit_dropped")
        if first_drop:
            log.warning(
                "audit: queue unavailable, dropping rows (usage may be incomplete)"
            )

    def flush(self) -> None:
        """Worker-side read barrier. Later arrivals cannot starve a query."""
        with self._condition:
            target = self._flush_to = self._accepted
            self._condition.notify_all()
            reached = self._condition.wait_for(
                lambda: self._stopped or self._finished >= target,
                timeout=_FLUSH_TIMEOUT_SECONDS,
            )
            if not reached or self._stopped:
                record_error("db", "audit_unavailable")
                raise AuditUnavailable(
                    "audit writer stopped" if self._stopped else "audit flush timed out"
                )

    def close(self) -> None:
        with self._condition:
            self._closing = True
            self._condition.notify_all()
        self._thread.join()

    def _take_batch(self) -> list[AuditRow]:
        with self._condition:
            self._condition.wait_for(lambda: self._closing or bool(self._pending))
            if not self._pending:
                return []
            # 从首条入队开始计时，攒批期间不占数据库锁。
            deadline = self._pending[0][0] + _BATCH_SECONDS
            self._condition.wait_for(
                lambda: (
                    self._closing
                    or self._flush_to > self._finished
                    or len(self._pending) >= _BATCH_SIZE
                ),
                timeout=deadline - time.monotonic(),
            )
            count = min(len(self._pending), _BATCH_SIZE)
            return [self._pending.popleft()[1] for _ in range(count)]

    def _run(self) -> None:
        db = self._database
        try:
            while rows := self._take_batch():
                try:
                    if db is None:
                        # 独立连接让 SQLite 等锁与 COMMIT 不占 Wake / 目录读取的门面锁。
                        shared = get_database()
                        if shared.ready:
                            db = Database(shared.path)
                    if db is not None:
                        write_batch(db, rows)
                except Exception:
                    log.exception("audit: failed to write batch of %d rows", len(rows))
                finally:
                    with self._condition:
                        self._finished += len(rows)
                        dropped = 0
                        if self._accepted - self._finished <= _CAPACITY // 2:
                            dropped, self._dropped = self._dropped, 0
                        self._condition.notify_all()
                if dropped:
                    log.warning("audit: queue recovered, dropped %d rows", dropped)
        except Exception:
            log.exception("audit: writer stopped unexpectedly")
        finally:
            with self._condition:
                self._closing = self._stopped = True
                self._condition.notify_all()
            if self._database is None and db is not None:
                db.close()
