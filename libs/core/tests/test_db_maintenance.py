"""tests/test_db_maintenance.py — ``wing.db`` 的空闲页回收（VACUUM）。

覆盖：
  - ``footprint()`` 只读：不存在的库 → ``None`` 且**不建文件**；路径不是库（目录）→ ``None``；
  - ``footprint()`` 读得出真实的页账（构造 40 MiB 空闲页 → page_count / freelist 对账）；
  - ``reclaim_free_pages()``：门限命中 → 文件缩回真实大小、freelist 归零、数据逐行不变
    （**含进程单例还开着连接的场景**——网关就是这样：先 ``get_database()`` 再回收，WAL
    模式下不 checkpoint 主文件一毫米都不缩）；
  - 门限是「字节 + 占比」两条：任一条不满足 → ``skipped``，文件一个字节都不动；
  - 失败不抛：写锁被另一个连接攥着 → 落在 ``error`` 字段，异常不外泄；
  - 回收之后进程单例 ``Database`` 照常读写。
"""

from __future__ import annotations

import logging
import sqlite3
from collections.abc import Iterator
from pathlib import Path

import pytest

from wing.db import database_path, get_database
from wing.db.maintenance import (
    FREE_PAGES_MIN_BYTES,
    FREE_PAGES_MIN_RATIO,
    ReclaimResult,
    footprint,
    reclaim_free_pages,
)

#: 往库里塞多少 MB 的「待删数据」：超过 FREE_PAGES_MIN_BYTES（32 MiB）才有余量。
_BLOAT_ROWS = 40
_ROW_BYTES = 1_000_000


def _bloated_database(path: Path, *, rows: int = _BLOAT_ROWS, wal: bool = True) -> None:
    """建一份「刚被 DROP 掉一张大表」的库：``rows`` 个 1 MB 的行 → 整表删掉。

    删完立刻关连接（最后一个连接关闭会把 WAL 回填进主文件），于是主文件里躺着
    ``rows`` MB 的 freelist——正是 schema v6 删掉 ``cache_segment`` 之后的样子。
    """
    path.parent.mkdir(parents=True, exist_ok=True)
    conn = sqlite3.connect(path, isolation_level=None)
    try:
        if wal:
            conn.execute("PRAGMA journal_mode=WAL")
        conn.execute("CREATE TABLE keeper (v TEXT)")
        conn.execute("INSERT INTO keeper (v) VALUES ('keep')")
        conn.execute("CREATE TABLE bloat (id INTEGER PRIMARY KEY, payload BLOB)")
        conn.executemany(
            "INSERT INTO bloat (payload) VALUES (?)", [(b"x" * _ROW_BYTES,)] * rows
        )
        conn.execute("DROP TABLE bloat")
    finally:
        conn.close()


def _free_ratio(path: Path) -> float:
    foot = footprint(path)
    assert foot is not None
    return foot.free_bytes / foot.file_bytes


# ============================================================
# footprint
# ============================================================


def test_footprint_of_missing_database_is_none_and_creates_nothing(
    tmp_path: Path,
) -> None:
    """只读 URI：不存在的路径只是 ``None``——绝不顺手建一个空库出来。"""
    path = tmp_path / "core" / "wing.db"

    assert footprint(path) is None
    assert not path.exists()
    assert not path.with_name(path.name + "-wal").exists()
    assert not path.with_name(path.name + "-shm").exists()


def test_footprint_of_unopenable_path_is_none(tmp_path: Path) -> None:
    """库位置被占成目录（sqlite 打不开）→ ``None``，不抛。"""
    path = tmp_path / "wing.db"
    path.mkdir()

    assert footprint(path) is None


def test_footprint_of_a_non_database_file_is_none(tmp_path: Path) -> None:
    """文件在、但不是库（垃圾字节）：``connect`` 是懒的，错要到第一条 PRAGMA 才出来。"""
    path = tmp_path / "wing.db"
    path.write_bytes(b"not a sqlite database" * 64)

    assert footprint(path) is None
    assert reclaim_free_pages(path).skipped is True


def test_reclaim_skips_an_empty_database_file(tmp_path: Path) -> None:
    """零字节的 ``wing.db``（建了文件还没写过）：页账是 0 页 → 门限不过，不 VACUUM。"""
    path = tmp_path / "wing.db"
    path.write_bytes(b"")

    foot = footprint(path)

    assert foot is not None and foot.page_count == 0
    assert reclaim_free_pages(path).skipped is True


def test_footprint_reads_pages_of_an_existing_database(tmp_path: Path) -> None:
    """页账读的是真数：40 MiB 的 freelist 对得上落盘大小与门限。"""
    path = tmp_path / "wing.db"
    _bloated_database(path)

    foot = footprint(path)

    assert foot is not None
    assert foot.page_size > 0
    assert foot.free_bytes >= _BLOAT_ROWS * _ROW_BYTES
    assert foot.free_bytes >= FREE_PAGES_MIN_BYTES
    assert (
        foot.file_bytes == path.stat().st_size
    )  # 干净关闭的 WAL 库：逻辑页账即落盘大小
    # 几乎整份文件都是空洞（40 MB 数据删光了，只剩一张两行的 keeper 表）
    assert foot.free_bytes / foot.file_bytes > 0.99


# ============================================================
# reclaim_free_pages
# ============================================================


def test_reclaim_shrinks_the_file_and_keeps_every_row(tmp_path: Path) -> None:
    """门限命中 → VACUUM：文件缩回真实大小、freelist 归零、数据一行不少。"""
    path = tmp_path / "wing.db"
    _bloated_database(path)
    before = footprint(path)
    assert before is not None and before.file_bytes >= FREE_PAGES_MIN_BYTES

    result = reclaim_free_pages(path)

    assert isinstance(result, ReclaimResult)
    assert result.skipped is False
    assert result.error is None
    assert result.before == before
    assert result.after is not None
    assert result.after.freelist_count == 0
    assert result.duration_s >= 0
    # 主文件真的缩了（不是只有页数归位）：WAL 模式下不 checkpoint 就不会缩
    assert path.stat().st_size < 1024 * 1024
    assert path.stat().st_size == result.after.file_bytes
    assert _free_ratio(path) == 0.0
    # 数据原样在：keeper 那行还在，audit 以外一行没丢
    conn = sqlite3.connect(f"{path.as_uri()}?mode=ro", uri=True)
    try:
        assert conn.execute("SELECT v FROM keeper").fetchall() == [("keep",)]
        assert conn.execute("PRAGMA freelist_count").fetchone()[0] == 0
    finally:
        conn.close()


def test_reclaim_shrinks_while_the_process_database_holds_a_connection(
    tmp_path: Path,
) -> None:
    """网关的真实形态：进程单例先开库（WAL 连接一直开着），回收走另一条连接。

    WAL 模式下 VACUUM 把重写后的库写进 WAL——不 checkpoint 的话主文件一毫米都不缩
    （页数已经归位、``wing_db_size_bytes`` 还挂在 40 MB）。这条盯的就是那一步。
    """
    path = database_path()
    _bloated_database(path)
    db = get_database()  # 单例：进程级那条连接（与网关 lifespan 同序）
    assert db.ready

    result = reclaim_free_pages(path)

    assert result.skipped is False and result.error is None
    assert path.stat().st_size < 1024 * 1024
    assert _free_ratio(path) == 0.0
    # 单例照常读写（回收没有把它弄坏）
    assert db.execute(
        "INSERT INTO audit_llm_call (ts_ms, ts, model) VALUES (?, ?, ?)",
        (1, "2024-01-01T00:00:00", "m"),
    )
    assert len(db.query("SELECT * FROM audit_llm_call")) == 1


def test_threshold_needs_both_bytes_and_ratio(tmp_path: Path) -> None:
    """两条门限都要过：只满足字节 / 只满足占比 → ``skipped``，文件不动。"""
    path = tmp_path / "wing.db"
    _bloated_database(path, rows=4)  # ~4 MB 空闲页：占比够，字节不够
    size_before = path.stat().st_size

    byte_short = reclaim_free_pages(path)
    ratio_short = reclaim_free_pages(path, min_free_bytes=0, min_free_ratio=0.99999)

    for result in (byte_short, ratio_short):
        assert result.skipped is True
        assert result.error is None
        assert result.after is None
        assert result.duration_s == 0.0
    assert path.stat().st_size == size_before
    assert _free_ratio(path) > FREE_PAGES_MIN_RATIO  # 占比确实够，被字节门槛拦下的


def test_reclaim_skips_a_missing_or_unopenable_database(tmp_path: Path) -> None:
    """库不存在 / 打不开（目录）→ ``skipped``，不抛、不建文件。"""
    missing = tmp_path / "core" / "wing.db"
    occupied = tmp_path / "occupied" / "wing.db"
    occupied.mkdir(parents=True)

    for path in (missing, occupied):
        result = reclaim_free_pages(path)
        assert result.skipped is True
        assert result.before is None
        assert result.error is None
    assert not missing.exists()
    assert occupied.is_dir()


def test_reclaim_reports_a_lock_conflict_as_an_error(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """另一个连接攥着写锁 → ``error`` 字段（不是异常）。启动期最多陪等 busy_timeout。"""
    import wing.db.maintenance as maintenance

    path = tmp_path / "wing.db"
    _bloated_database(path)
    size_before = path.stat().st_size
    monkeypatch.setattr(maintenance, "_BUSY_TIMEOUT_MS", 50)

    holder = sqlite3.connect(path, isolation_level=None)
    holder.execute("BEGIN IMMEDIATE")
    holder.execute("CREATE TABLE held (x INTEGER)")
    try:
        result = reclaim_free_pages(path)
    finally:
        holder.execute("ROLLBACK")
        holder.close()

    assert result.skipped is False
    assert result.error is not None and "locked" in result.error.lower()
    assert result.after is None
    assert result.duration_s > 0
    assert path.stat().st_size == size_before

    # 锁放开之后同一个调用照常成功（幂等：这次没回收成，下一次再来）
    assert reclaim_free_pages(path).error is None
    assert path.stat().st_size < 1024 * 1024


def test_reclaim_works_on_a_rollback_journal_database(tmp_path: Path) -> None:
    """非 WAL 库（``journal_mode=delete``）：没有 WAL 要回填，VACUUM 就地重写并截断。"""
    path = tmp_path / "wing.db"
    _bloated_database(path, wal=False)

    result = reclaim_free_pages(path)

    assert result.skipped is False and result.error is None
    assert result.after is not None and result.after.freelist_count == 0
    assert path.stat().st_size < 1024 * 1024
    assert not path.with_name(path.name + "-wal").exists()


def test_reclaim_reports_a_file_that_could_not_be_truncated(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """有读者持快照 → WAL 回填不完：页归位了，主文件却没缩——这条必须报 ``error``。

    ``PRAGMA wal_checkpoint(TRUNCATE)`` 在读者持快照时**不抛异常**（等满 ``busy_timeout``
    返回 ``busy=1``），所以只看「VACUUM 没报错」会谎报「文件缩了」。
    """
    import wing.db.maintenance as maintenance

    path = tmp_path / "wing.db"
    _bloated_database(path)
    size_before = path.stat().st_size
    monkeypatch.setattr(maintenance, "_BUSY_TIMEOUT_MS", 50)

    reader = sqlite3.connect(path, isolation_level=None)
    reader.execute("BEGIN")
    reader.execute("SELECT count(*) FROM keeper").fetchone()  # 持住一个读快照
    try:
        result = reclaim_free_pages(path)
        size_after = path.stat().st_size  # 读者还攥着快照：主文件没有缩
    finally:
        reader.execute("ROLLBACK")
        reader.close()

    assert result.skipped is False
    assert result.error is not None and "not truncated" in result.error, result
    assert result.after is not None and result.after.freelist_count == 0
    assert size_after == size_before
    assert _free_ratio(path) == 0.0


def test_reclaim_is_a_no_op_on_a_clean_database() -> None:
    """干净的小库（迁移刚跑完）：两条门限都不过 → ``skipped``，连写连接都不开。"""
    path = database_path()
    db = get_database()
    assert db.ready

    result = reclaim_free_pages(path)

    assert result.skipped is True
    assert result.before == footprint(path)
    assert result.before is not None and result.before.freelist_count == 0
    assert result.after is None


# ============================================================
# 网关启动钩子（lifespan 里那一次调用）
# ============================================================


@pytest.fixture
def wing_logs(caplog: pytest.LogCaptureFixture) -> Iterator[pytest.LogCaptureFixture]:
    """捕获 wing logger 的 INFO 及以上记录（库 logger ``propagate=False``）。"""
    caplog.set_level(logging.INFO, logger="wing")
    logger = logging.getLogger("wing")
    logger.addHandler(caplog.handler)
    try:
        yield caplog
    finally:
        logger.removeHandler(caplog.handler)


def _messages(caplog: pytest.LogCaptureFixture) -> list[str]:
    return [record.getMessage() for record in caplog.records]


@pytest.mark.asyncio
async def test_startup_hook_reclaims_and_logs(
    wing_logs: pytest.LogCaptureFixture,
) -> None:
    """启动钩子：先 ``get_database()``（迁移跑完）→ 回收 → 一行 INFO 报清账。"""
    from wing.gateway.app import _reclaim_db_free_pages

    path = database_path()
    _bloated_database(path)

    await _reclaim_db_free_pages()

    assert path.stat().st_size < 1024 * 1024
    assert get_database().ready
    reclaimed = [m for m in _messages(wing_logs) if m.startswith("wing.db reclaimed ")]
    assert len(reclaimed) == 1, _messages(wing_logs)
    assert "MB of free pages" in reclaimed[0]


@pytest.mark.asyncio
async def test_startup_hook_is_silent_when_nothing_to_reclaim(
    wing_logs: pytest.LogCaptureFixture,
) -> None:
    """干净的库：门限不过 → 一行日志都不留（每次启动只多两条 PRAGMA）。"""
    from wing.gateway.app import _reclaim_db_free_pages

    await _reclaim_db_free_pages()

    assert not [m for m in _messages(wing_logs) if "wing.db" in m], _messages(wing_logs)


@pytest.mark.asyncio
async def test_startup_hook_logs_a_failed_reclaim_as_a_warning(
    monkeypatch: pytest.MonkeyPatch, wing_logs: pytest.LogCaptureFixture
) -> None:
    """回收失败（写锁被别人攥着之类）→ 一行 WARNING，钩子本身不抛。"""
    from wing.gateway import app as app_module

    monkeypatch.setattr(
        app_module,
        "reclaim_free_pages",
        lambda _path: ReclaimResult(
            skipped=False, error="OperationalError: database is locked"
        ),
    )

    await app_module._reclaim_db_free_pages()

    warnings = [m for m in _messages(wing_logs) if m.startswith("wing.db free-page")]
    assert len(warnings) == 1, _messages(wing_logs)
    assert "database is locked" in warnings[0]
