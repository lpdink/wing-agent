"""wing/db/maintenance.py — 进程级 SQLite 的空闲页回收（``VACUUM``）。

``wing.db`` 是 ``auto_vacuum=0``：``DELETE`` / ``DROP TABLE`` 只把页挂回**本文件的**
freelist，文件一毫米都不缩。schema v6 的迁移里删掉了整张 ``cache_segment`` 表
（那几百 MB 的行），页从此永远留在盘上——``/metrics`` 的 ``wing_db_size_bytes``
一列平就是这么来的（文件只会长、不会缩，新行只是填进旧空洞）。

本模块只做一件事：**在没人写的那一刻**（网关 lifespan 启动、端口还没 bind）把已经
空掉的页还给文件系统。三条纪律与 ``wing.db`` 现有契约逐条对齐：

1. **不开库也能问**：:func:`footprint` 走 ``file:...?mode=ro`` 的只读 URI——不会把
   不存在的 ``wing.db`` 建出来，也不碰 :func:`wing.db.get_database` 的进程单例。
2. **失败绝不逃出去**：:func:`reclaim_free_pages` 只返回 :class:`ReclaimResult`
   （失败落在 ``error`` 字段）——另一个进程攥着写锁、库损坏、磁盘满，都只是一行
   日志，网关照常起。
3. **不持进程级锁**：``VACUUM`` 走自己的一条连接，``Database._lock`` 不被按住整个
   ``VACUUM`` 时长（否则进程内所有 DB 访问、包括事件循环上的审计写，都要跟着排队）。

**只能在启动期调**：``VACUUM`` 独占写锁，这段时间里别的写者要排队（本机实测 700 MB
的库 ≈ 1.9 s；读者不受影响）。运行期调它会冻住调用方，详见 ``Database`` 模块头的
「写是同步的」那段代价说明。
"""

from __future__ import annotations

import sqlite3
import time
from dataclasses import dataclass
from pathlib import Path

#: 值得跑一次 ``VACUUM`` 的最低门槛：空闲页 ≥ 32 MiB **且**占比 ≥ 25%。
#: 两条都要——只看字节数会在「大库里刚删了一张小表」时白重写整份文件（代价与库
#: 大小成线性）；只看占比会为了小库上的几百 KB 去抢一次独占写锁。
FREE_PAGES_MIN_BYTES = 32 * 1024 * 1024
FREE_PAGES_MIN_RATIO = 0.25

#: ``VACUUM`` 的等锁上限（与 ``Database`` 稳态同值）：启动期最多陪等 5 秒，拿不到
#: 就放弃——留给下一次启动（幂等，没有副作用）。
_BUSY_TIMEOUT_MS = 5000


@dataclass(frozen=True)
class Footprint:
    """一份库文件的页账：总页数 / 空闲页数 / 页大小。"""

    page_count: int
    freelist_count: int
    page_size: int

    @property
    def file_bytes(self) -> int:
        """库文件的逻辑大小（``page_count × page_size``）。"""
        return self.page_count * self.page_size

    @property
    def free_bytes(self) -> int:
        """挂在 freelist 上、还占着文件的字节数。"""
        return self.freelist_count * self.page_size


@dataclass(frozen=True)
class ReclaimResult:
    """一次回收尝试的结果。

    ``skipped``：没进门限（含库不存在 / 打不开），**连写连接都没开**。
    ``error`` 非 None：试过了但失败（结果里 ``after`` 为 None）——`best-effort`，
    调用方只记一行日志。
    """

    skipped: bool
    before: Footprint | None = None
    after: Footprint | None = None
    duration_s: float = 0.0
    error: str | None = None


def _read_only_uri(path: Path) -> str:
    """只读 URI：打不开就报错，绝不新建文件（普通路径会建一个空库）。"""
    return f"{Path(path).expanduser().resolve().as_uri()}?mode=ro"


def _pragma(conn: sqlite3.Connection, name: str) -> int:
    row = conn.execute(f"PRAGMA {name}").fetchone()
    return int(row[0]) if row is not None and row[0] is not None else 0


def footprint(path: Path) -> Footprint | None:
    """只读地问一份库文件的页账；文件不存在 / 打不开 / 不是库 → ``None``。

    不建文件、不迁移、不碰 ``get_database()`` 的单例：``/metrics`` 那条读路径同样
    受用（一次 scrape 不该把库打开）。
    """
    try:
        conn = sqlite3.connect(_read_only_uri(path), uri=True)
    except sqlite3.Error:
        return None
    try:
        return Footprint(
            page_count=_pragma(conn, "page_count"),
            freelist_count=_pragma(conn, "freelist_count"),
            page_size=_pragma(conn, "page_size"),
        )
    except sqlite3.Error:
        # 不是库（目录 / 垃圾字节）：``connect`` 是懒的，错要到第一条 PRAGMA 才出来。
        return None
    finally:
        conn.close()


def _worth_reclaiming(
    foot: Footprint, min_free_bytes: int, min_free_ratio: float
) -> bool:
    """两条门限都过才值得重写整份文件（空库 / 页大小读不到 → 不值）。"""
    if foot.page_count <= 0 or foot.page_size <= 0:
        return False
    if foot.free_bytes < min_free_bytes:
        return False
    return foot.free_bytes / foot.file_bytes >= min_free_ratio


def reclaim_free_pages(
    path: Path,
    *,
    min_free_bytes: int = FREE_PAGES_MIN_BYTES,
    min_free_ratio: float = FREE_PAGES_MIN_RATIO,
) -> ReclaimResult:
    """门限满足就 ``VACUUM`` 一次，把空闲页还给文件系统。

    门限不满足（含库不存在 / 打不开）→ ``skipped=True``，**连写连接都不开**（干净
    的库上每次启动只多两条 PRAGMA，微秒级）。

    失败不抛：``sqlite3.Error``（写锁被另一个进程攥着、库损坏、磁盘满）落进
    ``error`` 字段，调用方记一行 WARNING 即可。幂等——这次没回收成，下一次启动再来。
    """
    before = footprint(path)
    if before is None or not _worth_reclaiming(before, min_free_bytes, min_free_ratio):
        return ReclaimResult(skipped=True, before=before)

    started = time.monotonic()
    try:
        conn = sqlite3.connect(Path(path).expanduser(), isolation_level=None)
        try:
            conn.execute(f"PRAGMA busy_timeout={_BUSY_TIMEOUT_MS}")
            conn.execute("VACUUM")
            # WAL 模式下 VACUUM 把重写后的整份库先写进 WAL：**不 checkpoint，主文件
            # 一毫米都不缩**（进程里还开着 Database 的单例连接时就是这样——页已经
            # 归位、freelist 归零，文件还是原尺寸，直到某次 checkpoint 才截断）。
            # TRUNCATE 把 WAL 回填并截断主文件；启动期没有读者，这一步不该等。
            conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        finally:
            conn.close()
    except sqlite3.Error as exc:
        return ReclaimResult(
            skipped=False,
            before=before,
            duration_s=time.monotonic() - started,
            error=f"{exc.__class__.__name__}: {exc}",
        )
    return ReclaimResult(
        skipped=False,
        before=before,
        after=footprint(path),
        duration_s=time.monotonic() - started,
    )
