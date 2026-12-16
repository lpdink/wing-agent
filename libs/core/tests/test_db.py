"""tests/test_db.py — wing.db 门面：迁移 / 降级 / 单例。

覆盖：
  - 迁移幂等（连开两次 user_version 不变、不报错）；当前 schema 的表与索引齐全；
  - 迁移失败整体回滚（user_version / DDL 零残留），修好后能续上；
  - 未知高版本 → ready=False 且不写；
  - 打开失败（路径被占成目录）→ ready=False、execute 返回 False、异常不外泄、只留一条 ERROR；
  - 首开锁竞态（并发转 WAL）→ 重试，不因良性冲突永久降级；
  - 迁移期并发（过期快照读到旧版本）→ 拿到写锁后重读版本并跳过，不撞「表已存在」；
  - 运行期写失败 → 首次一条 WARNING，此后静默；
  - executemany / query 的正常与异常路径；
  - 单例 get / close / reset 语义。
"""

from __future__ import annotations

import os
import sqlite3
import threading
import time
from collections.abc import Iterator
from contextlib import closing
from pathlib import Path
from typing import Any, cast

import pytest

from wing.db import close_database, get_database, reset_database
from wing.db.database import Database, split_statements
from wing.db.migrations import MIGRATIONS, SCHEMA_VERSION


#: 迁移回滚测试的两条 v2：坏的（第二句引用不存在的表）与好的。
_BAD_V2 = """
CREATE TABLE t2 (x INTEGER);
INSERT INTO no_such_table (x) VALUES (1);
"""
_GOOD_V2 = "CREATE TABLE t2 (x INTEGER);"


def _tables(db: Database) -> set[str]:
    rows = db.query("SELECT name FROM sqlite_master WHERE type='table'")
    return {row["name"] for row in rows}


def _indexes(db: Database) -> set[str]:
    rows = db.query("SELECT name FROM sqlite_master WHERE type='index'")
    return {row["name"] for row in rows}


# ============================================================
# 迁移
# ============================================================


class TestMigrations:
    def test_fresh_open_creates_schema_and_sets_version(self, tmp_path: Path) -> None:
        db = Database(tmp_path / "wing.db")
        assert db.ready
        assert _tables(db) == {
            "audit_llm_call",
            "audit_tool_call",
            "audit_compaction",
            "wake_trigger",
            "cache_call",
            "cache_head",
            "audit_user_message",
            "session_catalog",
            "usage_rollup",
            "usage_rollup_meta",
        }
        assert {
            "idx_audit_llm_call_ts",
            "idx_audit_llm_call_session",
            "idx_audit_tool_call_ts",
            "idx_audit_tool_call_session",
            "idx_audit_compaction_session",
            "idx_cache_call_session",
            "idx_audit_user_message_ts",
            "idx_audit_user_message_session",
            "idx_session_catalog_parent",
            "idx_session_catalog_created",
        } <= _indexes(db)
        assert db.query("PRAGMA user_version")[0][0] == SCHEMA_VERSION
        db.close()

    def test_reopen_is_idempotent(self, tmp_path: Path) -> None:
        """连开两次：版本不变、不报错、数据还在（迁移按版本跳过）。"""
        path = tmp_path / "wing.db"
        first = Database(path)
        assert first.execute(
            "INSERT INTO audit_llm_call (ts_ms, ts, model) VALUES (?, ?, ?)",
            (1, "2024-01-01T00:00:00", "m"),
        )
        first.close()

        second = Database(path)
        assert second.ready
        assert second.query("PRAGMA user_version")[0][0] == SCHEMA_VERSION
        assert len(second.query("SELECT * FROM audit_llm_call")) == 1
        second.close()

    def test_sender_migration_preserves_existing_user_audit_rows(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        import wing.db.database as db_mod

        path = tmp_path / "wing.db"
        with monkeypatch.context() as patch:
            # v6 = 加 `sender_kind` / `tool_call_id`（v7）之前的那一版。别写 `[:-1]`：
            # 那表达的是「除最后一版外全跑」，加了 v8 之后它就成了 v7 —— 两条新列早在
            # 第一次打开时就建好了，本用例的断言会变成恒真。
            patch.setattr(db_mod, "MIGRATIONS", MIGRATIONS[:6])
            patch.setattr(db_mod, "SCHEMA_VERSION", 6)
            previous = Database(path)
            assert previous.execute(
                "INSERT INTO audit_user_message "
                "(ts_ms, ts, session_id, origin_session_id) VALUES (?, ?, ?, ?)",
                (1, "2024-01-01T00:00:00", "target", "source"),
            )
            previous.close()

        upgraded = Database(path)
        try:
            (row,) = upgraded.query(
                "SELECT ts_ms, ts, session_id, origin_session_id, sender_kind, tool_call_id "
                "FROM audit_user_message"
            )
            assert tuple(row) == (
                1,
                "2024-01-01T00:00:00",
                "target",
                "source",
                None,
                None,
            )
        finally:
            upgraded.close()

    def test_v1_database_upgrades_in_place(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """已发布的 v1 库（只有三张审计表 + 已写入的行）在**原位**升到当前版本。

        这是跨分支唯一的数据路径：#242 已把 v1 发出去，#243 在末尾追加了 v2
        （``wake_trigger``）。升级必须满足三件事——版本号推进、新表建成、旧行原样还在
        （追加迁移不许重写既有数据，也不许让老库重新走一遍 v1）。
        """
        import wing.db.database as db_mod

        path = tmp_path / "wing.db"

        # ① 用「只到 v1」的迁移表建库（模拟 #242 时期的进程），并写两行审计事实。
        monkeypatch.setattr(db_mod, "MIGRATIONS", MIGRATIONS[:1])
        monkeypatch.setattr(db_mod, "SCHEMA_VERSION", MIGRATIONS[0][0])
        v1 = Database(path)
        assert v1.ready
        assert v1.query("PRAGMA user_version")[0][0] == 1
        assert "wake_trigger" not in _tables(v1)
        for row in ((1, "2024-01-01T00:00:00", "m1"), (2, "2024-01-01T00:00:01", "m2")):
            assert v1.execute(
                "INSERT INTO audit_llm_call (ts_ms, ts, model) VALUES (?, ?, ?)", row
            )
        v1.close()

        # ② 用当前代码（完整 MIGRATIONS）打开同一个库：v2 追加、v1 的数据不动。
        monkeypatch.undo()
        upgraded = Database(path)
        assert upgraded.ready
        assert upgraded.query("PRAGMA user_version")[0][0] == SCHEMA_VERSION
        assert "wake_trigger" in _tables(upgraded)
        rows = upgraded.query(
            "SELECT ts_ms, ts, model FROM audit_llm_call ORDER BY ts_ms"
        )
        assert [tuple(row) for row in rows] == [
            (1, "2024-01-01T00:00:00", "m1"),
            (2, "2024-01-01T00:00:01", "m2"),
        ]
        # 升级后的库能写新表（唤醒行 / 账本行），也能继续写老表
        assert upgraded.execute(
            "INSERT INTO wake_trigger (kind, target_session_id, on_events,"
            " state, created_at_ms) VALUES ('session', 'p', 'done,ask', 'active', 1)"
        )
        assert len(upgraded.query("SELECT * FROM wake_trigger")) == 1
        assert "cache_call" in _tables(upgraded)
        assert "cache_head" in _tables(upgraded)
        assert upgraded.execute(
            "INSERT INTO cache_call (session_id, ts, fp, purpose, model, provider,"
            " prompt, cached, verdict, segment_count)"
            " VALUES ('s', 't', 'fp', 'main', 'm', 'p', 1, 0, 'cold', 1)"
        )
        assert upgraded.execute(
            "INSERT INTO cache_head (session_id, fp, segments) VALUES ('s', 'fp', X'00')"
        )
        assert len(upgraded.query("SELECT * FROM cache_call")) == 1
        upgraded.close()

    def test_v6_resets_the_cache_ledger(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        import wing.db.database as db_mod
        from wing.context.cache_ledger import CacheLedger
        from wing.schema import CachePart, fingerprint

        path = tmp_path / "wing.db"
        base = [CachePart.text("system:base", "text")]
        fp = fingerprint(base)
        with monkeypatch.context() as old_schema:
            old_schema.setattr(db_mod, "MIGRATIONS", MIGRATIONS[:5])
            old_schema.setattr(db_mod, "SCHEMA_VERSION", 5)
            old = Database(path)
            assert old.ready
            assert old.execute(
                "INSERT INTO cache_call (session_id, ts, fp, purpose, model, provider,"
                " prompt, cached, verdict, segment_count, fork_kind, fork_index,"
                " fork_label, fork_segments_affected)"
                " VALUES ('s', 't', ?, 'main', 'm', 'p', 7, 0, 'prefix_broken', 1,"
                " 'modify', 0, 'system:base', 1)",
                (fp,),
            )
            assert old.execute(
                "INSERT INTO cache_segment (session_id, fp, idx, label, sha, chars)"
                " VALUES ('s', ?, 0, 'system:base', ?, 4)",
                (fp, base[0].sha),
            )
            old.close()

        upgraded = Database(path)
        assert upgraded.ready
        assert upgraded.query("PRAGMA user_version")[0][0] == SCHEMA_VERSION
        assert {"cache_segment", "cache_segment_v3", "cache_call_v3"}.isdisjoint(
            _tables(upgraded)
        )
        assert "idx_cache_call_session" in _indexes(upgraded)
        assert upgraded.query("SELECT * FROM cache_call") == []
        assert upgraded.query("SELECT * FROM cache_head") == []
        ledger = CacheLedger("s", upgraded)
        assert ledger.report()["calls"] == []
        assert ledger.report()["forks"] == []

        observation = ledger.record(
            base + [CachePart.text("history:u1:user", "next")],
            purpose="main",
            model="m",
            provider="p",
            prompt=9,
            cached=7,
        )
        assert observation is not None and observation.verdict == "cold"
        calls = ledger.report()["calls"]
        assert [row["prompt"] for row in calls] == [9]
        assert upgraded.query("SELECT fp FROM cache_head")[0][0] == calls[0]["fp"]
        upgraded.close()

    def test_migration_list_is_appendable_shape(self) -> None:
        """契约：MIGRATIONS 是递增的 (version, sql) tuple（03_wake 会在末尾追加）。"""
        versions = [version for version, _ in MIGRATIONS]
        assert isinstance(MIGRATIONS, tuple)
        assert versions == sorted(versions)
        assert len(set(versions)) == len(versions)
        assert versions and versions[0] == 1
        assert SCHEMA_VERSION == versions[-1]

    def test_pragmas_applied(self, tmp_path: Path) -> None:
        db = Database(tmp_path / "wing.db")
        assert db.query("PRAGMA journal_mode")[0][0].lower() == "wal"
        # synchronous=NORMAL 为 1
        assert db.query("PRAGMA synchronous")[0][0] == 1
        assert db.query("PRAGMA busy_timeout")[0][0] == 5000
        db.close()

    def test_split_statements_keeps_comments_with_following_statement(self) -> None:
        statements = split_statements("-- a comment\nCREATE TABLE t (x);\n\nSELECT 1;")
        assert len(statements) == 2
        assert "CREATE TABLE" in statements[0]
        assert statements[1].strip() == "SELECT 1;"


class TestMigrationRollback:
    def test_failed_migration_rolls_back_then_retries_next_open(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """坏迁移整体回滚（半截 schema 会让下次启动永久失败），修好后能续上。"""
        import wing.db.database as db_mod

        path = tmp_path / "wing.db"
        next_version = SCHEMA_VERSION + 1
        monkeypatch.setattr(
            db_mod, "MIGRATIONS", MIGRATIONS + ((next_version, _BAD_V2),)
        )
        monkeypatch.setattr(db_mod, "SCHEMA_VERSION", next_version)

        broken = Database(path)
        assert not broken.ready
        conn = sqlite3.connect(path)
        try:
            assert conn.execute("PRAGMA user_version").fetchone()[0] == SCHEMA_VERSION
            names = {row[0] for row in conn.execute("SELECT name FROM sqlite_master")}
        finally:
            conn.close()
        assert "t2" not in names  # 失败那条 DDL 没有留痕
        assert {"audit_llm_call", "audit_tool_call", "audit_compaction"} <= names

        # 修好后同一个库能继续迁移（说明上面那次不是「半个 v2」）
        monkeypatch.setattr(
            db_mod, "MIGRATIONS", MIGRATIONS + ((next_version, _GOOD_V2),)
        )
        fixed = Database(path)
        assert fixed.ready
        assert fixed.query("PRAGMA user_version")[0][0] == next_version
        assert "t2" in _tables(fixed)
        fixed.close()


class TestStaleMigrationSnapshot:
    def test_already_applied_version_is_skipped_inside_the_transaction(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """版本判定必须在**拿到写锁之后**重读——否则并发首开会把库判死。

        并发首开的时序：赢家进了迁移事务（未提交），输家读到旧版本（0）→ 也进来跑
        DDL → 拿到锁时赢家已提交 → "table … already exists"（**不是**锁类错误，
        一次就永久降级）。这里用「同一版本出现两次」把那个**过期快照**确定性地做出来
        （循环外读到的 current 是 0，第一条迁完后它不是 1 了，但局部变量没更新）。
        """
        import wing.db.database as db_mod

        v1_script = MIGRATIONS[0][1]
        monkeypatch.setattr(db_mod, "MIGRATIONS", ((1, v1_script), (1, v1_script)))
        monkeypatch.setattr(db_mod, "SCHEMA_VERSION", 1)

        db = Database(tmp_path / "wing.db")

        assert db.ready
        assert _tables(db) == {"audit_llm_call", "audit_tool_call", "audit_compaction"}
        assert db.query("PRAGMA user_version")[0][0] == 1
        db.close()


def test_too_new_version_is_caught_inside_the_transaction(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """外层那次读也可能是过期快照：事务内重读到的「版本过新」必须同样降级。

    竞态形状：更新的代码刚把库迁到 v2，本进程外层的读仍看到 0 —— 若只在事务外判
    「版本过新」，这里会一路 `COMMIT` + 跳过，接着用旧 schema 写库。
    """
    import wing.db.database as db_mod

    path = tmp_path / "wing.db"
    too_new = SCHEMA_VERSION + 1
    conn = sqlite3.connect(path, isolation_level=None)
    conn.execute("CREATE TABLE marker (x INTEGER)")
    conn.execute(f"PRAGMA user_version = {too_new}")
    conn.close()

    real = db_mod._user_version
    reads: list[int] = []

    def stale_first_read(conn: sqlite3.Connection) -> int:
        reads.append(1)
        return 0 if len(reads) == 1 else real(conn)

    monkeypatch.setattr(db_mod, "_user_version", stale_first_read)

    db = Database(path)

    assert not db.ready
    assert len(reads) == 2  # 外层一次 + 事务内一次
    conn = sqlite3.connect(path)
    try:
        # 不猜、不降级写
        assert conn.execute("PRAGMA user_version").fetchone()[0] == too_new
    finally:
        conn.close()


# ============================================================
# 首开锁竞态
# ============================================================


class TestFirstOpenLockRetry:
    """并发首次打开会为「转 WAL」抢排他锁：输家拿到 locked，是良性竞态。

    降级是「库坏了」的兜底，不能被这种冲突触发（`_ready` 是粘性的，一旦降级该
    进程的审计行就全丢）。
    """

    def test_lock_error_is_retried_then_succeeds(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        import wing.db.database as db_mod

        monkeypatch.setattr(db_mod, "_OPEN_RETRY_DELAY_S", 0)
        attempts = _flaky_open(monkeypatch, fail_times=1)

        db = Database(tmp_path / "wing.db")

        assert db.ready
        assert len(attempts) == 2  # 首次 locked → 重试成功
        db.close()

    def test_non_lock_error_is_not_retried(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """打不开文件（路径被占成目录）不是竞态，重试只是白等。"""
        import wing.db.database as db_mod

        monkeypatch.setattr(db_mod, "_OPEN_RETRY_DELAY_S", 0)
        attempts = _flaky_open(
            monkeypatch, fail_times=99, message="unable to open database file"
        )

        db = Database(tmp_path / "wing.db")

        assert not db.ready
        assert len(attempts) == 1

    def test_retries_until_deadline_then_degrades(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """锁一直在 → 在时限内反复重试，到点才降级（不是第一次失败就放弃）。"""
        import wing.db.database as db_mod

        monkeypatch.setattr(db_mod, "_OPEN_RETRY_DELAY_S", 0.01)
        monkeypatch.setattr(db_mod, "_OPEN_DEADLINE_S", 0.1)
        attempts = _flaky_open(monkeypatch, fail_times=10**9)

        db = Database(tmp_path / "wing.db")

        assert not db.ready
        assert len(attempts) > 1

    # 假时钟让这个用例的真实耗时只取决于尝试次数：退避被改成 0（无限重试）时，
    # 没有这条守护会一直转到整个 worker 被杀而不是失败。
    @pytest.mark.timeout(10)
    def test_loser_waits_for_a_slow_winner(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """赢家要慢慢迁移：输家靠**时间**预算等到它（按次数的预算会先放弃）。

        时钟打替身（`_open` 的重试预算只碰 `time.monotonic` / `time.sleep`）：
        判据是「预算怎么算」，不是「真等多久」——这样退避序列是确定的，
        不随调度抖动变松变紧。
        """
        import wing.db.database as db_mod

        clock = _FakeClock()
        monkeypatch.setattr(db_mod, "time", clock)
        release_after_s = 0.6
        attempts = _failing_open_until(
            monkeypatch, release_after_s=release_after_s, clock=clock
        )

        db = Database(tmp_path / "wing.db")

        assert db.ready
        # 产品默认退避（0.05·attempt，上限 0.2）：尝试落在假时间的
        # 0 / 0.05 / 0.15 / 0.30 / 0.50 / 0.70s。按次数的 5 次预算会在 0.50s
        # 就烧穿，而赢家在 0.60s 才放手 —— 撑过去只可能因为预算按时间算。
        assert len(attempts) == 6
        assert clock.now >= release_after_s
        db.close()

    def test_deadline_exhausted_degrades_immediately(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """时限已到 → 锁类错误也不再重试（总时长上界是硬约束）。"""
        import wing.db.database as db_mod

        monkeypatch.setattr(db_mod, "_OPEN_RETRY_DELAY_S", 0)
        monkeypatch.setattr(db_mod, "_OPEN_DEADLINE_S", 0)
        attempts = _flaky_open(monkeypatch, fail_times=1)

        db = Database(tmp_path / "wing.db")

        assert not db.ready
        assert len(attempts) == 1

    def test_real_lock_from_another_connection_is_retryable(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, wing_warnings: list[str]
    ) -> None:
        """真 SQLite 的锁冲突（另一连接持写事务）走的就是重试路径，不是「库坏了」。"""
        import wing.db.database as db_mod

        monkeypatch.setattr(db_mod, "_OPEN_BUSY_TIMEOUT_MS", 20)
        monkeypatch.setattr(db_mod, "_OPEN_RETRY_DELAY_S", 0.01)
        # 两次尝试的真实成本 ≈ 20(等锁) + 10(退避) + 20 ≈ 50ms；时限留 4 倍——
        # 本套用例本身就与另外两组并行跑，一次调度停顿不该把「重试过」压成
        # 「只试了一次」（省这 50ms 换不来任何东西）。
        monkeypatch.setattr(db_mod, "_OPEN_DEADLINE_S", 0.2)
        attempts = _counting_open(monkeypatch)

        path = tmp_path / "wing.db"
        holder = sqlite3.connect(path, isolation_level=None)
        try:
            holder.execute("CREATE TABLE holder (x INTEGER)")
            holder.execute("BEGIN")
            holder.execute("INSERT INTO holder (x) VALUES (1)")

            blocked = Database(path)
            assert not blocked.ready
        finally:
            holder.execute("ROLLBACK")
            holder.close()

        # 真的是锁类错误，且确实在时限内反复重试（不是别的错误恰好降级）
        assert len(attempts) >= 2
        assert any(
            "wing.db disabled" in message and "database is locked" in message
            for message in wing_warnings
        ), wing_warnings

        # 锁放开后同一个库重新打开即成功——上面那次降级没有污染文件
        assert Database(path).ready

    def test_real_non_lock_error_is_tried_once(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """路径被占成目录走的是真实错误路径（不是人造异常），同样只尝试一次。"""
        import wing.db.database as db_mod

        monkeypatch.setattr(db_mod, "_OPEN_RETRY_DELAY_S", 0)
        attempts = _counting_open(monkeypatch)
        blocked = tmp_path / "wing.db"
        blocked.mkdir()

        db = Database(blocked)

        assert not db.ready
        assert len(attempts) == 1


class _FakeClock:
    """假时钟：`sleep(d)` 只把表拨快 d，不真的等。

    替身只注入 `wing.db.database` 的 `time`（`_open` 的重试预算唯一的时钟来源），
    因此退避序列与总时限都由它决定，与机器快慢无关。
    """

    def __init__(self) -> None:
        self.now = 0.0

    def monotonic(self) -> float:
        return self.now

    def sleep(self, seconds: float) -> None:
        self.now += seconds


def _failing_open_until(
    monkeypatch: pytest.MonkeyPatch,
    *,
    release_after_s: float,
    clock: _FakeClock,
) -> list[int]:
    """``_open_once`` 在 ``release_after_s``（假时钟秒数）内一直抛锁错误，之后转发真实实现。

    模拟「赢家在慢慢迁移」：输家能不能撑过去，取决于预算怎么算（时间 vs 次数）。
    释放时刻跟随 `clock`——与 `_open` 的重试预算同一个时间源，判据才可比。
    """
    import wing.db.database as db_mod

    real = db_mod.Database._open_once
    monotonic = clock.monotonic
    started = monotonic()
    attempts: list[int] = []

    def flaky(self: Database) -> None:
        attempts.append(len(attempts) + 1)
        if monotonic() - started < release_after_s:
            raise sqlite3.OperationalError("database is locked")
        real(self)

    monkeypatch.setattr(db_mod.Database, "_open_once", flaky)
    return attempts


def _counting_open(monkeypatch: pytest.MonkeyPatch) -> list[int]:
    """包一层 ``Database._open_once`` 记尝试次数（转发到真实实现，不注入失败）。"""
    import wing.db.database as db_mod

    real = db_mod.Database._open_once
    attempts: list[int] = []

    def wrapped(self: Database) -> None:
        attempts.append(len(attempts) + 1)
        real(self)

    monkeypatch.setattr(db_mod.Database, "_open_once", wrapped)
    return attempts


def _flaky_open(
    monkeypatch: pytest.MonkeyPatch,
    *,
    fail_times: int,
    message: str = "database is locked",
) -> list[int]:
    """让 ``Database._open_once`` 前 ``fail_times`` 次抛 ``OperationalError(message)``。

    返回「尝试次数」的活列表（长度即真实尝试次数）。
    """
    import wing.db.database as db_mod

    real = db_mod.Database._open_once
    attempts: list[int] = []

    def flaky(self: Database) -> None:
        attempts.append(len(attempts) + 1)
        if len(attempts) <= fail_times:
            raise sqlite3.OperationalError(message)
        real(self)

    monkeypatch.setattr(db_mod.Database, "_open_once", flaky)
    return attempts


# ============================================================
# 读 / 写
# ============================================================


class TestExecuteAndQuery:
    def test_executemany_writes_all_rows(self, tmp_path: Path) -> None:
        db = Database(tmp_path / "wing.db")

        assert db.executemany(
            "INSERT INTO audit_compaction (ts_ms, ts, session_id) VALUES (?, ?, ?)",
            [(1, "t1", "s1"), (2, "t2", "s2")],
        )
        assert [
            row["session_id"] for row in db.query("SELECT * FROM audit_compaction")
        ] == [
            "s1",
            "s2",
        ]
        db.close()

    def test_executemany_error_returns_false(self, tmp_path: Path) -> None:
        db = Database(tmp_path / "wing.db")

        assert (
            db.executemany("INSERT INTO no_such_table (x) VALUES (?)", [(1,), (2,)])
            is False
        )
        db.close()

    def test_query_error_returns_empty(self, tmp_path: Path) -> None:
        """查询出错返回空列表（不抛、不刷日志）。"""
        db = Database(tmp_path / "wing.db")

        assert db.query("SELECT * FROM no_such_table") == []

        db.close()


class TestCacheSchema:
    """缓存账本的两张表：结构约束承担「坏行进不来」的一部分（口径见 缓存账本口径）。"""

    def test_half_filled_fork_is_rejected(self, tmp_path: Path) -> None:
        """分叉事实与调用同生共死：四列要么都有值、要么全空。"""
        db = Database(tmp_path / "wing.db")
        assert (
            db.execute(
                "INSERT INTO cache_call (session_id, ts, fp, purpose, model, provider, "
                "prompt, cached, verdict, segment_count, fork_kind, fork_index, "
                "fork_label) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                (
                    "s",
                    "t",
                    "fp",
                    "main",
                    "m",
                    "p",
                    1,
                    0,
                    "prefix_broken",
                    3,
                    "modify",
                    1,
                    None,
                ),
            )
            is False
        )
        assert db.execute(
            "INSERT INTO cache_call (session_id, ts, fp, purpose, model, provider, "
            "prompt, cached, verdict, segment_count, fork_kind, fork_index, "
            "fork_label, fork_segments_affected) "
            "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            (
                "s",
                "t",
                "fp",
                "main",
                "m",
                "p",
                1,
                0,
                "prefix_broken",
                3,
                "modify",
                1,
                "rules:/r.md",
                2,
            ),
        )
        db.close()

    def test_session_scoped_heads_allow_the_same_fp_per_session(
        self, tmp_path: Path
    ) -> None:
        db = Database(tmp_path / "wing.db")
        for session in ("a", "b"):
            assert db.execute(
                "INSERT INTO cache_head (session_id, fp, segments) VALUES (?, 'fp1', X'00')",
                (session,),
            )
        assert [
            row["session_id"]
            for row in db.query("SELECT session_id FROM cache_head ORDER BY 1")
        ] == ["a", "b"]
        db.close()


class TestInsert:
    def test_insert_returns_the_new_rowid(self, tmp_path: Path) -> None:
        db = Database(tmp_path / "wing.db")
        first = db.insert(
            "INSERT INTO audit_llm_call (ts_ms, ts, model) VALUES (?, ?, ?)",
            (1, "t", "m"),
        )
        second = db.insert(
            "INSERT INTO audit_llm_call (ts_ms, ts, model) VALUES (?, ?, ?)",
            (2, "t", "m"),
        )
        assert first == 1 and second == 2
        db.close()

    def test_insert_error_returns_none(self, tmp_path: Path) -> None:
        db = Database(tmp_path / "wing.db")
        assert db.insert("INSERT INTO no_such_table (x) VALUES (?)", (1,)) is None
        db.close()

    def test_insert_and_rowid_survive_another_thread(self, tmp_path: Path) -> None:
        """写入 + 取回 rowid 跨线程互不串台（`last_insert_rowid` 是连接级状态）。"""
        db = Database(tmp_path / "wing.db")
        results: list[int | None] = []
        barrier = threading.Barrier(4)

        def write() -> None:
            barrier.wait()
            for _ in range(20):
                results.append(
                    db.insert(
                        "INSERT INTO audit_llm_call (ts_ms, ts, model) "
                        "VALUES (?, ?, ?)",
                        (1, "t", "m"),
                    )
                )

        threads = [threading.Thread(target=write) for _ in range(4)]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        # 每个线程拿到的 id 各不相同，恰好覆盖全表（没有一次抄到别人的 rowid）
        assert sorted(cast("list[int]", results)) == list(range(1, 81))
        db.close()


class _CommitFails:
    """COMMIT 抛错的连接代理（模拟提交阶段 IO 失败）。"""

    def __init__(self, conn: sqlite3.Connection) -> None:
        self._conn = conn

    def __getattr__(self, name: str) -> Any:
        return getattr(self._conn, name)

    def execute(self, sql: str, *args: Any) -> sqlite3.Cursor:
        if sql == "COMMIT":
            raise sqlite3.OperationalError("disk I/O error")
        return self._conn.execute(sql, *args)


def _expose_busy_timeout(db: Database) -> None:
    """装一个 SQL 函数 `busy_timeout_now()`：返回调用那一刻连接的等锁上限。

    写语句的返回值只有 True/False，读不到生效值——把当时的 PRAGMA 当**写入数据**
    带出来，是这类断言唯一能观察到「本次执行期间确实生效」的角度。
    """
    conn = db._conn
    assert conn is not None
    conn.create_function(
        "busy_timeout_now",
        0,
        lambda: conn.execute("PRAGMA busy_timeout").fetchone()[0],
    )


#: 把 `busy_timeout_now()` 记进 `ts_ms`（类型无关的落点，读回来就是当时的毫秒数）。
_BUSY_TIMEOUT_INTO_TS_MS = (
    "INSERT INTO audit_compaction (ts_ms, ts, session_id) "
    "VALUES (busy_timeout_now(), 't', 's')"
)


class TestTransactions:
    def test_commit_persists_every_statement(self, tmp_path: Path) -> None:
        db = Database(tmp_path / "wing.db")
        with db.transaction() as txn:
            assert txn.live is True
            assert db.execute(
                "INSERT INTO audit_compaction (ts_ms, ts, session_id) VALUES (?, ?, ?)",
                (1, "t", "s"),
            )
            assert db.execute(
                "INSERT INTO audit_compaction (ts_ms, ts, session_id) VALUES (?, ?, ?)",
                (2, "t", "s"),
            )
        assert txn.committed is True
        assert len(db.query("SELECT * FROM audit_compaction")) == 2
        db.close()

    def test_a_failed_statement_rolls_the_whole_block_back(
        self, tmp_path: Path
    ) -> None:
        """块内一次写失败 ⇒ 整块回滚（不提交半截），且不回抛。"""
        db = Database(tmp_path / "wing.db")
        with db.transaction() as txn:
            assert db.execute(
                "INSERT INTO audit_compaction (ts_ms, ts, session_id) VALUES (?, ?, ?)",
                (1, "t", "s"),
            )
            assert db.execute("INSERT INTO no_such_table (x) VALUES (?)", (1,)) is False
        # 调用方靠 `committed` 才知道回滚了——单条语句的返回值看不出这部分
        assert txn.committed is False
        assert db.query("SELECT * FROM audit_compaction") == []
        # 回滚之后仍可正常写（事务状态没有粘住）
        assert db.execute(
            "INSERT INTO audit_compaction (ts_ms, ts, session_id) VALUES (?, ?, ?)",
            (3, "t", "s"),
        )
        assert len(db.query("SELECT * FROM audit_compaction")) == 1
        db.close()

    @pytest.mark.parametrize("auto_rollback", [True, False], ids=["rollback", "abort"])
    def test_primary_key_conflict_respects_sqlite_transaction_state(
        self, tmp_path: Path, auto_rollback: bool
    ) -> None:
        with closing(Database(tmp_path / "wing.db")) as db:
            conn = db._conn
            assert conn is not None
            assert db.execute("CREATE TABLE sample (n INTEGER PRIMARY KEY)")
            insert = "INSERT INTO sample (n) VALUES (?)"
            conflict = "ROLLBACK" if auto_rollback else "ABORT"
            consumed: list[int] = []

            def rows() -> Iterator[tuple[int]]:
                for value in (3, 4):
                    consumed.append(value)
                    yield (value,)

            statements: list[str] = []
            with db.transaction(busy_timeout_ms=50) as outer:
                assert outer.live is True
                assert db.query("PRAGMA busy_timeout")[0][0] == 50
                assert db.execute(insert, (1,))
                assert (
                    db.execute(f"INSERT OR {conflict} INTO sample (n) VALUES (1)")
                    is False
                )
                assert conn.in_transaction is (not auto_rollback)

                conn.set_trace_callback(statements.append)
                with db.transaction(busy_timeout_ms=100) as inner:
                    assert inner is outer
                    assert inner.live is True
                    executed = db.execute(insert, (2,), busy_timeout_ms=200)
                    batch_executed = db.executemany(insert, rows())
                    rowid = db.insert(insert, (5,))
                    selected = db.query("SELECT 1", busy_timeout_ms=200)
                conn.set_trace_callback(None)

            assert outer.committed is False
            with closing(sqlite3.connect(db.path)) as observer:
                assert observer.execute("SELECT n FROM sample").fetchall() == []
                if auto_rollback:
                    assert executed is False
                    assert batch_executed is False
                    assert rowid is None
                    assert selected == []
                    assert consumed == []
                    assert statements == []
                else:
                    assert executed is True
                    assert batch_executed is True
                    assert rowid == 5
                    assert [tuple(row) for row in selected] == [(1,)]
                    assert consumed == [3, 4]

                assert db.query("PRAGMA busy_timeout")[0][0] == 5000
                assert db.execute(insert, (1,))
                assert observer.execute("SELECT n FROM sample").fetchall() == [(1,)]
                with db.transaction() as next_txn:
                    assert next_txn.live is True
                    assert db.execute(insert, (2,))
                assert next_txn.committed is True
                assert observer.execute(
                    "SELECT n FROM sample ORDER BY n"
                ).fetchall() == [
                    (1,),
                    (2,),
                ]

    def test_detected_rollback_skips_commit_without_a_statement_failure(
        self, tmp_path: Path
    ) -> None:
        with closing(Database(tmp_path / "wing.db")) as db:
            conn = db._conn
            assert conn is not None
            statements: list[str] = []
            conn.set_trace_callback(statements.append)
            with db.transaction() as txn:
                assert txn.live is True
                # 模拟 SQLite 已结束事务、门面尚未收到语句失败的状态。
                conn.execute("ROLLBACK")
                assert db.query("SELECT 1") == []
            assert txn.committed is False
            assert statements == ["BEGIN IMMEDIATE", "ROLLBACK"]

    def test_an_exception_rolls_back_and_propagates(self, tmp_path: Path) -> None:
        db = Database(tmp_path / "wing.db")
        with pytest.raises(RuntimeError):
            with db.transaction() as txn:
                db.execute(
                    "INSERT INTO audit_compaction (ts_ms, ts, session_id) "
                    "VALUES (?, ?, ?)",
                    (1, "t", "s"),
                )
                raise RuntimeError("boom")
        assert txn.committed is False
        assert db.query("SELECT * FROM audit_compaction") == []
        db.close()

    def test_nested_blocks_join_the_outer_transaction(self, tmp_path: Path) -> None:
        """嵌套不另起 BEGIN（SQLite 不支持）：内层看到的是同一笔事务、同一个句柄。"""
        db = Database(tmp_path / "wing.db")
        with db.transaction() as outer:
            db.execute(
                "INSERT INTO audit_compaction (ts_ms, ts, session_id) VALUES (?, ?, ?)",
                (1, "t", "s"),
            )
            with db.transaction() as inner:
                assert inner is outer
                assert inner.live is True
                db.execute(
                    "INSERT INTO audit_compaction (ts_ms, ts, session_id) "
                    "VALUES (?, ?, ?)",
                    (2, "t", "s"),
                )
            # 内层退出时还不能定论：提交由最外层说了算
            assert outer.committed is False
        assert outer.committed is True
        assert len(db.query("SELECT * FROM audit_compaction")) == 2
        db.close()

    def test_degraded_database_yields_a_dead_handle(self, tmp_path: Path) -> None:
        """库打不开时句柄 `live=False`（调用方据此跳过整段工作），也不会提交。"""
        blocker = tmp_path / "wing.db"
        blocker.mkdir()
        db = Database(blocker)
        assert not db.ready
        with db.transaction() as txn:
            assert txn.live is False
        assert txn.committed is False
        db.close()

    def test_commit_failure_is_reported_and_rolled_back(self, tmp_path: Path) -> None:
        """COMMIT 本身失败（磁盘 / IO）→ `committed=False`，数据不在库里。

        这条路径绕开了「语句返回值」这一层：块内每条语句都成功，提交却在最后一步
        失败。调用方只有看 `committed` 才知道没落库。
        """
        db = Database(tmp_path / "wing.db")
        conn = db._conn
        assert conn is not None
        db._conn = _CommitFails(conn)  # ty: ignore[invalid-assignment]
        try:
            with db.transaction() as txn:
                assert db.execute(
                    "INSERT INTO audit_compaction (ts_ms, ts, session_id) "
                    "VALUES (?, ?, ?)",
                    (1, "t", "s"),
                )
            assert txn.committed is False
        finally:
            db._conn = conn
        assert db.query("SELECT * FROM audit_compaction") == []
        db.close()

    def test_a_failed_read_also_rolls_the_block_back(self, tmp_path: Path) -> None:
        """读失败与写失败同样致命：事务块拿读结果决定写什么，读坏了写就不能提交。"""
        db = Database(tmp_path / "wing.db")
        with db.transaction() as txn:
            assert db.execute(
                "INSERT INTO audit_compaction (ts_ms, ts, session_id) VALUES (?, ?, ?)",
                (1, "t", "s"),
            )
            assert db.query("SELECT * FROM no_such_table") == []
        assert txn.committed is False
        assert db.query("SELECT * FROM audit_compaction") == []
        db.close()

    def test_read_failure_outside_a_transaction_is_still_silent(
        self, tmp_path: Path
    ) -> None:
        db = Database(tmp_path / "wing.db")
        assert db.query("SELECT * FROM no_such_table") == []
        # 没有事务可连累：之后再开事务照常提交
        with db.transaction() as txn:
            assert db.execute(
                "INSERT INTO audit_compaction (ts_ms, ts, session_id) VALUES (?, ?, ?)",
                (1, "t", "s"),
            )
        assert txn.committed is True
        db.close()

    def test_transaction_busy_timeout_override_is_restored(
        self, tmp_path: Path
    ) -> None:
        """短等锁上限只对这一笔生效，退出后恢复稳态值。"""
        db = Database(tmp_path / "wing.db")
        with db.transaction(busy_timeout_ms=50) as txn:
            assert txn.live is True
            assert db.query("PRAGMA busy_timeout")[0][0] == 50
        assert txn.committed is True
        assert db.query("PRAGMA busy_timeout")[0][0] == 5000
        # 回滚路径也恢复
        with db.transaction(busy_timeout_ms=50):
            db.execute("INSERT INTO no_such_table (x) VALUES (1)")
        assert db.query("PRAGMA busy_timeout")[0][0] == 5000
        db.close()

    def test_query_busy_timeout_override_is_restored(self, tmp_path: Path) -> None:
        """读路径的短等锁上限只对这一条查询生效（正常 / 出错两条路径都恢复）。"""
        db = Database(tmp_path / "wing.db")
        assert db.query("SELECT 1", busy_timeout_ms=250)[0][0] == 1
        assert db.query("PRAGMA busy_timeout")[0][0] == 5000
        # 出错路径：语句失败也要恢复（且不抛、不刷日志）
        assert db.query("SELECT * FROM no_such_table", busy_timeout_ms=250) == []
        assert db.query("PRAGMA busy_timeout")[0][0] == 5000
        db.close()

    def test_query_inside_a_transaction_keeps_the_transaction_override(
        self, tmp_path: Path
    ) -> None:
        """事务内的读不改等锁上限：块的收紧值归 `transaction()` 管，不能被抹掉。"""
        db = Database(tmp_path / "wing.db")
        with db.transaction(busy_timeout_ms=50) as txn:
            assert txn.live is True
            db.query("SELECT 1", busy_timeout_ms=250)
            assert db.query("PRAGMA busy_timeout")[0][0] == 50
        assert db.query("PRAGMA busy_timeout")[0][0] == 5000
        db.close()

    def test_execute_busy_timeout_override_applies_and_is_restored(
        self, tmp_path: Path
    ) -> None:
        """写路径的短等锁上限：本次执行期间生效，结束后恢复稳态值。"""
        db = Database(tmp_path / "wing.db")
        _expose_busy_timeout(db)
        assert db.execute(_BUSY_TIMEOUT_INTO_TS_MS, busy_timeout_ms=250) is True
        assert [row[0] for row in db.query("SELECT ts_ms FROM audit_compaction")] == [
            250
        ]
        assert db.query("PRAGMA busy_timeout")[0][0] == 5000
        db.close()

    def test_execute_busy_timeout_is_restored_after_a_failure(
        self, tmp_path: Path
    ) -> None:
        """出错路径也恢复（异常仍被吞掉、返回 False）。"""
        db = Database(tmp_path / "wing.db")
        assert (
            db.execute("INSERT INTO no_such_table (x) VALUES (1)", busy_timeout_ms=250)
            is False
        )
        assert db.query("PRAGMA busy_timeout")[0][0] == 5000
        db.close()

    def test_execute_inside_a_transaction_keeps_the_transaction_override(
        self, tmp_path: Path
    ) -> None:
        """事务内的写不改等锁上限：块的收紧值归 `transaction()` 管。"""
        db = Database(tmp_path / "wing.db")
        _expose_busy_timeout(db)
        with db.transaction(busy_timeout_ms=50) as txn:
            assert txn.live is True
            assert db.execute(_BUSY_TIMEOUT_INTO_TS_MS, busy_timeout_ms=250) is True
            assert db.query("PRAGMA busy_timeout")[0][0] == 50
        assert txn.committed is True
        assert [row[0] for row in db.query("SELECT ts_ms FROM audit_compaction")] == [
            50
        ]
        assert db.query("PRAGMA busy_timeout")[0][0] == 5000
        db.close()

    def test_reads_inside_the_block_see_uncommitted_writes(
        self, tmp_path: Path
    ) -> None:
        """读—改—写要在同一笔事务里：块内的 SELECT 看得到块内刚写的行。"""
        db = Database(tmp_path / "wing.db")
        with db.transaction():
            db.execute(
                "INSERT INTO audit_compaction (ts_ms, ts, session_id) VALUES (?, ?, ?)",
                (1, "t", "s"),
            )
            assert len(db.query("SELECT * FROM audit_compaction")) == 1
        db.close()


class TestCrossThreadUse:
    def test_queries_from_a_worker_thread(self, tmp_path: Path) -> None:
        """连接跨线程共享（`check_same_thread=False`）：工作线程能读也能写。"""
        db = Database(tmp_path / "wing.db")
        assert db.execute(
            "INSERT INTO audit_compaction (ts_ms, ts, session_id) VALUES (?, ?, ?)",
            (1, "t", "main"),
        )
        seen: list[Any] = []

        def worker() -> None:
            seen.append(len(db.query("SELECT * FROM audit_compaction")))
            seen.append(
                db.execute(
                    "INSERT INTO audit_compaction (ts_ms, ts, session_id) "
                    "VALUES (?, ?, ?)",
                    (2, "t", "worker"),
                )
            )

        thread = threading.Thread(target=worker)
        thread.start()
        thread.join()
        assert seen == [1, True]
        assert len(db.query("SELECT * FROM audit_compaction")) == 2
        db.close()

    def test_concurrent_transactions_do_not_interleave(self, tmp_path: Path) -> None:
        """两个线程各自的「读—改—写」不能交叉：簿记结果必须精确。"""
        db = Database(tmp_path / "wing.db")
        db.execute(
            "INSERT INTO audit_compaction (ts_ms, ts, session_id, original_tokens) "
            "VALUES (?, ?, ?, ?)",
            (1, "t", "s", 0),
        )
        barrier = threading.Barrier(8)

        def bump() -> None:
            barrier.wait()
            for _ in range(10):
                with db.transaction():
                    row = db.query("SELECT original_tokens AS n FROM audit_compaction")[
                        0
                    ]
                    db.execute(
                        "UPDATE audit_compaction SET original_tokens = ?",
                        (int(row["n"]) + 1,),
                    )

        threads = [threading.Thread(target=bump) for _ in range(8)]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        assert (
            db.query("SELECT original_tokens AS n FROM audit_compaction")[0]["n"] == 80
        )
        db.close()

    def test_close_waits_for_an_open_transaction(self, tmp_path: Path) -> None:
        """`close()` 等在途事务结束再关连接：不能在事务中途把连接抽走。"""
        db = Database(tmp_path / "wing.db")
        closer = threading.Thread(target=db.close, daemon=True)
        with db.transaction() as txn:
            assert txn.live is True
            closer.start()
            time.sleep(0.05)
            assert closer.is_alive(), "close 不得在事务中途关掉连接"
        closer.join(timeout=5)
        assert not closer.is_alive()
        assert not db.ready

    def test_singleton_is_created_once_under_contention(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """首次访问可能来自任一工作线程：并发 `get_database()` 只能开出一份连接。"""
        monkeypatch.setenv("WING_HOME", str(tmp_path / "home"))
        reset_database()
        created: list[Any] = []
        barrier = threading.Barrier(6)

        def grab() -> None:
            barrier.wait()
            created.append(get_database())

        threads = [threading.Thread(target=grab) for _ in range(6)]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        assert len({id(database) for database in created}) == 1
        assert all(database.ready for database in created)
        reset_database()


class TestSchemaTooNew:
    def test_higher_version_degrades_without_writing(self, tmp_path: Path) -> None:
        path = tmp_path / "wing.db"
        conn = sqlite3.connect(path)
        conn.execute(f"PRAGMA user_version = {SCHEMA_VERSION + 5}")
        conn.commit()
        conn.close()

        db = Database(path)
        assert not db.ready
        assert (
            db.execute(
                "INSERT INTO audit_llm_call (ts_ms, ts, model) VALUES (?, ?, ?)",
                (1, "t", "m"),
            )
            is False
        )
        assert db.query("SELECT 1") == []
        # 不迁移、不降级写：版本原样保留
        conn = sqlite3.connect(path)
        assert conn.execute("PRAGMA user_version").fetchone()[0] == SCHEMA_VERSION + 5
        conn.close()


# ============================================================
# 降级
# ============================================================


class TestDegradation:
    def test_unopenable_path_degrades_silently(self, tmp_path: Path) -> None:
        """路径被占成目录 → 打不开 → ready=False、写返回 False、无异常、只留一条 ERROR。"""
        blocked = tmp_path / "wing.db"
        blocked.mkdir()

        db = Database(blocked)
        assert not db.ready
        assert (
            db.execute(
                "INSERT INTO audit_llm_call (ts_ms, ts, model) VALUES (1, 't', 'm')"
            )
            is False
        )
        assert (
            db.executemany(
                "INSERT INTO audit_tool_call (ts_ms, ts, tool_name, success) VALUES (?,?,?,?)",
                [(1, "t", "Bash", 1)],
            )
            is False
        )
        assert db.query("SELECT 1") == []
        # 降级后 close 幂等
        db.close()
        db.close()

    def test_error_logged_once_at_open(
        self, tmp_path: Path, wing_warnings: list[str]
    ) -> None:
        """打开失败留一条痕（ERROR 级别由 wing_warnings 的 handler 捕获），之后不再刷。"""
        blocked = tmp_path / "wing.db"
        blocked.mkdir()
        db = Database(blocked)
        for _ in range(5):
            db.execute("SELECT 1")
        assert len([m for m in wing_warnings if "wing.db disabled" in m]) == 1

    def test_write_failure_warns_once_then_silent(
        self, tmp_path: Path, wing_warnings: list[str]
    ) -> None:
        """打开成功但语句错 → 首次一条 WARNING，之后同样失败不再刷日志。"""
        db = Database(tmp_path / "wing.db")
        assert db.ready
        for _ in range(3):
            assert db.execute("INSERT INTO no_such_table (x) VALUES (1)") is False
        warnings = [m for m in wing_warnings if "wing.db write failed" in m]
        assert len(warnings) == 1
        # 连不上不是它的错：健康语句照常成功
        assert db.execute(
            "INSERT INTO audit_llm_call (ts_ms, ts, model) VALUES (?, ?, ?)",
            (1, "t", "m"),
        )
        db.close()

    def test_bad_sql_does_not_escape(self, tmp_path: Path) -> None:
        """任何异常都不外泄——包括**不是** sqlite3.Error 的那一类。"""
        db = Database(tmp_path / "wing.db")
        # sql 不是 str → TypeError（非 sqlite3.Error，仍须吞掉）
        assert db.execute(cast(Any, None)) is False
        db.close()


# ============================================================
# 单例
# ============================================================


class TestSingleton:
    def test_get_close_reset(self) -> None:
        close_database()
        home = Path(os.environ["WING_HOME"])
        assert get_database().path == home / "core" / "wing.db"
        assert get_database() is get_database()

        first = get_database()
        close_database()
        assert get_database() is not first

        second = get_database()
        reset_database()
        assert get_database() is not second

    def test_close_is_idempotent(self) -> None:
        get_database()
        close_database()
        close_database()
