# wing/context/cache_store.py
"""缓存账本的 SQL 与快照编码（`cache_call` / `cache_head`）。

本层不判断 `Database.ready`，库不可用时查询返回空列表、写入返回 False。
"""

from __future__ import annotations

import json
import sqlite3
import zlib
from collections.abc import Sequence
from contextlib import AbstractContextManager
from typing import Any

from wing.db import DIAGNOSTIC_BUSY_TIMEOUT_MS, Database, get_database
from wing.db.database import Transaction
from wing.schema import CacheCall, CacheFork, CachePart, CacheSource, canonical_json
from wing.schema.cache import SegmentKey, fingerprint_keys

_HEAD_VERSION = b"\x01"

_COLUMNS = (
    "id, ts, ts_ms, fp, purpose, model, provider, prompt, cached, "
    "expected, ref_fp, verdict, segment_count, "
    "fork_kind, fork_index, fork_label, fork_segments_affected, fork_tokens_lost, "
    "fork_sha_before, fork_sha_after, fork_ref_ts, fork_src_path, fork_src_mtime, "
    "fork_src_size"
)

#: 本会话账本的调用行（新→旧）。记账与投影共用：参照候选、分叉对照侧、端点投影
#: 都是「最近这些行」的同一份数据。
_RECENT = (
    f"SELECT {_COLUMNS} FROM cache_call WHERE session_id = ? ORDER BY id DESC LIMIT ?"
)

#: 按指纹补读一条（`cache_head` 被挤出窗口时用它把承载前缀的那次调用找回来）。
_LATEST_BY_FP = (
    f"SELECT {_COLUMNS} FROM cache_call WHERE session_id = ? AND fp = ? "
    "ORDER BY id DESC LIMIT ?"
)

_INSERT_CALL = """
INSERT INTO cache_call (
    session_id, ts, ts_ms, fp, purpose, model, provider, prompt, cached,
    expected, ref_fp, verdict, segment_count,
    fork_kind, fork_index, fork_label, fork_segments_affected, fork_tokens_lost,
    fork_sha_before, fork_sha_after, fork_ref_ts, fork_src_path, fork_src_mtime, fork_src_size
) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
"""

_SELECT_HEAD = "SELECT segments FROM cache_head WHERE session_id = ? AND fp = ?"
_SELECT_HEAD_FP = "SELECT fp FROM cache_head WHERE session_id = ?"
_SAVE_HEAD = """
INSERT INTO cache_head (session_id, fp, segments) VALUES (?, ?, ?)
ON CONFLICT (session_id) DO UPDATE SET fp = excluded.fp, segments = excluded.segments
WHERE cache_head.fp <> excluded.fp OR cache_head.segments <> excluded.segments
"""

#: 环形裁剪：保留最近 `keep` 条，**外加 `cache_head` 对应的那一行**（head 换掉之后它
#: 自然失去保护）。旁路叶子不推进 head，一串旁路否则会把承载前缀的那次调用挤出窗口，
#: 下一次主调用就只能拿旁路行当对照侧（或判 cold）。没有 head 时内层子查询为空，
#: `NOT IN (∅)` 恒真——一条都不多留（不会误留）。
#: 外层子查询返回 NULL（本会话不超过 keep 条）时整体比较为 NULL，一条都不删。
_DELETE_RING = """
DELETE FROM cache_call WHERE session_id = ?1 AND id <= (
    SELECT id FROM cache_call WHERE session_id = ?1 ORDER BY id DESC LIMIT 1 OFFSET ?2
) AND id NOT IN (
    SELECT id FROM cache_call
    WHERE session_id = ?1 AND fp = (SELECT fp FROM cache_head WHERE session_id = ?1)
    ORDER BY id DESC LIMIT 1
)
"""

_DELETE_CALLS = "DELETE FROM cache_call WHERE session_id = ?"
_DELETE_HEAD = "DELETE FROM cache_head WHERE session_id = ?"


def _fork(row: sqlite3.Row) -> CacheFork | None:
    kind, label = row["fork_kind"], row["fork_label"]
    index, affected = _int(row["fork_index"]), _int(row["fork_segments_affected"])
    if not isinstance(kind, str) or not isinstance(label, str):
        return None
    if index is None or affected is None:
        return None
    path = _optional_text(row["fork_src_path"])
    source = (
        CacheSource(
            path=path,
            mtime=_optional_text(row["fork_src_mtime"]),
            size=_int(row["fork_src_size"]),
        )
        if path is not None
        else None
    )
    return CacheFork(
        kind=kind,
        index=index,
        label=label,
        segments_affected=affected,
        tokens_lost=_int(row["fork_tokens_lost"]),
        sha_before=_optional_text(row["fork_sha_before"]),
        sha_after=_optional_text(row["fork_sha_after"]),
        ref_ts=_optional_text(row["fork_ref_ts"]),
        src=source,
    )


def _is_int(value: Any) -> bool:
    """真整数才算计数：`bool` 是 `int` 的子类，不该被当成 1。"""
    return isinstance(value, int) and not isinstance(value, bool)


def _int(value: Any) -> int | None:
    return value if _is_int(value) else None


def _call(row: sqlite3.Row) -> CacheCall | None:
    """一行 → 领域事实；字段类型错位的行返回 None（= 丢弃）。

    SQLite 是**弱类型**：INTEGER 列里可以是 TEXT（外部写入 / 手工 sqlite3 / 未来版本
    改过列）。类型错位的行若被当成正常事实，一次减法就能让端点 500，或者让参照比较
    永远抛错、把这个会话的记账永久卡死。必需字段坏掉时丢弃单行。
    """
    ts, fp, verdict = row["ts"], row["fp"], row["verdict"]
    prompt, cached = _int(row["prompt"]), _int(row["cached"])
    if (
        not isinstance(ts, str)
        or not isinstance(fp, str)
        or not isinstance(verdict, str)
        or prompt is None
        or cached is None
    ):
        return None
    segment_count = _int(row["segment_count"])
    return CacheCall(
        ts=ts,
        fp=fp,
        purpose=_optional_text(row["purpose"]) or "",
        model=_optional_text(row["model"]) or "",
        provider=_optional_text(row["provider"]) or "",
        prompt=prompt,
        cached=cached,
        verdict=verdict,
        segment_count=segment_count if segment_count is not None else 0,
        ts_ms=_int(row["ts_ms"]),
        expected=_int(row["expected"]),
        ref_fp=_optional_text(row["ref_fp"]),
        fork=_fork(row),
    )


def _optional_text(value: Any) -> str | None:
    return value if isinstance(value, str) else None


class CacheStore:
    """按会话读写调用窗口与「承载会话前缀的那次调用」（`cache_head`）的分段快照。"""

    def __init__(self, session_id: str, database: Database | None = None) -> None:
        self._session_id = session_id
        # 连接在构造时**钉住**：一条账本操作（尤其是一笔事务）必须始终落在同一条连接
        # 上。每次现取 `get_database()` 的话，一次 `close_database()`（测试隔离 /
        # 进程收尾）会把后半段语句甩到另一条新连接上，事务直接裂开。
        self._database = database if database is not None else get_database()

    def database(self) -> Database:
        """本账本句柄钉住的那条连接（`database` 参数只给测试 / 显式装配用）。"""
        return self._database

    def transaction(self) -> AbstractContextManager[Transaction]:
        """把一次「读—改—写」放进同一个 `BEGIN IMMEDIATE`（见 `Database.transaction`）。

        等锁上限取短值（`DIAGNOSTIC_BUSY_TIMEOUT_MS`）：记账是 best-effort 的诊断数据，另一个
        进程攥着写锁时不该陪着等满 5 秒——那段时间本进程的锁是持着的，读路径会一起
        排队。放弃一笔账本记录远好过让所有会话的查询变慢。
        """
        return self.database().transaction(busy_timeout_ms=DIAGNOSTIC_BUSY_TIMEOUT_MS)

    # ── 读 ───────────────────────────────────────

    def recent(self, limit: int) -> list[CacheCall]:
        """最近 `limit` 条调用，**新→旧**；外加 `cache_head` 那一行（若被挤出窗口）。

        记账要的就是这一份：参照候选（`prompt > 0` 的行，判「段列表是不是本次的
        前缀」由调用方做）+ 分叉对照的候选（按 `cache_head` 的指纹挑，见
        `CacheLedger._chain_tip`）。会话的行数上界是 `MAX_CALLS`，所以「整份读」在
        这个设计里最多几百行小表数据。

        **head 补读**：旁路叶子不推进 head，一串旁路足以把承载前缀的那次主调用挤出
        窗口（`trim` 会留住它，但行数上界是 `MAX_CALLS + 1`，窗口仍然容不下）。少了
        这一行，下一次主调用就会拿最近的旁路行当对照侧、或干脆判 `cold`——而归因的
        本意是"和承载前缀的那次请求比"。补读的行按原顺序追加在末尾（仍然新→旧）；
        head 行已在窗口里时不重复读。
        """
        rows = self.database().query(_RECENT, (self._session_id, limit))
        calls = [call for call in map(_call, rows) if call is not None]
        head = self.head_fp()
        if head is None or any(call.fp == head for call in calls):
            return calls
        extra = self.database().query(_LATEST_BY_FP, (self._session_id, head, 1))
        calls.extend(call for call in map(_call, extra) if call is not None)
        return calls

    def head_fp(self) -> str | None:
        """本会话 `cache_head` 当前指向的指纹（None = 还没有承载前缀的调用）。

        head 表示「最近一次**承载会话前缀**的请求」——旁路调用（aside）不推进它，
        它是请求链（main / compact）的概念，不是「最近一次调用」。读侧据此把分叉
        对照收敛到链上的那条调用；缺失 / 类型错位一律当作没有 head。
        """
        rows = self.database().query(_SELECT_HEAD_FP, (self._session_id,))
        if not rows:
            return None
        return _optional_text(rows[0]["fp"])

    def latest_segments(
        self, fp: str
    ) -> tuple[list[SegmentKey], dict[int, CacheSource]] | None:
        """按指纹读取有序段键及按段序索引的来源。缺失或损坏时返回 None。

        在记账事务内调用，坏行的删除与后续快照写入一起提交。
        """
        try:
            rows = self.database().query(_SELECT_HEAD, (self._session_id, fp))
            if not rows:
                return None
            blob = rows[0]["segments"]
            if not isinstance(blob, bytes) or blob[:1] != _HEAD_VERSION:
                raise ValueError("unknown cache snapshot format")
            raw_keys, raw_sources = json.loads(zlib.decompress(blob[1:]))
            if (
                not isinstance(raw_keys, list)
                or not raw_keys
                or not isinstance(raw_sources, dict)
            ):
                raise ValueError("invalid cache snapshot shape")

            keys: list[SegmentKey] = []
            for pair in raw_keys:
                if (
                    not isinstance(pair, list)
                    or len(pair) != 2
                    or not all(isinstance(value, str) for value in pair)
                ):
                    raise ValueError("invalid cache segment key")
                keys.append((pair[0], pair[1]))

            sources: dict[int, CacheSource] = {}
            for raw_index, source in raw_sources.items():
                index = int(raw_index)
                path, mtime, size = source["path"], source["mtime"], source["size"]
                if (
                    not 0 <= index < len(keys)
                    or not isinstance(path, str)
                    or (mtime is not None and not isinstance(mtime, str))
                    or (size is not None and not _is_int(size))
                ):
                    raise ValueError("invalid cache segment source")
                sources[index] = CacheSource(path=path, mtime=mtime, size=size)
            if fingerprint_keys(keys) != fp:
                raise ValueError("cache snapshot fingerprint mismatch")
            return keys, sources
        except (ValueError, TypeError, KeyError, zlib.error):
            self.database().execute(
                _DELETE_HEAD + " AND fp = ?", (self._session_id, fp)
            )
            return None

    # ── 写 ───────────────────────────────────────

    def insert_call(self, call: CacheCall) -> bool:
        """追加一行调用（含分叉事实）。返回是否真的落库。"""
        fork = call.fork
        source = fork.src if fork is not None else None
        return self.database().execute(
            _INSERT_CALL,
            (
                self._session_id,
                call.ts,
                call.ts_ms,
                call.fp,
                call.purpose,
                call.model,
                call.provider,
                call.prompt,
                call.cached,
                call.expected,
                call.ref_fp,
                call.verdict,
                call.segment_count,
                fork.kind if fork is not None else None,
                fork.index if fork is not None else None,
                fork.label if fork is not None else None,
                fork.segments_affected if fork is not None else None,
                fork.tokens_lost if fork is not None else None,
                fork.sha_before if fork is not None else None,
                fork.sha_after if fork is not None else None,
                fork.ref_ts if fork is not None else None,
                source.path if source is not None else None,
                source.mtime if source is not None else None,
                source.size if source is not None else None,
            ),
        )

    def save_head(self, fp: str, segments: Sequence[CachePart]) -> bool:
        """把「最近一次承载会话前缀的请求」记成 head（只有链上的调用该调它）。

        旁路调用（aside）不是链节：它记账但不推进 head，否则下一次主调用会拿旁路的
        段列表当分叉对照、且「会话第一次调用就是旁路」时会误报 `prefix_broken`。
        """
        pairs = [part.key for part in segments]
        sources = {
            index: {"path": source.path, "mtime": source.mtime, "size": source.size}
            for index, part in enumerate(segments)
            if (source := part.src) is not None
        }
        snapshot = _HEAD_VERSION + zlib.compress(
            canonical_json([pairs, sources]).encode("utf-8"), level=1
        )
        return self.database().execute(_SAVE_HEAD, (self._session_id, fp, snapshot))

    def trim(self, keep: int) -> bool:
        """环形裁剪到 `keep` 条，**但留住 `cache_head` 对应的那一行**。

        旁路叶子不推进 head：没有这条例外，连续旁路会把承载前缀的那次调用裁掉，下一
        次主调用的分叉对照就没有对象了。只多留一行，head 换掉之后旧行自然被下一轮裁剪
        带走；没有 head 时只按 `keep` 裁（不多留）。
        """
        return self.database().execute(_DELETE_RING, (self._session_id, keep))

    def clear(self) -> bool:
        """清掉本会话的活跃调用窗口与分段快照。

        Returns:
            写是否真的落库（库降级 / 回滚 → ``False``，但调用方不必为此报错）。
        """
        with self.transaction() as txn:
            if not txn.live:
                return False
            ok = self.database().execute(_DELETE_CALLS, (self._session_id,))
            ok = self.database().execute(_DELETE_HEAD, (self._session_id,)) and ok
        return ok and txn.committed
