"""tests/test_db_maintenance.py — wing.db 的空间回收（阈值门控 + 网关 job）。

被守的语义（``Database.reclaim_free_pages`` / ``wing.background.db_reclaim``）：

  - **真的把空页还给文件系统**：灌一张大表再 ``DROP``（``auto_vacuum=NONE`` 只把页挂
    回 freelist，文件一字节不还）→ 回收后**文件字节**缩回数据大小、freelist 归零、
    数据行与 ``user_version`` 原样还在；
  - **两条门控**：占比或字节数任一不达标就返回 ``None``、文件字节不变（常态巡检只是
    一次只读探测，不会无缘无故重写库）；
  - **截短被挡住不算成功**：``wal_checkpoint(TRUNCATE)`` 撞上活跃读者只返回 ``busy=1``
    （不抛异常）——必须留 WARNING、不报「已回收」，并且下一轮能接上；
  - **放弃与失败都不降级**：另一个连接攥着写锁 → 按 250 ms 超时放弃；VACUUM 撞错 →
    一行 WARNING。两者都不 ``_degrade()``，库照常能读写；
  - **事务内是静默跳过**（SQLite 不允许事务里 VACUUM，那不是故障）；
  - **降级库是 no-op**：路径被占成目录 ⇒ 两个入口都是 ``None``，不抛；
  - **幂等**：连调两次，第二次跳过；
  - **网关接线**：只有正常模式注册 ``db-reclaim``（每天一轮、启动后 15 s 首跑），
    载荷把整条回收路径放在工作线程里跑——阻塞期间事件循环照常转。
"""

from __future__ import annotations

import asyncio
import contextlib
import sqlite3
import threading
import time
from pathlib import Path

import pytest

from wing.db import get_database, reset_database
from wing.db.database import (
    RECLAIM_MIN_FREE_BYTES,
    RECLAIM_MIN_FREE_RATIO,
    Database,
    FreePageReport,
)
from wing.db.migrations import SCHEMA_VERSION

#: 制造 freelist 的灌入量。真按默认阈值灌 64 MiB 太慢（单测要秒级），所以这里显式
#: 传更小的 ``min_bytes``——默认阈值本身由 :func:`test_reclaim_defaults_are_the_shipped_ones`
#: 钉住。
_BLOAT_BYTES = 8 << 20
_BLOAT_ROW_BYTES = 1 << 20
_MIN_BYTES = 1 << 20


def _bloat_and_drop(db: Database, *, bytes_: int = _BLOAT_BYTES) -> None:
    """灌一张大表再 DROP：页进 freelist，文件尺寸纹丝不动。"""
    assert db.execute("CREATE TABLE bloat (x BLOB)")
    rows = [(min(_BLOAT_ROW_BYTES, bytes_),)] * max(1, bytes_ // _BLOAT_ROW_BYTES)
    assert db.executemany("INSERT INTO bloat (x) VALUES (zeroblob(?))", rows)
    assert db.execute("DROP TABLE bloat")


def _report(db: Database) -> FreePageReport:
    report = db.free_page_report()
    assert isinstance(report, FreePageReport)
    return report


def test_reclaim_returns_free_pages_to_the_filesystem(tmp_path: Path) -> None:
    path = tmp_path / "wing.db"
    db = Database(path)
    assert db.ready
    assert db.execute(
        "INSERT INTO audit_llm_call (ts_ms, ts, model) VALUES (?, ?, ?)",
        (1, "2024-01-01T00:00:00", "m"),
    )
    _bloat_and_drop(db)

    # DROP 之后：空页在 freelist 上，文件一个字节没缩（auto_vacuum=NONE 的全部含义）
    bloated = path.stat().st_size
    report = _report(db)
    assert report.free_ratio >= RECLAIM_MIN_FREE_RATIO
    assert report.free_bytes >= _BLOAT_BYTES
    assert bloated >= report.free_bytes

    result = db.reclaim_free_pages(min_bytes=_MIN_BYTES)

    assert result is not None
    assert result.bytes_before == bloated
    assert result.bytes_after == path.stat().st_size
    assert result.bytes_after < result.bytes_before // 8
    assert result.freelist_pages_before > 0
    assert result.freelist_pages_after == 0
    assert result.duration_seconds >= 0
    # 数据与 schema 都没被回收动过
    rows = db.query("SELECT ts_ms, model FROM audit_llm_call")
    assert [tuple(row) for row in rows] == [(1, "m")]
    assert db.query("PRAGMA user_version")[0][0] == SCHEMA_VERSION
    assert _report(db).freelist_count == 0
    db.close()


def test_reclaim_below_the_byte_threshold_is_a_no_op(tmp_path: Path) -> None:
    """freelist 占比够高、字节数不到阈值 → 不动手（默认 64 MiB 就是防这个）。"""
    path = tmp_path / "wing.db"
    db = Database(path)
    # 灌 256 KB 再 DROP：占比远超 25%，但离 64 MiB 差着两个数量级
    _bloat_and_drop(db, bytes_=256 << 10)
    report = _report(db)
    assert report.free_ratio >= RECLAIM_MIN_FREE_RATIO
    assert report.free_bytes < RECLAIM_MIN_FREE_BYTES
    before = path.stat().st_size

    assert db.reclaim_free_pages() is None

    assert path.stat().st_size == before
    assert _report(db).freelist_count == report.freelist_count
    db.close()


def test_reclaim_below_the_ratio_threshold_is_a_no_op(tmp_path: Path) -> None:
    """字节数够、占比不够（活数据很大）→ 也不动手；把 ``min_ratio`` 放开才回收。"""
    path = tmp_path / "wing.db"
    db = Database(path)
    # 4 MiB 活数据 + 1 MiB freelist：占比约 20%，低于默认的 25%
    assert db.execute("CREATE TABLE live (x BLOB)")
    assert db.executemany("INSERT INTO live (x) VALUES (zeroblob(?))", [(1 << 20,)] * 4)
    _bloat_and_drop(db, bytes_=1 << 20)
    report = _report(db)
    assert report.free_bytes >= 512 << 10
    assert report.free_ratio < RECLAIM_MIN_FREE_RATIO
    # 比逻辑页大小（WAL 里还没落盘的页也算），不跟随时序变化的 stat 比
    before = report.live_bytes

    assert db.reclaim_free_pages(min_bytes=512 << 10) is None
    assert _report(db).freelist_count == report.freelist_count

    # 占比门槛是入参：放开它，同一份库就值得回收了
    result = db.reclaim_free_pages(min_bytes=512 << 10, min_ratio=0.1)
    assert result is not None
    assert result.bytes_after < before
    assert len(db.query("SELECT * FROM live")) == 4
    db.close()


def test_degraded_database_never_reclaims(tmp_path: Path) -> None:
    """库路径被占成目录（打不开）⇒ 两个入口都是 ``None``，不抛。"""
    path = tmp_path / "wing.db"
    path.mkdir(parents=True)
    db = Database(path)
    assert not db.ready

    assert db.free_page_report() is None
    assert db.reclaim_free_pages() is None
    db.close()


def test_second_reclaim_is_skipped(tmp_path: Path) -> None:
    """连调两次：第一次回收，第二次 freelist 已归零 → 跳过（幂等）。"""
    path = tmp_path / "wing.db"
    db = Database(path)
    _bloat_and_drop(db, bytes_=4 << 20)

    assert db.reclaim_free_pages(min_bytes=_MIN_BYTES) is not None
    size = path.stat().st_size
    assert db.reclaim_free_pages(min_bytes=_MIN_BYTES) is None
    assert path.stat().st_size == size
    db.close()


def test_reclaim_defaults_are_the_shipped_ones() -> None:
    """默认门控：freelist 占比 ≥ 25% 且可回收 ≥ 64 MiB。"""
    assert RECLAIM_MIN_FREE_RATIO == 0.25
    assert RECLAIM_MIN_FREE_BYTES == 64 * 1024 * 1024


def test_truncate_deferred_when_a_reader_holds_the_wal(
    tmp_path: Path, wing_warnings: list[str]
) -> None:
    """截短被活跃读者挡住：不谎报成功，下一轮只补一次 checkpoint 就把文件缩下来。

    ``PRAGMA wal_checkpoint(TRUNCATE)`` 撞上读快照时**不抛异常**，只返回 ``busy=1``。
    丢掉这个信号就会在文件一个字节没变的情况下报「已回收」，而 freelist 已被 VACUUM
    清零——之后每天的门控都不再命中，文件要等到进程退出才缩。所以它必须留 WARNING、
    返回 ``None``，并且下一轮（按「文件比逻辑页大出来的尾巴」这条门控）还能接上。
    """
    path = tmp_path / "wing.db"
    db = Database(path)
    _bloat_and_drop(db, bytes_=4 << 20)
    size_before = path.stat().st_size

    reader = sqlite3.connect(path, isolation_level=None)
    reader.execute("BEGIN")
    reader.execute("SELECT count(*) FROM audit_llm_call").fetchone()
    try:
        assert db.reclaim_free_pages(min_bytes=_MIN_BYTES) is None
        # VACUUM 的成果在（freelist 归零），但文件一个字节没缩
        assert path.stat().st_size == size_before
        assert _report(db).freelist_count == 0
    finally:
        reader.execute("ROLLBACK")
        reader.close()

    # 读者走了之后：不必再 VACUUM 一遍，一次 checkpoint 就够
    retry = db.reclaim_free_pages(min_bytes=_MIN_BYTES)
    assert retry is not None
    assert retry.freelist_pages_before == 0
    assert retry.bytes_after == path.stat().st_size
    assert retry.bytes_after < size_before // 8
    db.close()
    assert any("wing.db truncate deferred" in m for m in wing_warnings)


def test_reclaim_gives_up_when_another_connection_holds_the_write_lock(
    tmp_path: Path, wing_warnings: list[str]
) -> None:
    """另一个连接攥着写锁：这一轮干脆放弃，不按 5 s 稳态超时陪等、不降级。"""
    path = tmp_path / "wing.db"
    db = Database(path)
    _bloat_and_drop(db, bytes_=4 << 20)

    blocker = sqlite3.connect(path, isolation_level=None)
    blocker.execute("BEGIN IMMEDIATE")
    try:
        started = time.perf_counter()
        assert db.reclaim_free_pages(min_bytes=_MIN_BYTES) is None
        elapsed = time.perf_counter() - started
    finally:
        blocker.execute("ROLLBACK")
        blocker.close()

    assert elapsed < 2.0  # busy_timeout 收到 250 ms：放弃得干脆，不按住门面锁 5 s
    assert db.ready is True
    assert db.query("PRAGMA busy_timeout")[0][0] == 5000  # 稳态值已恢复
    assert db.execute(
        "INSERT INTO audit_llm_call (ts_ms, ts, model) VALUES (?, ?, ?)",
        (2, "2024-01-01T00:00:01", "m"),
    )
    # 锁放开之后同一轮就能回收成功（放弃的只是那一轮，不是能力）
    assert db.reclaim_free_pages(min_bytes=_MIN_BYTES) is not None
    db.close()
    assert any("wing.db reclaim skipped" in m for m in wing_warnings)


def test_reclaim_inside_a_transaction_is_skipped(tmp_path: Path) -> None:
    """事务块内调用是静默跳过（SQLite 不允许事务里 VACUUM，不是故障、不该报错）。"""
    path = tmp_path / "wing.db"
    db = Database(path)
    _bloat_and_drop(db, bytes_=4 << 20)

    with db.transaction() as txn:
        assert txn.live is True
        assert db.reclaim_free_pages(min_bytes=_MIN_BYTES) is None
        assert db.execute(
            "INSERT INTO audit_llm_call (ts_ms, ts, model) VALUES (?, ?, ?)",
            (3, "2024-01-01T00:00:02", "m"),
        )
    assert txn.committed is True
    assert len(db.query("SELECT * FROM audit_llm_call")) == 1
    db.close()


def test_page_report_failure_is_none_not_an_exception(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, wing_warnings: list[str]
) -> None:
    """只读探测坏了也只是 ``None`` + 一行 WARNING：探测口不能让调用方崩。"""
    import wing.db.database as db_mod

    db = Database(tmp_path / "wing.db")

    def _boom(conn: object) -> None:
        raise sqlite3.OperationalError("database disk image is malformed")

    monkeypatch.setattr(db_mod, "_read_page_report", _boom)

    assert db.free_page_report() is None
    assert db.reclaim_free_pages() is None
    assert db.ready is True
    db.close()
    assert any("wing.db reclaim skipped" in message for message in wing_warnings)


def test_reclaim_survives_a_failed_recheck(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, wing_warnings: list[str]
) -> None:
    """回收成功之后的复检失败：回收照常算成功（文件确实缩了），只是对账数字缺失。"""
    import wing.db.database as db_mod

    db = Database(tmp_path / "wing.db")
    _bloat_and_drop(db, bytes_=4 << 20)
    real = db_mod._read_page_report
    calls = 0

    def _flaky(conn: sqlite3.Connection) -> FreePageReport:
        nonlocal calls
        calls += 1
        if calls > 1:  # 第一次是门控那读，第二次才是回收后的复检
            raise sqlite3.OperationalError("database disk image is malformed")
        return real(conn)

    monkeypatch.setattr(db_mod, "_read_page_report", _flaky)

    result = db.reclaim_free_pages(min_bytes=_MIN_BYTES)

    assert result is not None
    assert result.freelist_pages_after is None
    assert result.bytes_after == (tmp_path / "wing.db").stat().st_size
    assert result.bytes_after < result.bytes_before
    db.close()
    assert any("page report is unreadable" in m for m in wing_warnings)


def test_file_bytes_falls_back_to_page_accounting(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """``stat`` 取不到尺寸时退回页账——对账不该因为取尺寸失败而断。"""
    db = Database(tmp_path / "wing.db")
    report = _report(db)
    monkeypatch.setattr(db, "_path", tmp_path / "moved-away.db")

    assert db._file_bytes(report) == report.live_bytes
    db.close()


# ============================================================
# 网关接线
# ============================================================

_MINIMAL_YAML = """\
providers:
  - name: p
    base_url: http://127.0.0.1:1/v1
    api_key: k
    models: [{name: m}]
agents:
  - name: default
    model: m
"""


def _gateway(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, *, text: str | None = _MINIMAL_YAML
):
    """tmp WING_HOME + 真 ``GatewayServer``（``text=None`` ⇒ setup mode 降级启动）。"""
    from wing.config import reset_config

    monkeypatch.setenv("WING_HOME", str(tmp_path))
    monkeypatch.setenv("WING_SESSIONS_PATH", str(tmp_path / "sessions"))
    reset_config()
    if text is not None:
        path = tmp_path / "core" / "config.yaml"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
    from wing.gateway.server import GatewayServer

    return GatewayServer()


@pytest.mark.asyncio
async def test_gateway_registers_the_daily_reclaim_job(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """转入正常模式的第 ⑤ 步装上 ``db-reclaim``：每天一轮、启动后 15 s 首跑。"""
    from wing.background.db_reclaim import (
        DB_RECLAIM_INTERVAL_SECONDS,
        DB_RECLAIM_STARTUP_DELAY_SECONDS,
    )

    before = time.monotonic()
    server = _gateway(tmp_path, monkeypatch)
    registered = time.monotonic()

    assert server.in_setup_mode is False
    assert "db-reclaim" in server._background.jobs
    job = server._background._jobs["db-reclaim"]
    assert job.interval == DB_RECLAIM_INTERVAL_SECONDS == 86400.0
    assert DB_RECLAIM_STARTUP_DELAY_SECONDS == 15.0
    # 首跑排在**启动后 15 s**：既不是立刻（避开开机第一波），也不是下一轮
    assert job.next_run >= before + DB_RECLAIM_STARTUP_DELAY_SECONDS
    assert job.next_run - registered <= DB_RECLAIM_STARTUP_DELAY_SECONDS


@pytest.mark.asyncio
async def test_setup_mode_does_not_register_the_reclaim_job(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """setup mode 下不挂后台 job——回收只在转入正常模式时安装。"""
    server = _gateway(tmp_path, monkeypatch, text=None)

    assert server.in_setup_mode is True
    assert "db-reclaim" not in server._background.jobs


@pytest.mark.asyncio
async def test_reclaim_job_does_not_block_the_event_loop(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """载荷在工作线程里跑：回收阻塞的这段时间，事件循环照常转（ticker 不被冻住）。"""
    from wing.background.db_reclaim import _reclaim_db

    monkeypatch.setenv("WING_HOME", str(tmp_path))
    reset_database()
    db = get_database()
    release = threading.Event()
    entered: list[int] = []
    real = db.reclaim_free_pages

    def _slow() -> None:
        entered.append(threading.get_ident())
        release.wait(5.0)  # 模拟 VACUUM 持锁的那一段
        real()

    monkeypatch.setattr(db, "reclaim_free_pages", _slow)
    ticks = 0

    async def _ticker() -> None:
        nonlocal ticks
        while True:
            await asyncio.sleep(0.01)
            ticks += 1

    ticker = asyncio.create_task(_ticker())
    job = asyncio.create_task(_reclaim_db())
    for _ in range(500):  # 等回收真的开始
        if entered:
            break
        await asyncio.sleep(0.01)
    assert entered, "回收没有被调起来"

    while_blocked = ticks
    await asyncio.sleep(0.2)  # 回收仍卡着：这 200 ms 里循环必须照常转
    assert ticks - while_blocked >= 10
    assert entered[0] != threading.get_ident()

    release.set()
    await job
    ticker.cancel()
    with contextlib.suppress(asyncio.CancelledError):
        await ticker
