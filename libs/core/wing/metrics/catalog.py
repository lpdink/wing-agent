# wing/metrics/catalog.py — 会话目录（``session_catalog``）的写入与回填
"""``session_catalog`` 是磁盘会话元数据的**派生投影**：磁盘是事实源，本表可随时重建。

写法只有两种，且都是 ``INSERT OR IGNORE``：

- :func:`record_session_created`——显式创建或 fork 时写一次。``model_id`` 保存创建时的绑定。
- :func:`backfill_catalog`——网关启动后的后台补齐，只处理「磁盘上有、目录里没有」的
  会话（存量会话 + 运行期被拷进来的会话目录）。

回填优先使用元数据中的创建时间及初始配置（``created_source=create``）。旧会话依次
使用 ID 前缀（``id``）、日志首条记录（``log``）和最后互动时间（``meta``）。无可用
时间的记录留给以后回填。

创建时刻只是目录自己的溯源事实（``created_source`` / ``created_ts``）：它**不**投影成
任何产品度量（「建过多少会话」对用户没有意义）。

写失败绝不影响 agent：``wing.db`` 降级时写语句一律返回 ``False``、事务句柄拿到
``live=False``（写不了就什么都没发生），本层再兜一层 ``try/except``（与
``audit/recorder.py`` 同一条纪律）。
"""

from __future__ import annotations

from collections.abc import Iterable, Iterator
from dataclasses import dataclass
from datetime import datetime
from typing import Any

from wing.common.logger import log
from wing.common.utils import parse_session_id_time
from wing.db import DIAGNOSTIC_BUSY_TIMEOUT_MS, Database, get_database
from wing.store import UNREADABLE_HISTORY_ERRORS, SessionMetadata, SessionStore

_INSERT = """
INSERT OR IGNORE INTO session_catalog (
    session_id, created_at_ms, created_ts, created_source,
    parent_session_id, forked_from, workspace, template_name, model_id
) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
"""

_KNOWN_IDS = "SELECT session_id FROM session_catalog"


def _stamp(moment: datetime) -> tuple[int, str]:
    """与 ``audit/recorder.py`` 同一口径：``(epoch 毫秒, 本地 naive ISO)``。"""
    return int(moment.timestamp() * 1000), moment.isoformat()


def record_session_created(
    session_id: str,
    *,
    parent_session_id: str | None = None,
    forked_from: str | None = None,
    workspace: str | None = None,
    template_name: str | None = None,
    model_id: str | None = None,
    created_at: datetime | None = None,
    database: Database | None = None,
) -> None:
    """登记一个**新建**会话（``INSERT OR IGNORE``：同 id 的既有行不被覆盖）。

    显式创建与 fork 登记目录行，收养和恢复沿用已有记录。存量会话由
    :func:`backfill_catalog` 补齐。

    等锁上限收紧到诊断档：写点（创建 / fork）在事件循环线程上，
    另一个进程攥着写锁时宁可丢这一行，也不要把事件循环冻在稳态的 5 秒上。丢行不重试——它最迟在下一轮回填时
    按差集补上（连创建时刻都拿不到的那批会话补不了，见 :func:`_created_at`）。
    """
    ts_ms, ts = _stamp(created_at or datetime.now())
    db = database if database is not None else get_database()
    try:
        db.execute(
            _INSERT,
            (
                session_id,
                ts_ms,
                ts,
                "create",
                parent_session_id,
                forked_from,
                workspace,
                template_name,
                model_id,
            ),
            busy_timeout_ms=DIAGNOSTIC_BUSY_TIMEOUT_MS,
        )
    except Exception as exc:  # 兜底：统计失败不影响 agent
        log.error(f"session_catalog: failed to record {session_id!r}: {exc!r}")


@dataclass(frozen=True, slots=True)
class _Candidate:
    """磁盘上的一个候选会话（目录行的素材 + 它是不是 live 区里的）。"""

    session_id: str
    metadata: SessionMetadata
    live: bool = True


def backfill_catalog(
    stores: Iterable[SessionStore], *, database: Database | None = None
) -> int:
    """把「磁盘上有、目录里没有」的会话补进 ``session_catalog``。

    单个会话失败不影响其它（逐条兜住 + 一行 WARNING）；整批写在**一笔事务**里
    （一个 ``executemany``），因此存量会话再多也只等一次锁、提交一次。读与写都走
    诊断档的等锁上限（见 ``_known_ids`` / ``_write_batch``）。整体跑完留一条 INFO。

    Returns:
        本次补齐的行数（差集语义：重跑返回 0）。
    """
    db = database if database is not None else get_database()
    known = _known_ids(db)
    batch: list[tuple[Any, ...]] = []
    for store in stores:
        for candidate in _candidates(store, known):
            if candidate.session_id in known:
                continue
            # 先把整批参数解析完（读 metadata / 日志首条）再开事务：文件 I/O 不该占着
            # 进程级的库锁。
            try:
                params = _backfill_params(store, candidate)
            except Exception as exc:  # 一个坏会话不该中断整轮回填
                log.warning(
                    f"session_catalog: cannot backfill {candidate.session_id!r}: "
                    f"{exc!r}"
                )
                continue
            if params is None:
                continue
            known.add(candidate.session_id)
            batch.append(params)
    added = _write_batch(db, batch)
    if added:
        log.info(f"session_catalog: backfilled {added} session row(s)")
    return added


# ── 内部 ─────────────────────────────────────────


def _known_ids(db: Database) -> set[str]:
    """目录里已有哪些会话（等锁同样取诊断档：差集查询不该把进程锁按住 5 秒）。"""
    return {
        row[0]
        for row in db.query(_KNOWN_IDS, busy_timeout_ms=DIAGNOSTIC_BUSY_TIMEOUT_MS)
        if isinstance(row[0], str)
    }


def _write_batch(db: Database, batch: list[tuple[Any, ...]]) -> int:
    """整批插入（一笔事务）。提交不了就一行不算——下一轮回填再来。

    **块内先看 ``live``**：另一个进程攥着写锁时 ``BEGIN IMMEDIATE`` 会失败，连接照常
    可用——不看就退化成逐条自动提交（既没有原子性，又按稳态的 5 秒等锁）。

    等锁上限收紧到诊断档：回填整笔跑在 ``asyncio.to_thread`` 的工作线程里（不是事件
    循环），但 ``Database`` 是进程级单连接 + 一把锁——在锁里陪等的那几秒会把别的
    访问一起挡住，包括事件循环线程上的审计写入。单行违约束由 ``INSERT OR IGNORE``
    自己跳过（不会拖垮整批）；会失败的是「拿不到写锁 / 磁盘错」这类整批性的问题，
    那时逐条重试也没有意义。
    """
    if not batch:
        return 0
    with db.transaction(busy_timeout_ms=DIAGNOSTIC_BUSY_TIMEOUT_MS) as txn:
        if txn.live:
            db.executemany(_INSERT, batch)
    return len(batch) if txn.committed else 0


def _backfill_params(
    store: SessionStore, candidate: _Candidate
) -> tuple[Any, ...] | None:
    """一行的参数（创建时刻解析不出来就跳过——不发明时间）。"""
    created = _created_at(store, candidate)
    if created is None:
        return None
    (ts_ms, ts), source = created
    metadata = candidate.metadata
    initial = metadata.creation or metadata
    return (
        candidate.session_id,
        ts_ms,
        ts,
        source,
        metadata.parent_session_id,
        metadata.forked_from,
        initial.workspace,
        initial.template_name,
        initial.model_id,
    )


def _created_at(
    store: SessionStore, candidate: _Candidate
) -> tuple[tuple[int, str], str] | None:
    """解析创建时间与来源。"""
    metadata = candidate.metadata
    if metadata.creation is not None:
        return _stamp(metadata.creation.created_at), "create"
    from_id = parse_session_id_time(candidate.session_id)
    if from_id is not None:
        return _stamp(from_id), "id"
    if candidate.live:
        from_log = _log_start(store, candidate.session_id)
        if from_log is not None:
            return _stamp(from_log), "log"
    if metadata.last_interaction is not None:
        try:
            from_meta = datetime.fromisoformat(metadata.last_interaction)
        except ValueError:
            from_meta = None
        if from_meta is not None:
            return _stamp(from_meta), "meta"
    return None


def _log_start(store: SessionStore, session_id: str) -> datetime | None:
    """``history.jsonl`` 首条记录的时刻（只读这一条：流的第一个元素就够）。"""
    try:
        first = next(iter(store.open_log(session_id).iter_all()), None)
    except UNREADABLE_HISTORY_ERRORS:
        # 读不动（含压缩形态的坏 ``.gz``）按"没有日志时间"降级：这一步是回填
        # 的兜底素材，不该打挂整轮回填。
        return None
    if not isinstance(first, dict):
        return None
    for key in ("ts", "created_at"):
        value = first.get(key)
        if isinstance(value, str):
            try:
                return datetime.fromisoformat(value)
            except ValueError:
                continue
    return None


def _candidates(store: SessionStore, known: set[str]) -> Iterator[_Candidate]:
    """磁盘上的候选会话：live 区（可读 ``metadata`` / 日志）+ 归档区（只读 metadata）。"""
    try:
        for session_id in store.iter_session_ids():
            if session_id not in known:
                metadata = store.load_metadata(session_id) or SessionMetadata()
                yield _Candidate(session_id, metadata)
    except (OSError, ValueError) as exc:  # 一个后端的目录读不动不该中断别的后端
        log.warning(f"session_catalog: cannot list sessions: {exc!r}")
    yield from _archived(store, known)


def _archived(store: SessionStore, known: set[str]) -> Iterator[_Candidate]:
    """先让归档索引对账，再给目录缺少的会话读血缘等 metadata。"""
    try:
        entries = store.list_archived()
    except NotImplementedError:
        return
    except (*UNREADABLE_HISTORY_ERRORS, ValueError) as exc:
        # ValueError 是脏 id（不能丢）；其余是归档目录 / 压缩历史读不动
        # （坏 ``.gz`` 的 EOFError / zlib.error 不是 OSError 子类）。
        log.warning(f"session_catalog: cannot list archived sessions: {exc!r}")
        return
    for entry in entries:
        if entry.id in known:
            continue
        metadata = store.load_archived_metadata(entry.id) or SessionMetadata(
            workspace=entry.workspace,
            template_name=entry.template_name,
            model_id=entry.model_id,
            last_interaction=entry.last_interaction,
        )
        yield _Candidate(entry.id, metadata, live=False)
