"""空闲页回收场景：启动前就躺着一堆空洞的 ``wing.db``，网关起来后它自己缩回去。

覆盖的断言点：

- ``test_startup_reclaims_free_pages``：网关**启动前**把 ``core/wing.db`` 摆成
  「40 MiB 建表 → DROP TABLE」（页全挂在 freelist 上、``user_version`` 还是 0，与
  schema v6 删掉 ``cache_segment`` 之后的样子同形，``pre_start`` 钩子摆现场）——
  真网关起来之后：主文件 < 4 MiB（回收真的落到盘上，不是只有页数归位）、
  ``user_version`` 已被迁移到 7（迁移跑完才回收）、``audit_tool_call`` 表在、
  ``PRAGMA freelist_count`` 归零、``/metrics`` 的 ``wing_db_free_bytes`` 报 0
  （与 ``wing_db_size_bytes`` 并排看：这块「看不见的空洞」以后一直可见）。

为什么读库不经 HTTP：空闲页是**落盘事实**，表结构 / 页账就是这个特性的对外形状——
直接读同一个库文件才是在断言真实结果（``wing_db_free_bytes`` 那条走公开 /metrics）。
"""

from __future__ import annotations

import sqlite3

import pytest
from _metrics_helpers import scrape_metrics as _scrape

from wing_probe import Probe, ProbeEnv, read_only_connect

#: 播种的空洞大小：40 个 1 MB 的行，删掉整表后页全挂回 freelist（> 32 MiB 门限）。
_BLOAT_ROWS = 40
_ROW_BYTES = 1_000_000


def _seed_bloated_database(env: ProbeEnv) -> None:
    """把 ``core/wing.db`` 摆成「刚被 DROP 掉一张大表」的样子（子进程 spawn 之前）。"""
    path = env.wing_home / "core" / "wing.db"
    path.parent.mkdir(parents=True, exist_ok=True)
    conn = sqlite3.connect(path, isolation_level=None)
    try:
        conn.execute("PRAGMA journal_mode=WAL")
        conn.execute("CREATE TABLE bloat (id INTEGER PRIMARY KEY, payload BLOB)")
        conn.executemany(
            "INSERT INTO bloat (payload) VALUES (?)",
            [(b"x" * _ROW_BYTES,)] * _BLOAT_ROWS,
        )
        conn.execute("DROP TABLE bloat")
    finally:
        conn.close()  # 最后一个连接关闭 → WAL 回填，主文件里躺着 40 MiB 空洞


@pytest.mark.probe_env(pre_start=[_seed_bloated_database])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_startup_reclaims_free_pages(probe: Probe) -> None:
    db_path = probe.env.wing_home / "core" / "wing.db"
    assert db_path.is_file()

    # ① 文件真的缩了：不 checkpoint 的话 WAL 模式下的 VACUUM 只让页数归位、文件不动。
    size = db_path.stat().st_size
    assert size < 4 * 1024 * 1024, f"启动期没有回收空闲页：wing.db 还有 {size} 字节"

    conn = read_only_connect(db_path)
    try:
        # ② 迁移跑完才回收：user_version 从 0（播种时的样子）升到 7，schema 齐全。
        assert conn.execute("PRAGMA user_version").fetchone()[0] >= 7
        tables = {
            row[0]
            for row in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")
        }
        assert "audit_tool_call" in tables, tables
        # ③ freelist 归零：空洞还给了文件系统。
        assert conn.execute("PRAGMA freelist_count").fetchone()[0] == 0
    finally:
        conn.close()

    # ④ /metrics 上「看不见的空洞」以后一直可见。
    scrape = await _scrape(probe.driver_required.http)
    assert scrape.value("wing_db_free_bytes") == 0
