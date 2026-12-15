# wing/schema/cache.py
"""缓存账本的领域类型与纯函数（契约的词汇表）。

一次 LLM 请求的前缀被切成**有序具名段**；本模块只负责「段落 → 事实」的纯计算：段 label 的
唯一声明处、确定性规范形、段落 hash、指纹，以及 provider 侧探针（`CacheProbe`）与归因结果
（`CacheObservation`）的载体。这里不触碰 I/O——账本读写归 `wing.context.cache_ledger`。

**唯一的进程级状态是 `history_segments`**（history 段摘要的有界 LRU 记忆，见 `SegmentMemo`）：
段摘要在同协议内是「入链即常量」，每轮重算整段历史（`canonical_json` + `sha256` × 窗口里每条
消息）曾是请求体构造的 82%。它不改任何契约——只是别处算过的同一个 `CachePart` 不再算第二遍。
清表由 `clear()` 负责：生产路径**不需要**清（键里带消息 uuid，进程内不复用）；测试隔离在
`libs/core/tests/conftest.py` 的 autouse fixture 里做（只覆盖那一套单测；`libs/wing-probe`
的场景跑在独立网关进程里，各自一份新表）。

**探针只观察不改写**：`CacheProbe` 由 caller 每次调用新建并挂到
`RequestOptions.cache_probe`；`None` 表示探针关闭（provider 一个分段都不算）。
"""

from __future__ import annotations

import hashlib
import json
import threading
from collections import OrderedDict
from collections.abc import Iterable
from dataclasses import dataclass
from typing import Any, Sequence

# ── 段 label（契约的唯一声明处）─────────────────────────────────────────────

SYSTEM_BASE = "system:base"
""""模板自带的系统提示词主体（ContextManager 产出）。"""

SYSTEM_APPEND = "system:append"
"""会话级附加系统提示（`append_system_prompt`；ContextManager 产出）。"""

SYSTEM_WIRE = "system:wire"
"""封口段：实际下发的 system 载荷（协议序列化后，provider 产出）。"""

RULES_PREFIX = "rules:"
SKILLS_PREFIX = "skills:"
TOOLS_PREFIX = "tools:"
HISTORY_PREFIX = "history:"

# ── 归因词汇（契约的唯一声明处）───────────────────────────────────────────

VERDICT_HIT = "hit"
VERDICT_BLOCK_GRANULARITY = "block_granularity"
VERDICT_PROVIDER_UNDERDELIVERED = "provider_underdelivered"
VERDICT_PREFIX_BROKEN = "prefix_broken"
VERDICT_COLD = "cold"
VERDICT_COLD_EXPIRED = "cold_expired"

PURPOSE_MAIN = "main"
PURPOSE_COMPACT = "compact"
PURPOSE_ASIDE = "aside"
"""旁路调用（aside）的 purpose 前缀：账本行记作 ``aside:<purpose>``。

旁路是请求链的**叶子**（不推进 `cache_head`），这个前缀是账本里唯一区分它们的面。
"""


def rules_label(path: str) -> str:
    return f"{RULES_PREFIX}{path}"


def skills_label(name: str) -> str:
    return f"{SKILLS_PREFIX}{name}"


def tools_label(name: str) -> str:
    return f"{TOOLS_PREFIX}{name}"


def history_label(uuid: str | None, role: str) -> str:
    """`history:<uuid>:<role>`；uuid 缺失（如压缩请求临时拼的 prompt）记作 `-`。"""
    return f"{HISTORY_PREFIX}{uuid or '-'}:{role}"


# ── 确定性规范形与 hash（契约）────────────────────────────────────────────


def canonical_json(obj: Any) -> str:
    """确定性规范形：排序键 + 不转义非 ASCII + 无分隔空白。

    hash 的输入一律过这里——文本段传字符串（规范形即 JSON 字符串字面量），协议段传序列化
    后的 dict，两种输入共用同一条规则，不会因「文本 / dict 两套口径」而漂移。
    """
    return json.dumps(obj, sort_keys=True, ensure_ascii=False, separators=(",", ":"))


def _sha_of(canonical: str) -> str:
    return hashlib.sha256(canonical.encode("utf-8")).hexdigest()[:16]


SegmentKey = tuple[str, str]
"""前缀比较使用的 (label, sha)。"""


def fingerprint_keys(keys: Iterable[SegmentKey]) -> str:
    return _sha_of("|".join(f"{label}:{sha}" for label, sha in keys))


def fingerprint(segments: Sequence["CachePart"]) -> str:
    """指纹（契约）：`sha256("|".join(f"{label}:{sha}"))[:16]`。"""
    return fingerprint_keys(segment.key for segment in segments)


# ── 段落 ──────────────────────────────────────────────────────────────────


@dataclass(frozen=True)
class CacheSource:
    """段的来源文件事实（`src`）。

    只在 `rules:*` / `skills:*` 段上携带，**加载时采集一次**（热路径不扫目录、不 stat）。
    `mtime` 是本地 naive ISO（与 `metadata.json` 同一时间口径）。
    """

    path: str
    mtime: str | None = None
    size: int | None = None


@dataclass(frozen=True)
class CachePart:
    """一段前缀事实：`{label, sha, chars, src?}`。

    `chars` 是该段文本的字符数，**只用于估算代价**（`tokens_lost`），不参与判定。
    """

    label: str
    sha: str
    chars: int
    src: CacheSource | None = None

    @property
    def key(self) -> SegmentKey:
        return self.label, self.sha

    @classmethod
    def text(cls, label: str, text: str, src: CacheSource | None = None) -> "CachePart":
        """文本段（system 块 / rules 文件 / skill 片段）：`chars` = 文本长度。"""
        return cls(
            label=label, sha=_sha_of(canonical_json(text)), chars=len(text), src=src
        )

    @classmethod
    def obj(cls, label: str, obj: Any, src: CacheSource | None = None) -> "CachePart":
        """协议序列化段（tools / history / system:wire）：hash 与 chars 都取规范形。"""
        canonical = canonical_json(obj)
        return cls(label=label, sha=_sha_of(canonical), chars=len(canonical), src=src)


# ── history 段记忆（模块唯一的进程级状态）─────────────────────────────────


class SegmentMemo:
    """history 段摘要的有界 LRU 记忆（`(协议, label) → CachePart`）。

    **键的两维**：

    - **序列化协议**：`history:<uuid>:<role>` 在 openai / anthropic 两个 serializer 里是
      **同一个 label 字符串**，但同一条消息产出的 wire dict 完全不同（`sha` / `chars` 都
      不同）。键里不带协议，跨协议就会命中陈旧摘要——而会话可以中途换协议（`/model` →
      `update_state` → `set_model` 对协议没有任何限制）。协议取自 `ModelProvider.protocol`。
    - **label**：`history:<uuid>:<role>`（账本契约，取值不因这层记忆改动）。

    只服务**无媒体**且 `uuid` 非空的 history 段：链 append-only、链上的 `Message` 的
    wire 字段不在原地改写（见 `Message`）、同协议内无媒体消息的 wire 只由消息自身字段
    决定 —— 段的 `(sha, chars)` 在消息入链之后是常量，没有理由每轮重算。

    **键的前提：同一个 `(协议, uuid, role)` 只对应一种 wire**。已知例外只有
    `context.compaction._for_summary` 的媒体剥离副本（见 `Message` 的类 docstring）。

    有界（`limit` 条，LRU 淘汰，淘汰即重算）；**不持有消息对象**，不延长任何对象寿命。
    `limit` 是**整个进程**一份（跨协议、跨会话共享）：350 条/会话 ≈ 23 个并行长会话的
    窗口，再多就会在会话之间互逐、退回全量重算——不会比没有这层记忆更差。
    锁：模块级可变单例一旦将来被挪进 `to_thread` / 线程池，LRU 的 `move_to_end` + `popitem`
    两步竞态就会露头——整段查改都在锁内（350 次 `get` 的加锁成本 ≈ 0.03 ms）。
    """

    __slots__ = ("_limit", "_lock", "_parts")

    def __init__(self, limit: int = 8192) -> None:
        self._limit = limit
        self._lock = threading.Lock()
        self._parts: OrderedDict[tuple[str, str], CachePart] = OrderedDict()

    def get(self, protocol: str, label: str) -> CachePart | None:
        key = (protocol, label)
        with self._lock:
            part = self._parts.get(key)
            if part is not None:
                self._parts.move_to_end(key)
            return part

    def put(self, protocol: str, label: str, part: CachePart) -> None:
        key = (protocol, label)
        with self._lock:
            self._parts[key] = part
            self._parts.move_to_end(key)
            while len(self._parts) > self._limit:
                self._parts.popitem(last=False)

    def clear(self) -> None:
        """清空整表（测试隔离用：进程级单例会被前后用例互相喂料）。"""
        with self._lock:
            self._parts.clear()

    def __len__(self) -> int:
        with self._lock:
            return len(self._parts)


history_segments = SegmentMemo(limit=8192)
"""history 段摘要的进程级记忆。

8,192 条上限（350 条/会话 ≈ 23 个会话的窗口，淘汰即重算）。跨会话共享不串：
label 里带消息 uuid（全局唯一），键里还有协议。
"""


# ── 分叉与归因结果 ────────────────────────────────────────────────────────


@dataclass(frozen=True)
class CacheFork:
    """前缀分叉事实与代价估算。

    两侧 SHA、对照调用的时刻和来源文件随分叉行保存，裁剪对照调用后仍可投影。
    """

    kind: str
    index: int
    label: str
    segments_affected: int
    tokens_lost: int | None = None
    sha_before: str | None = None
    sha_after: str | None = None
    ref_ts: str | None = None
    src: CacheSource | None = None


@dataclass(frozen=True)
class CacheCall:
    """账本里的一次调用（`cache_call` 一行的内存形态）。

    `ts` 是本地 naive ISO（对外展示与 `forks[].detail.ref_ts` 都用它）；`ts_ms` 只用于
    判「参照调用是否过期」，缺失 / 不可解析时为 None。`segment_count` 是这次调用前缀的
    段数（前缀比较的边界）；`expected is None` = 这一轮没有理论水位（cold / 分叉 /
    过期）；`fork` 非空 = 前缀没能延续（契约）。
    """

    ts: str
    fp: str
    purpose: str
    model: str
    provider: str
    prompt: int
    cached: int
    verdict: str
    segment_count: int = 0
    ts_ms: int | None = None
    expected: int | None = None
    ref_fp: str | None = None
    fork: CacheFork | None = None


@dataclass(frozen=True)
class CacheObservation:
    """一次调用的归因结果（`llm_call_metrics` 的三个直播字段直接取自这里）。"""

    expected: int | None = None
    verdict: str = ""
    diverged: str = ""


class CacheProbe:
    """一次 LLM 调用的分段累积器（caller 创建 → provider 写入 → caller 消费）。

    provider 在**构建 body 的同一处**写下 `[*CM 侧段落, *wire 侧段落]`（覆盖式，不追加——
    重试重放同一请求时不会把段落翻倍）。探针不持有账本、不写盘：记账是 caller 的事。
    """

    __slots__ = ("segments",)

    def __init__(self) -> None:
        self.segments: list[CachePart] = []

    def set_segments(self, segments: Sequence[CachePart]) -> None:
        self.segments = list(segments)
