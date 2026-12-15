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
的库：热缓存 0.2-0.7 s、冷读 8 s；读者不受影响）。运行期调它会冻住调用方，详见
``Database`` 模块头的「写是同步的」那段代价说明。代价还有一条：**另一个进程此刻若
需要在打开阶段写**（有 pending migration，或要把库转成 WAL），它的
``_OPEN_DEADLINE_S``（2 秒）预算可能被这段独占吃掉而永久降级——库已经是 WAL 且
schema 最新时，打开不需要写锁，不受影响。

**WAL 模式下 VACUUM 需要约一倍的额外磁盘**（实测 40 MB 的库：主文件 40 MB + WAL
40 MB，峰值 ≈ 2×）。磁盘满时 ``VACUUM`` 自己失败（``database or disk is full``），
落进 ``error``，下一次启动照旧会试（幂等，没有副作用）。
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
    """一份库文件的**逻辑**页账（PRAGMA 读出来的），不含 WAL 里还没回填的字节。"""

    page_count: int
    freelist_count: int
    page_size: int

    @property
    def file_bytes(self) -> int:
        """库文件的逻辑大小（``page_count × page_size``）。

        WAL 里还有没回填的页时，磁盘上的主文件可能比它大、也可能比它小——
        **落盘事实一律用 :func:`_disk_bytes` 量**，别拿这个属性当 ``ls -l`` 的读数。
        """
        return self.page_count * self.page_size

    @property
    def free_bytes(self) -> int:
        """挂在 freelist 上、还占着文件的字节数。"""
        return self.freelist_count * self.page_size


@dataclass(frozen=True)
class ReclaimResult:
    """一次回收尝试的结果。

    - ``skipped``：没进门限（含库不存在 / 打不开），**连写连接都没开**。
    - ``error`` 非 None：这一趟**没达到目的**——``VACUUM`` 自己失败（写锁被别的进程
      攥着、库损坏、磁盘满），或者页虽然归位了、主文件却没被截断（有读者持快照，
      WAL 回填不完）。``after`` 仍然反映 ``VACUUM`` 之后的逻辑页账。
    - 其余：页归还了文件系统，**并且**落盘的字节数已经缩回 ``after.file_bytes``。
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


def _disk_bytes(path: Path) -> int:
    """落盘事实：主文件 + ``-wal`` 的字节数（与 ``wing_db_size_bytes`` 同口径）。"""
    total = 0
    for candidate in (path, path.with_name(path.name + "-wal")):
        try:
            total += candidate.stat().st_size
        except OSError:
            pass
    return total


def footprint(path: Path) -> Footprint | None:
    """只读地问一份库文件的页账；文件不存在 / 打不开 / 不是库 → ``None``。

    不建文件、不迁移、不碰 ``get_database()`` 的单例。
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


def _truncate_wal(conn: sqlite3.Connection) -> int:
    """``PRAGMA wal_checkpoint(TRUNCATE)``，返回 ``busy``。

    WAL 模式下 ``VACUUM`` 把重写后的整份库先写进 WAL：**不回填、不截断，主文件一毫米
    都不缩**（进程里还开着 ``Database`` 的单例连接时就是这样——页已经归位、freelist
    归零，文件还是原尺寸）。TRUNCATE 把 WAL 回填进主文件并把它截断；启动期没有读者，
    这一步不该等。

    **有读者持快照时它不抛异常**：等满 ``busy_timeout`` 返回 ``busy = 1``，主文件仍是
    原尺寸。所以返回值必须读回来（调用方拿落盘字节核验），丢掉它就等于静默失败。
    非 WAL 库返回 0（没有 WAL 要回填，``VACUUM`` 已经就地重写过）。
    """
    row = conn.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()
    return int(row[0]) if row is not None and row[0] is not None else 0


def reclaim_free_pages(
    path: Path,
    *,
    min_free_bytes: int = FREE_PAGES_MIN_BYTES,
    min_free_ratio: float = FREE_PAGES_MIN_RATIO,
) -> ReclaimResult:
    """门限满足就 ``VACUUM`` 一次，把空闲页还给文件系统。

    门限不满足（含库不存在 / 打不开）→ ``skipped=True``，**连写连接都不开**（干净
    的库上每次启动只多两条 PRAGMA，微秒级）。

    成功与否按**落盘事实**判：收尾时量一次主文件 + ``-wal`` 的字节数，只有它缩回
    ``after.file_bytes`` 才算成。``VACUUM`` 失败（写锁被别的进程攥着、库损坏、磁盘
    满）落进 ``error``；有读者持快照导致 WAL 回填不完、主文件没被截断，同样落进
    ``error``（页已经归位、``freelist`` 归零，但文件还占着盘——下一次 checkpoint
    才会缩）。异常绝不外泄，调用方记一行 WARNING 即可。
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
            busy = _truncate_wal(conn)
        finally:
            conn.close()
    except sqlite3.Error as exc:
        return ReclaimResult(
            skipped=False,
            before=before,
            duration_s=time.monotonic() - started,
            error=f"{exc.__class__.__name__}: {exc}",
        )

    duration_s = time.monotonic() - started
    after = footprint(path)
    on_disk = _disk_bytes(path)
    if after is None:
        return ReclaimResult(
            skipped=False,
            before=before,
            duration_s=duration_s,
            error=f"wing.db is gone or unreadable after VACUUM ({path})",
        )
    if on_disk > after.file_bytes:
        return ReclaimResult(
            skipped=False,
            before=before,
            after=after,
            duration_s=duration_s,
            error=(
                f"pages were reclaimed but the file was not truncated: {on_disk} B on "
                f"disk vs {after.file_bytes} B logical "
                f"(wal_checkpoint(TRUNCATE) busy={busy})"
            ),
        )
    return ReclaimResult(
        skipped=False, before=before, after=after, duration_s=duration_s
    )
