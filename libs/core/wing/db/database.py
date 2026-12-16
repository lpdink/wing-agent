"""wing/db/database.py — 进程级 SQLite 门面（连接 + pragma + 迁移 + 降级）。

不属于 ``wing/store/``：那里是**会话**持久状态的唯一所有者（file / memory 后端）；
这里是进程级的旁路库（审计行、唤醒触发器、缓存账本），与会话文件互不读写。

**降级是一等公民**：打开 / 迁移失败只留一行 ERROR 日志，此后本对象的所有写入静默
失败（返回 ``False``）、查询返回空列表，异常绝不逃出——审计与唤醒都不能把 agent
带崩，DB 打不开时网关必须照常工作。

**并发首开不是降级理由**：把库转成 WAL 需要排他访问、迁移事务也可能被赢家挡住，
多个进程同一刻首次打开同一个新库时输家会拿到 ``database is locked``。那是良性竞态
（赢家毫秒级就迁移完），整段打开因此对锁类错误重试到总时限（``_OPEN_DEADLINE_S``）。
打开期（转 WAL + 迁移）的 ``busy_timeout`` 故意设得很短——否则一次竞态会在事件循环
线程上冻满 5 秒；迁移成功后设回稳态值。

连接归属：**进程级单连接，跨线程共享**（``check_same_thread=False``）。使用方不属于
同一个线程：审计行在事件循环线程上写，缓存账本在 ``asyncio.to_thread`` 的工作线程里
读写。所有入口因此都在一把可重入锁内（``_lock``）——单条语句天然原子，
``last_insert_rowid()`` 这类「写入 + 读回」必须走 :meth:`Database.insert`，多条语句的
原子性走 :meth:`Database.transaction`。

代价要记住：写是**同步**的，持锁期间别的线程（包括事件循环线程上的审计写入）会等。
单条语句微秒级；事务块的时长由调用方负责（账本一次记录是一小串读写 + 一次提交），
所以调用方只在必要处开事务，且不在事务里做慢操作。

**门面内建的秒级持锁入口**只有 :meth:`Database.reclaim_free_pages` 里的 ``VACUUM``
（量级见 ``RECLAIM_MIN_FREE_*``）：它跨阈值才发生，由调用方排在没人抢库的时刻（网关
是每天一轮、启动 15 s 后的后台 job），撞上就等于一次与活数据量同阶的停顿（几十 MiB
≈ 1 s，几百 MB 数秒）——这是「几百 MiB 空页换每日最多一次停顿」的知情取舍，不是意外。

写入一律同步 + 自动提交（``isolation_level=None``），单条 INSERT 微秒级：门面不内置
写队列，多条语句的批处理与原子性都由调用方经 :meth:`Database.transaction` 表达。
"""

from __future__ import annotations

import sqlite3
import threading
import time
from collections.abc import Generator, Iterable, Sequence
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from wing.common.logger import log
from wing.db.migrations import MIGRATIONS, SCHEMA_VERSION
from wing.telemetry.errors import record_error

#: 打开重试的退避（基数 / 上限）与整个打开的总时限。只在**锁类**错误上重试，
#: 预算按时间算——到点即降级（它跑在事件循环线程上）。
_OPEN_RETRY_DELAY_S = 0.05
_OPEN_RETRY_DELAY_MAX_S = 0.2
_OPEN_DEADLINE_S = 2.0

#: 打开期（转 WAL + 迁移）的等锁上限；稳态值是 5000（见下）。
_OPEN_BUSY_TIMEOUT_MS = 200

#: 稳态写等锁上限（契约值：5000）。
_BUSY_TIMEOUT_MS = 5000

#: 诊断 / best-effort 数据（缓存账本、用量统计）的等锁上限：远短于稳态值。
#: 那些读写都是旁路观测——另一个进程攥着写锁时宁可放弃这一笔，也不要把本进程的
#: 门面锁按住秒级（进程内所有 DB 访问都会一起排队）。
DIAGNOSTIC_BUSY_TIMEOUT_MS = 250

#: 空间回收（``Database.reclaim_free_pages``）的两个阈值——约束的是**可回收量**而不是停顿时长：占比 25%
#: （否则文件 ≤ 1.33× 数据大小）、字节 64 MiB；常态下都不命中，巡检只是三条只读 PRAGMA。代价不由阈值收敛：
#: VACUUM 整库重写（耗时随活数据量线性、持 ``_lock``、需同量临时空间；磁盘满即失败，一行 WARNING，不降级）。
RECLAIM_MIN_FREE_RATIO = 0.25
RECLAIM_MIN_FREE_BYTES = 64 << 20


class SchemaVersionTooNew(RuntimeError):
    """磁盘上的 ``user_version`` 高于本代码认识的版本——不猜、不降级写。"""


@dataclass(frozen=True, slots=True)
class FreePageReport:
    """``wing.db`` 的页账快照（三条只读 PRAGMA 的产物）。"""

    page_count: int
    page_size: int
    freelist_count: int

    @property
    def free_bytes(self) -> int:
        """freelist 上的字节数——可回收量的上界。"""
        return self.freelist_count * self.page_size

    @property
    def free_ratio(self) -> float:
        """freelist 占总页的比例（空库 = 0.0）。"""
        return self.freelist_count / self.page_count if self.page_count else 0.0

    @property
    def live_bytes(self) -> int:
        """逻辑页大小——主库文件**应当**有的尺寸（``stat`` 比它大的部分是没截掉的尾巴）。"""
        return self.page_count * self.page_size


@dataclass(frozen=True, slots=True)
class ReclaimResult:
    """一次回收的前后对账。

    ``bytes_before`` / ``bytes_after`` 是**文件字节**（``stat`` 的真实尺寸）——用户
    看到的、也是「到底还了多少给文件系统」的那个数，而不是库自报的逻辑页账。
    ``freelist_pages_after`` 是回收后复检的页数：复检本身失败时为 ``None``（回收已经
    发生，不回滚，也不算失败）。
    """

    bytes_before: int
    bytes_after: int
    freelist_pages_before: int
    freelist_pages_after: int | None
    duration_seconds: float


class Transaction:
    """一次事务的句柄（:meth:`Database.transaction` 的产物）。

    ``live``：进入最外层块时事务已开启（``False`` = 库降级 / 开不了事务，块内不必再发语句）。
    SQLite 自行回滚后 ``live`` 仍为 ``True``，后续语句由 :meth:`Database.transaction` 的约定拒绝。
    ``committed``：块退出后为 ``True`` 才算落库——块内任一条语句失败、或 ``COMMIT``
    本身失败都会回滚。嵌套块拿到的是同一个句柄，提交结果因此只由最外层决定。
    """

    __slots__ = ("live", "committed")

    def __init__(self, *, live: bool) -> None:
        self.live = live
        self.committed = False


def _user_version(conn: sqlite3.Connection) -> int:
    return int(conn.execute("PRAGMA user_version").fetchone()[0])


def _is_lock_error(exc: BaseException) -> bool:
    """是否锁类错误（SQLITE_BUSY / SQLITE_LOCKED 都被 sqlite3 报成 OperationalError）。"""
    if not isinstance(exc, sqlite3.OperationalError):
        return False
    message = str(exc).lower()
    return "locked" in message or "busy" in message


def split_statements(script: str) -> list[str]:
    """把多语句 SQL 脚本切成单条语句（迁移要逐条 ``execute`` 才能在事务里跑）。

    ``executescript`` 不能用：它在自动提交模式下逐条落盘，做不到「全有或全无」；
    事务必须由调用方显式 ``BEGIN`` / ``COMMIT``。切分按 SQLite 自己的判定
    （``sqlite3.complete_statement``）——注释、字符串字面量、分号都被它正确跳过。
    """
    statements: list[str] = []
    buffer = ""
    for line in script.splitlines(keepends=True):
        buffer += line
        if sqlite3.complete_statement(buffer):
            statements.append(buffer)
            buffer = ""
    if buffer.strip():
        statements.append(buffer)  # 不完整语句：原样交给 SQLite 报错
    return statements


def _read_page_report(conn: sqlite3.Connection) -> FreePageReport:
    """三条只读 PRAGMA（页数 / 页大小 / freelist 页数）——不写、不开事务。"""
    page_count = int(conn.execute("PRAGMA page_count").fetchone()[0])
    page_size = int(conn.execute("PRAGMA page_size").fetchone()[0])
    freelist_count = int(conn.execute("PRAGMA freelist_count").fetchone()[0])
    return FreePageReport(
        page_count=page_count,
        page_size=page_size,
        freelist_count=freelist_count,
    )


def _worth_reclaiming(
    report: FreePageReport, *, min_ratio: float, min_bytes: int
) -> bool:
    """两条阈值同时满足才值得动一次 VACUUM（见 ``RECLAIM_MIN_FREE_*``）。"""
    return report.free_ratio >= min_ratio and report.free_bytes >= min_bytes


def _error_kind(exc: BaseException, *, fallback: str) -> str:
    """锁类错误一律记 ``busy``（远短于稳态超时、不是故障），其余用调用方给的 kind。"""
    return "busy" if _is_lock_error(exc) else fallback


class Database:
    """进程级 SQLite 门面。构造即尝试打开；失败则永久降级（``ready=False``）。"""

    def __init__(self, path: str | Path) -> None:
        self._path = Path(path)
        self._conn: sqlite3.Connection | None = None
        self._ready = False
        self._warned_write_error = False
        # 跨线程共享单连接（见模块文档）：所有入口都在这把可重入锁内。可重入是必须的
        # ——`transaction()` 持锁跑完整个 with 块，块内的 execute / query 还要再进来。
        self._lock = threading.RLock()
        self._txn: Transaction | None = None
        self._txn_failed = False
        self._open()

    # ── 状态 ─────────────────────────────────────

    @property
    def ready(self) -> bool:
        """打开成功且迁移成功。``False`` 之后的一切读写都是 no-op。"""
        return self._ready

    @property
    def path(self) -> Path:
        return self._path

    # ── 打开 + 迁移 ───────────────────────────────

    def _open(self) -> None:
        """建目录 → 连接 → pragma → 迁移。锁类错误重试到时限，其余立即降级。

        预算按**时间**算（``_OPEN_DEADLINE_S``），不按次数：迁移期的写锁冲突是立即
        失败（内层读快照让升级直接 BUSY，不走 busy handler），按次数算的预算会被
        这种「几乎不耗时」的尝试迅速烧穿。总时长上界必须存在——这个调用点在事件
        循环线程上（懒打开发生在 ``EventBus.emit`` 里）。
        """
        deadline = time.monotonic() + _OPEN_DEADLINE_S
        attempt = 0
        while True:
            attempt += 1
            try:
                self._open_once()
            except SchemaVersionTooNew as exc:
                self._degrade(exc)
                return
            except Exception as exc:
                self._release_connection()
                remaining = deadline - time.monotonic()
                if not _is_lock_error(exc) or remaining <= 0:
                    self._degrade(exc)
                    return
                backoff = min(_OPEN_RETRY_DELAY_S * attempt, _OPEN_RETRY_DELAY_MAX_S)
                time.sleep(min(backoff, remaining))
            else:
                # 成功路径放在 else 里：try 块之后不得有「顺路也能走到」的语句——
                # 失败分支睡完就该回到下一轮，绝不能落到成功。
                self._ready = True
                return

    def _open_once(self) -> None:
        self._path.parent.mkdir(parents=True, exist_ok=True)
        conn = sqlite3.connect(
            self._path, isolation_level=None, check_same_thread=False
        )
        conn.row_factory = sqlite3.Row
        self._conn = conn
        # 打开期（转 WAL + 迁移）的等锁上限故意很短：冲突交给外层重试，稳态的
        # 写等锁在成功后设回 5s。否则一次良性竞态会在事件循环线程上冻满 5 秒。
        conn.execute(f"PRAGMA busy_timeout={_OPEN_BUSY_TIMEOUT_MS}")
        conn.execute("PRAGMA journal_mode=WAL")
        conn.execute("PRAGMA synchronous=NORMAL")
        self._migrate(conn)
        conn.execute(f"PRAGMA busy_timeout={_BUSY_TIMEOUT_MS}")

    def _migrate(self, conn: sqlite3.Connection) -> None:
        """按 ``MIGRATIONS`` 升级到 ``SCHEMA_VERSION``（已是最新则 no-op）。

        每条迁移连同 ``PRAGMA user_version`` 在同一事务里：半截 schema 会让下一次
        启动重跑同一迁移并再次失败（永久降级），所以失败必须整体回滚。
        """
        current = _user_version(conn)
        if current > SCHEMA_VERSION:
            raise SchemaVersionTooNew(
                f"user_version={current} > known {SCHEMA_VERSION}"
                "（库由更新版本的代码写过；本进程不写不迁）"
            )
        for version, script in MIGRATIONS:
            if version <= current:
                continue
            conn.execute("BEGIN")
            try:
                # 版本判定必须在事务内重读：并发首开时另一进程可能刚迁完并提交，此刻快照仍是旧的——照旧跑 DDL
                # 会撞 "table … already exists"（一次就把库判死）。重读还要复核「版本过新」：外层那次读也可能
                # 是过期快照（更新的代码刚迁完 v2），放过去就等于用旧 schema 写。
                observed = _user_version(conn)
                if observed > SCHEMA_VERSION:
                    raise SchemaVersionTooNew(
                        f"user_version={observed} > known {SCHEMA_VERSION}"
                    )
                if observed >= version:
                    conn.execute("COMMIT")
                    continue
                for statement in split_statements(script):
                    conn.execute(statement)
                conn.execute(f"PRAGMA user_version = {version}")
                conn.execute("COMMIT")
            except Exception:
                if conn.in_transaction:
                    conn.execute("ROLLBACK")
                raise

    def _degrade(self, exc: BaseException) -> None:
        """关掉连接并留一行 ERROR；之后不再有任何日志。"""
        self._release_connection()
        record_error("db", "degraded")
        log.error(f"wing.db disabled at {self._path}: {exc!r}")

    def _release_connection(self) -> None:
        self._ready = False
        conn, self._conn = self._conn, None
        if conn is not None:
            try:
                conn.close()
            except Exception:
                pass

    # ── 读 / 写 ───────────────────────────────────

    def _statement_connection(self) -> sqlite3.Connection | None:
        """调用方持有 ``_lock``。SQLite 自行回滚后，拒绝块内剩余语句，避免自动提交。"""
        conn = self._conn
        if not self._ready or conn is None:
            return None
        if self._txn is not None and not conn.in_transaction:
            self._txn_failed = True
            return None
        return conn

    def execute(
        self,
        sql: str,
        params: Sequence[Any] = (),
        *,
        busy_timeout_ms: int | None = None,
    ) -> bool:
        """执行一条写语句。返回是否真正落库；任何异常都被吞掉（返回 ``False``）。

        ``busy_timeout_ms`` 的语义与 :meth:`query` 完全一致：只对本次执行收紧等锁
        上限，退出前恢复稳态值（别的线程看不到临时值）；**事务内一律忽略**（块的
        收紧值归 :meth:`transaction` 管）。best-effort 的调用点用它：另一个进程攥着
        写锁时宁可丢这一笔，也不要让本进程的其它 DB 访问跟着排队。
        """
        with self._lock:
            conn = self._statement_connection()
            if conn is None:
                return False
            try:
                narrowed = self._narrow_busy_timeout(conn, busy_timeout_ms)
            except Exception as exc:
                self._fail(exc)
                return False
            try:
                conn.execute(sql, params)
            except Exception as exc:
                self._fail(exc)
                return False
            finally:
                self._restore_busy_timeout(conn, narrowed)
            return True

    def executemany(self, sql: str, rows: Iterable[Sequence[Any]]) -> bool:
        """执行一条写语句（多组参数）；返回是否真正执行；异常同样被吞掉。

        没有 ``busy_timeout_ms``：多条语句的等锁上限归 :meth:`transaction` 管
        （想收紧就包一层事务）。

        ``rows`` 由 SQLite 在执行期间迭代。若生成器或参数适配器会调用本数据库，须在
        批量调用前完成这些操作。迭代或适配时重入并触发回滚可能让余下行自动提交。
        """
        with self._lock:
            conn = self._statement_connection()
            if conn is None:
                return False
            try:
                conn.executemany(sql, rows)
            except Exception as exc:
                self._fail(exc)
                return False
            return True

    def insert(self, sql: str, params: Sequence[Any] = ()) -> int | None:
        """执行一条 INSERT 并返回新行的 rowid；失败 / 降级返回 ``None``。

        「插入 + 取回 rowid」必须在同一把锁内完成：连接跨线程共享，两条语句之间
        挤进别的线程的 INSERT 就会把 id 抄成别人的（``last_insert_rowid`` 是连接级
        状态，不是语句级）。
        """
        with self._lock:
            conn = self._statement_connection()
            if conn is None:
                return None
            try:
                cursor = conn.execute(sql, params)
            except Exception as exc:
                self._fail(exc)
                return None
            if cursor.lastrowid is None:
                return None
            return int(cursor.lastrowid)

    def query(
        self,
        sql: str,
        params: Sequence[Any] = (),
        *,
        busy_timeout_ms: int | None = None,
    ) -> list[sqlite3.Row]:
        """执行查询。降级 / 出错一律返回空列表（不抛、不刷日志）。

        ``busy_timeout_ms`` 给定时本次等锁的上限收紧（诊断类读路径用
        ``DIAGNOSTIC_BUSY_TIMEOUT_MS``），退出前恢复稳态值，因此别的线程看不到这个
        临时值。**事务内一律忽略**：块的收紧值归 :meth:`transaction` 管，再改一次会把
        它抹掉（嵌套读原样沿用外层设置）。

        **在事务里失败会连累整笔事务**：空结果与「读失败」看起来一样，而事务块拿读
        结果决定写什么——写失败会回滚，读失败却照写就会落下一份错的、而且是"自洽"
        的数据（比如把「读不到历史」记成 `cold`）。所以读失败同样让事务不可提交。
        """
        with self._lock:
            conn = self._statement_connection()
            if conn is None:
                return []
            try:
                narrowed = self._narrow_busy_timeout(conn, busy_timeout_ms)
            except Exception as exc:
                self._report_failure(exc)
                return []
            try:
                return conn.execute(sql, params).fetchall()
            except Exception as exc:
                self._fail(exc)
                return []
            finally:
                self._restore_busy_timeout(conn, narrowed)

    @contextmanager
    def transaction(
        self, *, busy_timeout_ms: int | None = None
    ) -> Generator[Transaction, None, None]:
        """把 with 块里的一切放进一个 ``BEGIN IMMEDIATE`` 事务（全有或全无）。

        yield 的是事务句柄：``live=False`` 表示库不可用、或 ``BEGIN IMMEDIATE`` 没能
        开起来（库本身可能健康）。**块内必须先看 ``live`` 再发语句**：库降级时语句是
        no-op，但「开不了事务」时连接照常可用——语句会退化成逐条自动提交，正是事务想
        避免的（`BEGIN` 失败后等锁上限也已恢复稳态值）。块退出后读 ``committed`` 才
        知道它**真的提交了**（块内任何一次写失败都会回滚，提交本身也可能失败）。只把
        语句的返回值当结论会漏掉这两种回滚。

        SQLite 自行回滚整笔事务后，块内后续调用 ``execute``、``executemany``、
        ``insert`` 或 ``query`` 会直接返回各自的失败值，直到最外层块退出。
        块内抛异常 → 回滚并把异常原样抛出（由调用方决定怎么兜）。

        事务期间持锁：同一进程内的其他线程会等到提交/回滚，这正是「读—改—写」需要
        的临界区（跨进程则由 SQLite 的写锁负责）。嵌套调用**并入外层事务**（拿到的
        是同一个句柄）——SQLite 没有嵌套事务，而分层（编排 → 存储）会让两端自然地
        各要一个原子块。

        ``busy_timeout_ms`` 只给本事务一个更短的等锁上限（默认用连接的 5000）：另一个
        进程攥着写锁时，`BEGIN IMMEDIATE` 会**持着本进程的锁**陪等——进程内所有 DB
        访问（包括本该被 WAL 放行的读）一起排队。best-effort 的写入（如缓存账本）因此
        宁可快点放弃，也不要把自己人的读路径拖成秒级。
        """
        with self._lock:
            conn = self._conn
            if not self._ready or conn is None:
                yield Transaction(live=False)
                return
            open_txn = self._txn
            if open_txn is not None:
                yield open_txn  # 并入外层事务（SQLite 没有嵌套 BEGIN）
                return
            try:
                narrowed = self._narrow_busy_timeout(conn, busy_timeout_ms)
            except Exception as exc:
                self._report_failure(exc)
                yield Transaction(live=False)
                return
            try:
                conn.execute("BEGIN IMMEDIATE")
            except Exception as exc:
                self._report_failure(exc)
                self._restore_busy_timeout(conn, narrowed)
                yield Transaction(live=False)
                return
            handle = Transaction(live=True)
            self._txn = handle
            self._txn_failed = False
            try:
                yield handle
            except BaseException:
                self._txn = None
                self._rollback()
                self._restore_busy_timeout(conn, busy_timeout_ms)
                raise
            else:
                self._txn = None
                if self._txn_failed:
                    self._rollback()
                    self._restore_busy_timeout(conn, busy_timeout_ms)
                    return
                try:
                    conn.execute("COMMIT")
                except Exception as exc:
                    self._rollback()
                    self._report_failure(exc)
                    self._restore_busy_timeout(conn, busy_timeout_ms)
                    return
                self._restore_busy_timeout(conn, busy_timeout_ms)
                handle.committed = True

    def close(self) -> None:
        """关闭连接（幂等；降级过的对象是 no-op）。"""
        with self._lock:
            self._release_connection()

    # ── 空间回收 ─────────────────────────────────

    def free_page_report(self) -> FreePageReport | None:
        """当前页账（三条只读 PRAGMA）；库已降级 / 读失败返回 ``None``。

        只读不写，成本 µs 级——回收门控的判据，也是「现在有多少空页」的观测口。
        """
        with self._lock:
            conn = self._conn
            if not self._ready or conn is None:
                return None
            try:
                return _read_page_report(conn)
            except Exception as exc:
                self._reclaim_failed(exc)
                return None

    def reclaim_free_pages(
        self,
        *,
        min_ratio: float = RECLAIM_MIN_FREE_RATIO,
        min_bytes: int = RECLAIM_MIN_FREE_BYTES,
    ) -> ReclaimResult | None:
        """阈值门控的空间回收：命中就 ``VACUUM``，否则什么都不做（返回 ``None``）。

        为什么需要它：这个库是 ``auto_vacuum=NONE``——``DELETE`` / ``DROP TABLE`` 之后
        SQLite 只把页挂回 freelist（``freelist_count`` 涨、文件一个字节不还）。v6 迁移
        删掉旧缓存账本表时文件就此停在 700 MB / 93% 空页上。门控是「freelist 占比
        ≥ ``min_ratio`` **且** 可回收 ≥ ``min_bytes``」：常态下这个调用只是一次只读
        探测，不会无缘无故把库重写一遍。

        另一条不算 VACUUM 的门控：``stat`` 比逻辑页大出 ≥ ``min_bytes``（上一次回收的
        VACUUM 成功了、但把文件截短的那次 checkpoint 撞上活跃读者）——那时只剩一次
        ``wal_checkpoint(TRUNCATE)`` 可做，不必再重写一遍库。

        四条边界：

          - **全程在 ``_lock`` 内**：连接跨线程共享，VACUUM 那几秒里门面里的其他访问
            全部排队——事件循环线程上的审计写入会直接把循环卡住同等时长；
            ``asyncio.to_thread`` 里的缓存账本 / 目录回填写入也一样在等锁，并因此占住
            默认执行器的线程（量大时连带拖住同池里的会话文件 I/O 与用量查询）。停顿
            上界是 ``O(活数据量)``（见 ``RECLAIM_MIN_FREE_*``），由调用方决定什么时候
            付（网关是每天一轮、启动 15 s 后的后台 job）；
          - **``busy_timeout`` 临时收到 ``DIAGNOSTIC_BUSY_TIMEOUT_MS``**：另一个连接
            （第二个网关实例 / 只读诊断工具）攥着锁时宁可这一轮放弃，也不要按住门面锁
            5 秒；下一轮巡检会再来；
          - **截短被挡住不算成功**：``wal_checkpoint(TRUNCATE)`` 遇到活跃读者只会返回
            ``busy=1``（不抛异常）。那时 freelist 已归零、文件却没缩，所以这里留一行
            WARNING 并返回 ``None``——门控的尾巴条件会在下一轮把它接上；
          - **失败只一行 WARNING，绝不 ``_degrade()``**：回收是旁路维护，磁盘满 / 撞锁
            都不该影响库的可用性。

        WAL 模式下 ``VACUUM`` 只重排**逻辑**页：主库文件的截短要等 WAL 重置（下一次
        checkpoint 或进程退出），所以紧接着做一次 ``wal_checkpoint(TRUNCATE)``——不然
        文件尺寸要等到进程退出才变。

        事务块内调用直接返回 ``None``：SQLite 不允许在事务里 VACUUM，那不是故障。

        Returns:
            真的把字节还给了文件系统才返回前后对账；未命中门控 / 库已降级 / 截短被挡 /
            回收失败一律 ``None``。
        """
        with self._lock:
            conn = self._conn
            if not self._ready or conn is None:
                return None
            if self._txn is not None:
                return None
            before = self.free_page_report()
            if before is None:
                return None
            try:
                return self._reclaim_locked(
                    conn, before, min_ratio=min_ratio, min_bytes=min_bytes
                )
            except Exception as exc:
                self._reclaim_failed(exc)
                return None

    # ── 内部 ─────────────────────────────────────

    def _reclaim_locked(
        self,
        conn: sqlite3.Connection,
        before: FreePageReport,
        *,
        min_ratio: float,
        min_bytes: int,
    ) -> ReclaimResult | None:
        """:meth:`reclaim_free_pages` 的持锁体——异常由调用方统一兜成一行 WARNING。"""
        bytes_before = self._file_bytes(before)
        # 文件比逻辑页大出来的那一截：上一次的截短没做成（checkpoint 撞上活跃读者）
        # 留下的尾巴。它同样是可回收的空间，而且不需要再 VACUUM 一次。
        tail = bytes_before - before.live_bytes
        vacuum = _worth_reclaiming(before, min_ratio=min_ratio, min_bytes=min_bytes)
        if not vacuum and tail < min_bytes:
            return None
        started = time.perf_counter()
        narrowed = self._narrow_busy_timeout(conn, DIAGNOSTIC_BUSY_TIMEOUT_MS)
        try:
            if vacuum:
                conn.execute("VACUUM")
            # WAL 模式下 VACUUM 不截短主库文件（要等 WAL 重置）——TRUNCATE 让文件当场
            # 缩回数据大小，而不是等到进程退出（见上面 docstring）。
            busy, wal_frames, checkpointed = self._truncate_wal(conn)
        finally:
            self._restore_busy_timeout(conn, narrowed)
        if busy:
            record_error("db", "busy")
            log.warning(
                f"wing.db truncate deferred at {self._path}: wal_checkpoint busy"
                f"（WAL 里 {wal_frames} 帧、已回落 {checkpointed} 帧，有活跃读者；"
                f"文件停在 {bytes_before} bytes，下一轮巡检再来）"
            )
            return None
        duration = time.perf_counter() - started
        # 复检只影响对账数字——回收已经发生，这里失败不该把整次回收说成「skipped」。
        try:
            after: FreePageReport | None = _read_page_report(conn)
        except Exception as exc:
            log.warning(
                f"wing.db reclaimed, but the page report is unreadable at"
                f" {self._path}: {exc!r}"
            )
            after = None
        result = ReclaimResult(
            bytes_before=bytes_before,
            bytes_after=self._file_bytes(after or before),
            freelist_pages_before=before.freelist_count,
            freelist_pages_after=None if after is None else after.freelist_count,
            duration_seconds=duration,
        )
        log.info(
            f"wing.db reclaimed: {result.bytes_before} → {result.bytes_after} bytes"
            f" (freelist {result.freelist_pages_before} →"
            f" {result.freelist_pages_after} pages, {duration:.1f}s)"
        )
        return result

    def _truncate_wal(self, conn: sqlite3.Connection) -> tuple[int, int, int]:
        """``PRAGMA wal_checkpoint(TRUNCATE)`` → ``(busy, WAL 总帧数, 已回落帧数)``。

        **它不抛异常**：另一个连接持读快照（或攥着写锁）时返回 ``busy=1``——WAL 没被
        截断、主库文件不会缩。丢掉这个返回值就会在文件一个字节没变的情况下报「已回收」。
        """
        row = conn.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()
        if row is None:
            return 0, 0, 0
        return int(row[0]), int(row[1]), int(row[2])

    def _file_bytes(self, report: FreePageReport) -> int:
        """库文件字节数；``stat`` 失败时退回页账（对账不该因为取尺寸失败而断）。"""
        try:
            return self._path.stat().st_size
        except OSError:
            return report.live_bytes

    def _reclaim_failed(self, exc: BaseException) -> None:
        """页账 / 回收失败：一行 WARNING + 错误计数，**不降级**（都是旁路维护）。"""
        record_error("db", _error_kind(exc, fallback="reclaim_failed"))
        log.warning(f"wing.db reclaim skipped at {self._path}: {exc!r}")

    def _fail(self, exc: BaseException) -> None:
        """一条语句失败：标记事务不可提交 + 首次留一条 WARNING。"""
        if self._txn is not None:
            self._txn_failed = True
        self._report_failure(exc)

    def _narrow_busy_timeout(
        self, conn: sqlite3.Connection, busy_timeout_ms: int | None
    ) -> int | None:
        """把本次的等锁上限收紧到 ``busy_timeout_ms``；返回需要恢复的值。

        **事务内一律返回 ``None``**（不动连接的设置）：块的收紧值归
        :meth:`transaction` 管，再改一次会把它抹掉。设置失败原样抛给调用方——读 / 写
        / 事务三条路径各有各的兜法（空结果 / ``False`` / 死句柄）。
        """
        narrowed = busy_timeout_ms if self._txn is None else None
        if narrowed is not None:
            conn.execute(f"PRAGMA busy_timeout={int(narrowed)}")
        return narrowed

    def _restore_busy_timeout(
        self, conn: sqlite3.Connection, override: int | None
    ) -> None:
        """把临时调短的 ``busy_timeout`` 恢复成稳态值（无覆盖则什么都不做）。"""
        if override is None:
            return
        try:
            conn.execute(f"PRAGMA busy_timeout={_BUSY_TIMEOUT_MS}")
        except Exception:
            pass

    def _rollback(self) -> None:
        self._txn_failed = True
        conn = self._conn
        if conn is None:
            return
        try:
            if conn.in_transaction:
                conn.execute("ROLLBACK")
        except Exception:
            pass

    def _report_failure(self, exc: BaseException) -> None:
        """逐次记录操作失败，日志只告警一次。"""
        record_error("db", _error_kind(exc, fallback="write_failed"))
        if self._warned_write_error:
            return
        self._warned_write_error = True
        log.warning(
            f"wing.db write failed at {self._path}（后续写入静默丢弃）: {exc!r}"
        )
