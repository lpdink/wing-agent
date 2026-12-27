"""Bounded FIFO for gateway audit writes on a dedicated SQLite connection."""

from __future__ import annotations

import threading
import time
from collections import deque
from collections.abc import Generator
from contextlib import contextmanager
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


@contextmanager
def _audit_transaction(db: Database) -> Generator[bool, None, None]:
    """Retry BEGIN once before any statements, never replay an unconfirmed commit."""
    with db.transaction() as txn:
        if txn.live:
            yield True
            return
    with db.transaction() as retry:
        yield retry.live


def write_batch(db: Database, rows: list[AuditRow]) -> None:
    """Commit facts and usage together. Isolate a bad row after a rollback."""
    with _audit_transaction(db) as live:
        if live:
            for row in rows:
                if not db.execute(row.sql, row.params):
                    break
                if row.rollup is not None and not db.execute(*row.rollup):
                    break
            else:
                # 语句都成功后，COMMIT 结果未知也不能重放。只有明确的语句失败才拆批。
                return
    if not live:
        # 两次 BEGIN 都失败，最后尝试自动提交，避免整批逐行等锁。
        for row in rows:
            db.execute(row.sql, row.params, busy_timeout_ms=0)
    elif len(rows) == 1:
        _retry_fact(db, rows[0])
    else:
        for row in rows:
            write_batch(db, [row])


def _retry_fact(db: Database, row: AuditRow) -> None:
    if row.rollup is None:
        db.execute(row.sql, row.params)
        return

    # 只改已建标记，缺行仍表示未建。失效和补写同事务，避免并发重建漏掉事实。
    for invalidate in (
        "UPDATE usage_rollup_meta SET built = 0 WHERE id = 1 AND built = 1",
        # UPSERT 同样触发 UPDATE。替换依赖两列结构，扩列后让 SQLite 拒绝写入，防止重置新字段。
        "INSERT OR REPLACE INTO usage_rollup_meta "
        "SELECT id, 0 FROM usage_rollup_meta WHERE id = 1 AND built = 1",
    ):
        with _audit_transaction(db) as live:
            if not live:
                break
            if not db.execute(invalidate):
                continue
            # 语句可能被触发器忽略，只有确认失效后才在本事务补写。
            if db.query(
                "SELECT 1 WHERE NOT EXISTS "
                "(SELECT 1 FROM usage_rollup_meta WHERE id = 1 AND built = 1)"
            ):
                db.execute(row.sql, row.params)
                return

    # 元表缺失或无法失效，仍保留事实。到这里尚未发出补写，提交失败不会重放。
    db.execute(row.sql, row.params)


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
