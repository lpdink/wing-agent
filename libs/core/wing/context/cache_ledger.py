# wing/context/cache_ledger.py
"""会话级 KV 缓存账本：每次 LLM 调用的分段指纹 + provider 报的实际命中 + 归因。

调用窗口保留最近 `MAX_CALLS` 条调用及其分叉证据。只有最新一条调用的分段快照需要
留给下一次比较。读写失败按 best-effort 降级，SQL 归 `context/cache_store.py`。

**请求链与旁路叶子**：`cache_head` 指向「最近一次承载会话前缀的请求」，只由链上的
调用（main / compact）推进；旁路调用（`purpose=aside:*`）记一行账但不推进 head
（`record(advance_head=False)`），分叉对照因此恒为 head 对应的那条调用。旁路自己的
参照也取链尖（不是「最近一条旁路行」）：同一问题连问两次时 `_find_ref` 的 twin 回退
会把上一次旁路选成参照，水位因此偏高、还会凭空长出分叉。
"""

from __future__ import annotations

import math
from collections.abc import Sequence
from dataclasses import replace
from datetime import datetime
from typing import Any

from wing.common.logger import log
from wing.db import Database
from wing.schema import (
    CacheCall,
    CacheFork,
    CacheObservation,
    CachePart,
    CacheSource,
    fingerprint,
)
from wing.schema.cache import (
    HISTORY_PREFIX,
    PURPOSE_COMPACT,
    RULES_PREFIX,
    SegmentKey,
    SKILLS_PREFIX,
    SYSTEM_APPEND,
    SYSTEM_BASE,
    SYSTEM_WIRE,
    TOOLS_PREFIX,
    VERDICT_BLOCK_GRANULARITY,
    VERDICT_COLD,
    VERDICT_COLD_EXPIRED,
    VERDICT_HIT,
    VERDICT_PREFIX_BROKEN,
    VERDICT_PROVIDER_UNDERDELIVERED,
)

from .cache_store import CacheStore

MAX_CALLS = 200
"""环形上界：每个会话只留最近 200 条调用。

刻意是模块常量而不是配置项：本功能只观察不干预，不新增配置面。
"""

CACHE_TTL_HOURS = 72
"""超过这个时长的参照调用判 `cold_expired`（`cache_ttl_hours` 默认值）。

刻意是模块常量而不是配置项：本功能只观察不干预，不新增配置面。
"""

MIN_TOL_TOKENS = 256
TOL_RATIO = 0.02
"""块粒度容差 `tol = max(256, ceil(0.02 * ref.prompt))`。"""


class _PrefixFingerprints:
    """按需计算「本次段列表前 n 段」的指纹（同一个 n 只算一次）。

    `_find_ref` 的判据是「历史调用的段列表是本次的前缀」，等价于「它的指纹等于本次前
    n 段的指纹」（n = 它的段数）。一次性把 N 个前缀指纹全算出来是 O(N²) 字节的哈希
    ——400 段的会话每次记账要烧掉约 1ms，而实际命中的几乎总是最近那条。所以按候选的
    n 惰性算：稳态（前缀延续）只算两次（全量一次 + 最近一条的段数一次，后者通常就是
    前者的补集里最长的那一个）。
    """

    __slots__ = ("_segments", "_cache")

    def __init__(self, segments: Sequence[CachePart], full: str) -> None:
        self._segments = list(segments)
        self._cache: dict[int, str] = {len(self._segments): full}

    @property
    def size(self) -> int:
        """本次段列表的段数（候选比它更长时不可能是前缀）。"""
        return len(self._segments)

    def at(self, length: int) -> str:
        """`fingerprint(segments[:length])`（`length` == 全部时为完整指纹）。"""
        cached = self._cache.get(length)
        if cached is None:
            cached = fingerprint(self._segments[:length])
            self._cache[length] = cached
        return cached


# ── 参照 / 分叉 / 判定──────────────────────────────────────


def _find_ref(
    calls: Sequence[CacheCall], prefixes: _PrefixFingerprints
) -> CacheCall | None:
    """段列表是本次前缀、且有 prompt 的**最近一条**调用（参照调用）。

    倒序扫描（`calls` 已是新→旧）：候选的段列表是本次的前缀 ⟺ 它的指纹等于本次前 n 段
    的指纹（`n` = 它的段数）。段数比本次长的候选直接跳过——连指纹都不必算。

    末尾补一条 twin 回退：段列表与本次**完全相等**的最近调用也算参照（契约只给了严格
    前缀的格子；重试 / 重放这类"没有新增段"的调用否则既无参照也无 fork，判定表落空）。
    完全相等时 `n == size`，`at()` 直接给出全量指纹，与严格前缀走同一条判据。
    """
    for call in calls:
        if call.prompt <= 0:
            continue
        if call.segment_count > prefixes.size:
            continue
        if call.fp == prefixes.at(call.segment_count):
            return call
    return None


def _common_prefix(latest: Sequence[SegmentKey], segments: Sequence[CachePart]) -> int:
    index = 0
    for prior, current in zip(latest, segments):
        if prior != current.key:
            break
        index += 1
    return index


def _compute_fork(
    latest: Sequence[SegmentKey],
    sources: dict[int, CacheSource],
    segments: Sequence[CachePart],
    ref_length: int | None,
    latest_ts: str,
) -> CacheFork | None:
    """证据以**对照侧**（`cache_head` 对应的那条链上调用）为对照。

    公共前缀短于参照时才记分叉，无参照时以对照长度为准。
    """
    index = _common_prefix(latest, segments)
    limit = ref_length if ref_length is not None else len(latest)
    if index >= limit:
        return None

    new = segments[index] if index < len(segments) else None
    old_label, old_sha = latest[index] if index < len(latest) else (None, None)
    new_labels = {segment.label for segment in segments[index:]}
    old_labels = {label for label, _ in latest[index:]}

    if new is None:
        kind, label = "remove", old_label
    elif old_label is None or new.label not in old_labels:
        kind, label = "insert", new.label
    elif old_label not in new_labels:
        kind, label = "remove", old_label
    else:
        kind, label = "modify", new.label

    source = new.src if new is not None and new.label == label else None
    if source is None and old_label == label:
        source = sources.get(index)
    return CacheFork(
        kind=kind,
        index=index,
        label=label or "",
        segments_affected=len(latest) - index,
        sha_before=old_sha,
        sha_after=new.sha if new is not None else None,
        ref_ts=latest_ts,
        src=source,
    )


def _tokens_lost(ref: CacheCall, segments: Sequence[CachePart], index: int) -> int:
    """参照已验证为本次前缀，可直接用这部分的字符量估算。"""
    before = sum(part.chars for part in segments[:index])
    total = before + sum(part.chars for part in segments[index : ref.segment_count])
    if total <= 0:
        return 0
    return round(ref.prompt * (1 - before / total))


def _age_hours(ts_ms: int | None, now: datetime) -> float | None:
    """参照调用的年龄（小时）；时间戳缺失 / 坏掉 → None（不判过期）。"""
    if not isinstance(ts_ms, int):
        return None
    return (now.timestamp() * 1000 - ts_ms) / 3_600_000


def _decide(
    ref: CacheCall | None,
    fork: CacheFork | None,
    *,
    cached: int,
    has_history: bool,
    now: datetime,
) -> tuple[str, int | None]:
    """verdict + 理论命中（判定表与优先级）。

    优先级：`cold_expired` > `prefix_broken` > 其余。有 fork（前缀没能延续）一律
    `prefix_broken` 且 `expected = null`。
    """
    if ref is not None:
        prompt = ref.prompt
        age = _age_hours(ref.ts_ms, now)
        if age is not None and age > CACHE_TTL_HOURS:
            return VERDICT_COLD_EXPIRED, None
        if fork is not None:
            return VERDICT_PREFIX_BROKEN, None
        tol = max(MIN_TOL_TOKENS, math.ceil(TOL_RATIO * prompt))
        if cached >= prompt:
            return VERDICT_HIT, prompt
        if prompt - cached <= tol:
            return VERDICT_BLOCK_GRANULARITY, prompt
        return VERDICT_PROVIDER_UNDERDELIVERED, prompt

    if fork is not None or has_history:
        return VERDICT_PREFIX_BROKEN, None
    return VERDICT_COLD, None


# ── 端点投影────────────────────────────────────────────────


def empty_report(session_id: str) -> dict[str, Any]:
    """空账本的投影（无数据 / 会话不存在）：计数 0 + 三档 rate 全 null。"""
    return build_report(session_id, [], limit=0)


def build_report(
    session_id: str,
    calls: Sequence[CacheCall],
    *,
    limit: int,
) -> dict[str, Any]:
    """账本 → `GET /api/session/cache` 的响应体。

    `calls` 是**整本账本**（新→旧，调用方保证已按 id 倒序），只有前 `limit` 条进响应体；
    汇总与压缩归因使用整个调用窗口。
    """
    calls_out = [
        {
            "ts": call.ts,
            "model": call.model,
            "purpose": call.purpose,
            "prompt": call.prompt,
            "cached": call.cached,
            "expected": call.expected,
            "verdict": call.verdict,
            "fp": call.fp,
        }
        for call in calls[:limit]
    ]

    forks_out: list[dict[str, Any]] = []
    for position, call in enumerate(calls):
        if len(forks_out) >= limit:
            break
        fork = call.fork
        if fork is None:
            continue
        source = fork.src
        blame, avoidable = _blame(call, fork, calls, position)
        forks_out.append(
            {
                "ts": call.ts,
                "index": fork.index,
                "label": fork.label,
                "kind": fork.kind,
                "blame": blame,
                "avoidable": avoidable,
                "tokens_lost": fork.tokens_lost,
                "segments_affected": fork.segments_affected,
                "verdict": call.verdict,
                "detail": {
                    "path": source.path if source is not None else None,
                    "mtime": source.mtime if source is not None else None,
                    "size": source.size if source is not None else None,
                    "ref_ts": fork.ref_ts,
                    "sha_before": fork.sha_before,
                    "sha_after": fork.sha_after,
                },
            }
        )

    return {
        "session_id": session_id,
        "summary": _summary(calls),
        "forks": forks_out,
        "calls": calls_out,
    }


def _blame(
    call: CacheCall,
    fork: CacheFork,
    calls: Sequence[CacheCall],
    position: int,
) -> tuple[str | None, bool | None]:
    """派生归因（blame 表；不落盘，读取侧现算）。"""
    verdict = call.verdict
    if verdict == VERDICT_PROVIDER_UNDERDELIVERED:
        return "provider", None
    if verdict in (VERDICT_COLD, VERDICT_COLD_EXPIRED):
        return "cold", None

    label = fork.label
    if label.startswith((RULES_PREFIX, SKILLS_PREFIX)):
        return "external", True
    if label.startswith(TOOLS_PREFIX):
        return "tools", True
    if label.startswith((SYSTEM_BASE, SYSTEM_APPEND, SYSTEM_WIRE)):
        return "composition", False
    if label.startswith(HISTORY_PREFIX):
        if _compact_between(calls, position, call.ref_fp):
            return "compact", False
        return "composition", False
    return "composition", False


def _compact_between(
    calls: Sequence[CacheCall], position: int, ref_fp: str | None
) -> bool:
    """参照调用与本次调用之间是否有过压缩调用（compact 归因判据）。"""
    if not ref_fp:
        return False
    ref_position = None
    for index in range(position + 1, len(calls)):
        if calls[index].fp == ref_fp:
            ref_position = index
            break
    if ref_position is None:
        return False
    return any(
        calls[index].purpose == PURPOSE_COMPACT
        for index in range(position + 1, ref_position)
    )


def _int(value: int | None) -> int:
    return value if isinstance(value, int) and value > 0 else 0


def _summary(calls: Sequence[CacheCall]) -> dict[str, Any]:
    """汇总：三个 rate 的分母都是 Σ prompt；分母为 0 时全 None。

    **口径**：分母包含账本窗口里的**所有**调用——旁路（`purpose=aside:*`）也在内，
    因为它确实向 provider 发了那次 prompt、也确实命中了缓存。旁路的 token 不进
    `metadata.usage`（会话账不计它），所以这里的三个率与 `wing usage` 的总量不是同一
    个分母：账本是诊断面，会话账是计费面。同理 `wing cache` 头部的 purpose 取**最近
    一次调用**，连问几句 `/btw` 时它可能是 `aside:btw`——那是"最近发生了什么"，不是
    "链尖是谁"（链尖看 `cache_head`）。
    """
    prompt_total = sum(_int(call.prompt) for call in calls)
    cached_total = sum(_int(call.cached) for call in calls)
    expected_total = sum(_int(call.expected) for call in calls)
    debt_total = sum(
        max(0, call.expected - _int(call.cached))
        for call in calls
        if call.expected is not None
        and call.verdict in (VERDICT_PROVIDER_UNDERDELIVERED, VERDICT_BLOCK_GRANULARITY)
    )
    if prompt_total <= 0:
        return {
            "calls": len(calls),
            "prompt_tokens": prompt_total,
            "cached_tokens": cached_total,
            "expected_tokens": expected_total,
            "theory_rate": None,
            "actual_rate": None,
            "provider_debt_rate": None,
        }
    return {
        "calls": len(calls),
        "prompt_tokens": prompt_total,
        "cached_tokens": cached_total,
        "expected_tokens": expected_total,
        "theory_rate": round(expected_total / prompt_total, 6),
        "actual_rate": round(cached_total / prompt_total, 6),
        "provider_debt_rate": round(debt_total / prompt_total, 6),
    }


# ── 读写口 ────────────────────────────────────────────────────────────────


class CacheLedger:
    """一个会话的账本读写口（进程级 `wing.db`；`session_id` 是存储里的真名）。

    无内存态：每次记录都现读库。`switch_template` 会重建 `ContextManager`，缓存内存态
    会留下两个残影；而一次记录只碰几十行索引与一份段列表，代价远小于一次模型调用。
    """

    def __init__(self, session_id: str, database: Database | None = None) -> None:
        self._session_id = session_id
        self._store = CacheStore(session_id, database)

    @property
    def session_id(self) -> str:
        return self._session_id

    def record(
        self,
        segments: Sequence[CachePart],
        *,
        purpose: str,
        model: str,
        provider: str,
        prompt: int,
        cached: int,
        advance_head: bool = True,
        now: datetime | None = None,
    ) -> CacheObservation | None:
        """记一次调用（best-effort：任何失败只 WARN，返回 None）。

        ``advance_head=False`` 是旁路调用（aside）的口径：记一行账（命中证据），但
        **不推进 head**——它是请求链的叶子，不是链节。head 不存在（会话还没有主
        调用）时**不记账**：没有可借的前缀，就没有可归因的命中。
        """
        if not segments:
            return None
        try:
            with self._store.transaction() as txn:
                if not txn.live:
                    return None
                observation = self._record(
                    segments,
                    purpose=purpose,
                    model=model,
                    provider=provider,
                    prompt=prompt,
                    cached=cached,
                    advance_head=advance_head,
                    now=now,
                )
            if observation is None:
                return None
            if not txn.committed:
                # 语句都返回成功、事务却回滚了（后面的语句失败 / COMMIT 失败）：
                # 账本里没有这条记录，就别回一个「有」的归因。
                log.warning(
                    f"cache ledger record rolled back (session={self._session_id})"
                )
                return None
            return observation
        except Exception as e:
            log.warning(f"cache ledger record failed (session={self._session_id}): {e}")
            return None

    def report(
        self, limit: int = 20, *, session_id: str | None = None
    ) -> dict[str, Any]:
        """端点投影（永不抛）。`session_id` 只用于回显调用方请求的 id。"""
        report_id = session_id or self._session_id
        try:
            return build_report(report_id, self._store.recent(MAX_CALLS), limit=limit)
        except Exception as e:
            log.warning(f"cache ledger unreadable (session={self._session_id}): {e}")
            return empty_report(report_id)

    # ── 一次记录的全过程（已在事务里）───────────────

    def _record(
        self,
        segments: Sequence[CachePart],
        *,
        purpose: str,
        model: str,
        provider: str,
        prompt: int,
        cached: int,
        advance_head: bool,
        now: datetime | None,
    ) -> CacheObservation | None:
        stamp = now or datetime.now()
        wire = list(segments)
        fp = fingerprint(wire)
        prefixes = _PrefixFingerprints(wire, fp)

        calls = self._store.recent(MAX_CALLS)
        head_fp = self._store.head_fp()
        if not advance_head and head_fp is None:
            # 旁路叶子没有可借的前缀：记一行「cold」只会污染分母，也没有归因可言。
            return None
        latest = self._chain_tip(calls, head_fp)
        ref = _find_ref(calls, prefixes)
        if not advance_head and latest is not None:
            # 旁路叶子的参照恒为链尖（head 那次链上调用）：它是本次请求的真实前缀，
            # 也是理论水位的来源。让 `_find_ref` 的 twin 回退把**另一条旁路行**选成
            # 参照会让水位偏大，并让「同问题连问两次」的第二次凭空长出分叉
            # （链尖前缀确实延续了）。
            ref = (
                latest
                if self._continues(latest, prefixes) and latest.prompt > 0
                else ref
            )
        fork, ref = self._fork(wire, prefixes, ref, latest, leaf=not advance_head)
        verdict, expected = _decide(
            ref, fork, cached=cached, has_history=latest is not None, now=stamp
        )
        if fork is not None and ref is not None:
            fork = replace(fork, tokens_lost=_tokens_lost(ref, wire, fork.index))

        # 三笔写要么一起落库、要么一起回滚（同一个事务）：没落库就别回一个「账本里
        # 有」的归因——直播字段与账本必须同源。旁路调用（`advance_head=False`）只
        # 追加调用行：head 表示「最近一次承载会话前缀的请求」，叶子不推进它。
        landed = (
            self._store.insert_call(
                CacheCall(
                    ts=stamp.isoformat(timespec="milliseconds"),
                    fp=fp,
                    purpose=purpose,
                    model=model,
                    provider=provider,
                    prompt=prompt,
                    cached=cached,
                    verdict=verdict,
                    segment_count=len(wire),
                    ts_ms=int(stamp.timestamp() * 1000),
                    expected=expected,
                    ref_fp=ref.fp if ref is not None else None,
                    fork=fork,
                )
            )
            and (self._store.save_head(fp, wire) if advance_head else True)
            and self._store.trim(MAX_CALLS)
        )
        if not landed:
            log.warning(
                f"cache ledger record lost (session={self._session_id}, fp={fp})"
            )
            return None
        return CacheObservation(
            expected=expected,
            verdict=verdict,
            diverged=fork.label if fork is not None else "",
        )

    @staticmethod
    def _chain_tip(calls: Sequence[CacheCall], head_fp: str | None) -> CacheCall | None:
        """分叉对照的那条调用：head 对应的调用（新→旧里最近的一条同 fp 行）。

        head 缺失（会话还没有主调用 / 被手工清掉）时保持旧口径 `calls[0]`。head 有值
        但对应行已被归档清理 → ``None``：没有可用的对照侧就跳过 fork 判据，而不是拿
        一条旁路叶子或更早的行去比。旁路洪水造成的"挤出窗口"不再是这个分支的来源——
        `CacheStore.trim` 留住 head 行、`recent` 按 fp 补读它。
        """
        if head_fp is None:
            return calls[0] if calls else None
        for call in calls:
            if call.fp == head_fp:
                return call
        return None

    @staticmethod
    def _continues(call: CacheCall, prefixes: _PrefixFingerprints) -> bool:
        """``call`` 的段列表是否是本次请求的（指纹验证过的）前缀。

        一次哈希就能定案：候选的段数 n ≤ 本次段数，且它的指纹等于本次前 n 段的指纹。
        """
        return call.segment_count <= prefixes.size and call.fp == prefixes.at(
            call.segment_count
        )

    def _fork(
        self,
        segments: Sequence[CachePart],
        prefixes: _PrefixFingerprints,
        ref: CacheCall | None,
        latest: CacheCall | None,
        *,
        leaf: bool = False,
    ) -> tuple[CacheFork | None, CacheCall | None]:
        """返回分叉与可用于判定的参照，前缀延续时只看指纹。

        「对照侧的段列表就是本次的前缀」⟺ 它的指纹等于本次前 n 段的指纹（n = 它的
        段数）——一次哈希（惰性、多数情况早已算过）就能定案，不必把它的分段快照读
        出来逐段比对。

        对照侧 ``latest`` 是 head 对应的链上调用（见 `_chain_tip`）。``leaf`` 是旁路
        调用：它的前缀**就是**链尖（旁路不推进链），因此链尖一旦被验证为本次前缀就
        没有分叉——不需要再和参照的段数比较（那个守卫是为「链上调用之间的长短交错」
        准备的）。
        """
        if latest is None:
            return None, ref
        ref_length = ref.segment_count if ref is not None else None
        if self._continues(latest, prefixes) and (
            leaf or ref_length is None or latest.segment_count >= ref_length
        ):
            # 前缀延续（或是同一条请求的重放）：没有分叉
            return None, ref
        snapshot = self._store.latest_segments(latest.fp)
        if snapshot is None:
            log.warning(
                f"cache ledger snapshot unavailable (session={self._session_id}, fp={latest.fp})"
            )
            return None, None
        keys, sources = snapshot
        return _compute_fork(keys, sources, segments, ref_length, latest.ts), ref
