# wing/metrics/store.py — 用量聚合的唯一 SQL 处（``audit_*`` / ``usage_rollup`` + ``session_catalog``）
"""``/api/usage`` 的读侧仓储：常量 SQL + 位置绑定 + 行→领域对象的容错。

**读的是「源」**（:class:`_Sources`）：每次读先问一次 ``ensure_usage_rollup()``——

- **卷源**（``_rollup_sources``）：``usage_rollup``（``metrics/usage_rollup.py`` 维护的
  派生投影，一格 = 日 × 会话 × 模型/工具/消息）。正常路径：按 ``day`` 范围扫 5.7k 行，
  成本与库龄无关；
- **现算源**（``_live_sources``）：三张 ``audit_*`` 摊平成一条贡献流。卷没建起来
  （库降级 / 拿不到写锁 / 事务回滚）时的**回退**——任何情况下都不返回全零；它同时是
  对拍单测的参照实现（两条源在 7 个维度 × 11 个度量的 ``totals`` 与 ``rows`` 逐值相同）。

两条源的**列形状逐列相同**，每条聚合查询都使用对应的源子查询。语义对齐的每一条都
钉在 ``tests/test_usage_rollup.py`` 的对拍里：

- **「一天」按写盘机的本地日历日**：``substr(ts, 1, 10)``（``ts`` 是
  ``datetime.now().isoformat()`` 冻结下来的本地墙钟）。卷的 ``day`` 就是这同一个
  表达式，读端 ``TZ`` 不参与（不用 ``date(ts_ms, 'unixepoch', 'localtime')``）。
- **窗口过滤在卷上是一条 ``day`` 范围扫**：``day >= ? AND day < ?``（半开区间，与
  现算源 ``ts >= ? AND ts < ?`` 同口径）。现算源的**双谓词**（``ts`` 文本判定归属、
  ``ts_ms`` 给索引一个略宽的包络，见 ``_TZ_GUARD_DAYS``）只活在那条回退路径上。
- **三张表先摊平成「每行一条贡献向量」再聚合**（``_contributions``）：
  ``sessions`` 是「桶内有 ≥1 条审计事实的不同会话数」，跨表去重只能在同一条流上
  做 ``COUNT(DISTINCT session_id)``——三张表各自的 ``COUNT(DISTINCT)`` 相加会把
  「既调了模型又用了工具」的会话算两遍。卷里每个「日 × 会话」有行，``session_id``
  经 ``NULLIF(session_id, '')`` 还原成 NULL（空会话不计、``by_session`` 跳过），
  窗口 distinct 因此与并集上的 CTE 逐值相同。

**加审计写入方必须同事务维护卷**：卷的正确性依赖「``audit_*`` 只有 ``audit/recorder.py``
一个写入方」（它跟着审计行发 :mod:`wing.metrics.usage_rollup` 里的 upsert）。绕过
recorder 直插审计表 = 卷少算，且要等下一次重建（``ensure_usage_rollup(force=True)``）
才暴露。

不判断 ``Database.ready``：库不可用时 ``query`` 返回空列表，聚合因此全零（降级语义
只在 ``wing.db`` 一处，与 ``audit/recorder.py`` / ``cache_store.py`` 同口径）。
"""

from __future__ import annotations

import sqlite3
from dataclasses import dataclass
from datetime import datetime, time, timedelta
from typing import Any

from wing.db import DIAGNOSTIC_BUSY_TIMEOUT_MS, Database, get_database

from .measures import MEASURE_FIELDS, Measures, Window
from .usage_rollup import ensure_usage_rollup

#: ``ts_ms`` 包络相对本地日期边界放宽的天数。上下界各放宽一次，覆盖读写两端
#: 时区相差（含 DST）的全部合法情况；只影响扫描范围，归属仍由 ``ts`` 判定。
_TZ_GUARD_DAYS = 2

_SCOPE_ONE = " AND session_id = ?"

#: 子孙闭包（``UNION`` 而非 ``UNION ALL``：血缘里出现环时递归自然终止）。
#: 写成子查询而不是整条语句的 ``WITH`` 前缀，是为了让范围参数仍排在最前。
_SCOPE_TREE = (
    " AND session_id IN (WITH RECURSIVE tree(sid) AS ("
    "SELECT ? UNION SELECT c.session_id FROM session_catalog c "
    "JOIN tree ON c.parent_session_id = tree.sid) SELECT sid FROM tree)"
)

#: 摊平流里的**可加列**：度量词表去掉 ``sessions``（去重计数，不能相加）。
_ADDITIVE_COLUMNS: tuple[str, ...] = tuple(
    name for name in MEASURE_FIELDS if name != "sessions"
)


def _measure_columns(*, not_attributable: tuple[str, ...] = ()) -> str:
    """聚合列清单（列名 == 度量名）：``sessions`` 去重计数，其余求和。

    ``not_attributable`` 点名的度量在该维度没有事实来源（工具行没有 model 列、
    模型行没有工具名列），一律 ``0 AS <name>`` —— 0 在这里的含义是「不可归因」，
    不是「测得 0」。词表只有 :data:`MEASURE_FIELDS` 一处声明，维度差异只在这里
    以声明的方式出现。
    """
    parts = [
        "0 AS sessions"
        if "sessions" in not_attributable
        else "COUNT(DISTINCT session_id) AS sessions"
    ]
    for name in _ADDITIVE_COLUMNS:
        parts.append(
            f"0 AS {name}" if name in not_attributable else f"SUM({name}) AS {name}"
        )
    return ", ".join(parts)


#: 三张审计表摊平后的**全部**度量都可归因（会话 / 天 / 归属 / workspace / 模板）。
_MEASURE_COLUMNS = _measure_columns()

#: 整段窗口的总量：在摊平流上直接聚合（无 GROUP BY）。
_TOTALS = f"SELECT {_MEASURE_COLUMNS} FROM ({{contributions}})"

#: 按天：``day`` 来自摊平流，稠密化由 ``report`` 负责（SQL 只出有数据的天）。
_BY_DAY = f"SELECT day, {_MEASURE_COLUMNS} FROM ({{contributions}}) GROUP BY day"

_PER_SESSION = f"SELECT session_id, {_MEASURE_COLUMNS} FROM ({{contributions}}) GROUP BY session_id"

#: 按会话：session / workspace / agent 的共同素材。
_BY_SESSION = f"""
SELECT b.*, cat.parent_session_id AS parent_session_id,
       cat.workspace AS workspace, cat.template_name AS template_name
FROM ({_PER_SESSION}) b
LEFT JOIN session_catalog cat ON cat.session_id = b.session_id
"""

# 按会话去重并转整数后，分别累加高低位，避免 SQLite 的 64 位 SUM 中间溢出。
_SUM_BITS = 32
_SUM_MASK = (1 << _SUM_BITS) - 1
_SPLIT_SUMS = ", ".join(
    f"SUM(CAST({name} AS INTEGER) >> {_SUM_BITS}) AS high_{name}, "
    f"SUM(CAST({name} AS INTEGER) & {_SUM_MASK}) AS {name}"
    for name in MEASURE_FIELDS
)
_SUM_NAMES = ", ".join(f"high_{name}, {name}" for name in MEASURE_FIELDS)
_DIRECT_COLUMNS = ", ".join(f"0, direct.{name}" for name in MEASURE_FIELDS)
_MEASURE_TYPES = ", ".join(f"typeof({name})" for name in MEASURE_FIELDS)

# 存量 REAL 度量沿用全窗直接求和，避免两级求和改变截断结果。
# CROSS JOIN 让 SQLite 只在 has_real 为真时执行直接总计。
_BY_ORIGIN = f"""
WITH per_session AS ({_PER_SESSION}), window_totals AS (
    SELECT {_SPLIT_SUMS}, COALESCE(MAX('real' IN ({_MEASURE_TYPES})), 0) AS has_real
    FROM per_session
)
SELECT typeof(cat.parent_session_id) = 'text' AS is_agent, {_SPLIT_SUMS}
FROM per_session b LEFT JOIN session_catalog cat ON cat.session_id = b.session_id
WHERE typeof(b.session_id) = 'text' GROUP BY 1
UNION ALL
SELECT NULL, {_SUM_NAMES} FROM window_totals WHERE has_real = 0
UNION ALL
SELECT NULL, {_DIRECT_COLUMNS}
FROM window_totals CROSS JOIN ({_TOTALS}) direct WHERE has_real = 1
"""

#: 模型维度的**单行贡献**：只有 LLM 侧列（工具与用户消息行没有 model 列）。
_MODEL_CONTRIBUTIONS = """
SELECT COALESCE(provider, '') AS provider, model AS model,
       session_id AS session_id, 1 AS llm_calls,
       prompt_tokens AS prompt_tokens, completion_tokens AS completion_tokens,
       cached_tokens AS cached_tokens, COALESCE(duration_ms, 0) AS llm_time_ms
FROM audit_llm_call WHERE {audit}
"""

#: 工具维度的**单行贡献**：只有工具侧列。
_TOOL_CONTRIBUTIONS = """
SELECT tool_name AS tool_name, session_id AS session_id, 1 AS tool_calls,
       CASE WHEN success = 0 THEN 1 ELSE 0 END AS tool_errors,
       COALESCE(duration_ms, 0) AS tool_time_ms
FROM audit_tool_call WHERE {audit}
"""

#: 不可归因的度量：工具 / 用户消息行没有 model 列，模型行没有工具名列。
_NOT_LLM_MEASURES = (
    "tool_calls",
    "tool_errors",
    "tool_time_ms",
    "user_messages",
    "human_messages",
)
_NOT_TOOL_MEASURES = (
    "llm_calls",
    "prompt_tokens",
    "completion_tokens",
    "cached_tokens",
    "llm_time_ms",
    "user_messages",
    "human_messages",
)

_BY_MODEL = f"""
SELECT provider, model,
       {_measure_columns(not_attributable=_NOT_LLM_MEASURES)}
FROM ({{model}}) GROUP BY provider, model
"""

_BY_TOOL = f"""
SELECT tool_name,
       {_measure_columns(not_attributable=_NOT_TOOL_MEASURES)}
FROM ({{tool}}) GROUP BY tool_name
"""

# ── 卷源（``usage_rollup``）：列名/列序与现算源逐列相同 ─────
# 窗口是 ``day`` 上的半开区间（同分桶的 ``substr(ts, 1, 10)``），``_scope_predicate(window)`` 原样拼在后面：
# ``session_id = ?`` / ``_SCOPE_TREE`` 递归闭包两态与现算源同形（``wing info <sid>`` since=all + tree 靠它）。

#: 会话（去重计数）与天维度的贡献流：``session_id`` 经 ``NULLIF`` 还原成 NULL
#: （空会话不计入 ``COUNT(DISTINCT)``、``by_session`` 跳过），与并集上的语义一致。
_ROLLUP_CONTRIBUTIONS = """
SELECT NULLIF(session_id, '') AS session_id, day AS day,
       llm_calls, tool_calls, tool_errors, user_messages, human_messages,
       prompt_tokens, completion_tokens, cached_tokens, llm_time_ms, tool_time_ms
FROM usage_rollup WHERE day >= ? AND day < ?{scope}
"""

#: 模型维度的卷源：只有**带 LLM 事实**的格（``llm_calls > 0``）。不能用 ``model <> ''``：``LLMUsage.model`` /
#: ``provider`` 可以是空串（provider 不报模型名），那样键与消息格同形，过滤列名会把整行丢掉（现算源给出一个桶）。
#: 按事实列过滤则与现算源同解——合并格里的 LLM 事实仍归 model 维度，消息事实不归它。
_ROLLUP_MODEL_CONTRIBUTIONS = """
SELECT provider, model, NULLIF(session_id, '') AS session_id, llm_calls,
       prompt_tokens, completion_tokens, cached_tokens, llm_time_ms
FROM usage_rollup WHERE day >= ? AND day < ?{scope} AND llm_calls > 0
"""

#: 工具维度的卷源：只有**带工具事实**的格（``tool_calls > 0``，同上）。
_ROLLUP_TOOL_CONTRIBUTIONS = """
SELECT tool_name, NULLIF(session_id, '') AS session_id, tool_calls, tool_errors,
       tool_time_ms
FROM usage_rollup WHERE day >= ? AND day < ?{scope} AND tool_calls > 0
"""

#: 卷上的「有记录的第一天」：主键以 ``day`` 开头，``MIN(day)`` 是一次索引端点扫。
_ROLLUP_EARLIEST_DAY = "SELECT MIN(day) AS day FROM usage_rollup"

#: 「有记录的第一天」的**现算**口径（只留作回退路径；卷路径用 :data:`_ROLLUP_EARLIEST_DAY`，同值见对拍单测）：
#: 审计流水最早的一天，无审计行 → NULL。只看流水——``session_catalog`` 是派生投影，不能把窗口往前拉。每个子查询走
#: ``ORDER BY ts_ms LIMIT 1`` 索引扫而非 ``MIN(substr(ts, 1, 10))`` 全表扫（每个 ``/api/usage`` 都走：44ms vs 0.0ms）。
_EARLIEST_DAY = (
    "SELECT MIN(d) AS day FROM ("
    "SELECT (SELECT substr(ts, 1, 10) FROM audit_llm_call"
    " ORDER BY ts_ms LIMIT 1) AS d"
    " UNION ALL SELECT (SELECT substr(ts, 1, 10) FROM audit_tool_call"
    " ORDER BY ts_ms LIMIT 1)"
    " UNION ALL SELECT (SELECT substr(ts, 1, 10) FROM audit_user_message"
    " WHERE tool_call_id IS NULL ORDER BY ts_ms LIMIT 1))"
)

#: 会话作用域的 404 判据 = 「这几张表里有没有它的任何一行」。表清单是唯一事实：
#: 绑定参数的个数由它派生（漏一张表就会静默把所有带会话的请求判成 404）。
_SCOPE_TABLES: tuple[str, ...] = (
    "session_catalog",
    "audit_llm_call",
    "audit_tool_call",
    "audit_user_message",
)

_SCOPE_EXISTS = "SELECT 1 FROM ({}) LIMIT 1".format(
    " UNION ALL ".join(
        f"SELECT 1 FROM {table} WHERE session_id = ?" for table in _SCOPE_TABLES
    )
)


@dataclass(frozen=True, slots=True)
class SessionBucket:
    """per-session 聚合的一行：会话 + 它的度量 + 目录事实。"""

    session_id: str
    measures: Measures
    parent_session_id: str | None
    workspace: str | None
    template_name: str | None


@dataclass(frozen=True, slots=True)
class ModelBucket:
    """``audit_llm_call`` 的一个 ``(provider, model)`` 桶。"""

    provider: str
    model: str
    measures: Measures


@dataclass(frozen=True, slots=True)
class ToolBucket:
    """``audit_tool_call`` 的一个工具桶。"""

    tool_name: str
    measures: Measures


def _count(value: Any) -> int:
    """``COUNT`` / ``SUM`` 的取值：真数值才算数（``bool`` 不是计数，NULL / 怪类型按 0）。

    与 ``cache_store._is_int`` 的差别只在 ``float``：那边读的是**存储列**（整数列里
    混进 REAL 就是坏行），这里读的是 ``SUM()`` 的结果——弱类型列里藏一个 REAL 会让
    整桶求和多出小数位，按 0 丢掉整桶比丢掉那个小数位更糟。
    """
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return 0
    return int(value)


def _text(value: Any) -> str | None:
    return value if isinstance(value, str) else None


def _measures(row: sqlite3.Row) -> Measures:
    """一行聚合 → :class:`Measures`（列名即字段名，见 ``_MEASURE_COLUMNS``）。

    键集取自 :data:`MEASURE_FIELDS`；新增度量还要同步 ``_contributions`` 的列
    与不可归因维度的零填充名单。
    """
    return Measures(**{name: _count(row[name]) for name in MEASURE_FIELDS})


def _ms_envelope(window: Window) -> tuple[int, int]:
    """``ts_ms`` 的宽松包络（本地日期边界 ± ``_TZ_GUARD_DAYS``）。"""
    low = datetime.combine(window.since, time.min) - timedelta(days=_TZ_GUARD_DAYS)
    high = datetime.combine(window.until + timedelta(days=1), time.min) + timedelta(
        days=_TZ_GUARD_DAYS
    )
    return int(low.timestamp() * 1000), int(high.timestamp() * 1000)


def _scope_predicate(window: Window) -> tuple[str, list[Any]]:
    """会话作用域谓词（无作用域 = 空串；``tree`` 时是递归闭包）。

    两条源共用同一份：``_SCOPE_ONE`` / ``_SCOPE_TREE`` 的列名都是 ``session_id``
    （``audit_*`` 与 ``usage_rollup`` 同名同义）。
    """
    if window.session_id is None:
        return "", []
    return (_SCOPE_TREE if window.tree else _SCOPE_ONE), [window.session_id]


def _day_bounds(window: Window) -> tuple[str, str]:
    """窗口的日期半开区间 ``[since, until + 1 天)``（ISO 文本，与 ``day`` 同形）。

    与现算源的 ``ts >= ? AND ts < ?`` 同一口径：``day`` 就是 ``substr(ts, 1, 10)``，
    ``'2026-12-15' < '2026-12-16'`` 覆盖整个 15 日、且不会把 16 日的行捞进来。
    """
    return window.since.isoformat(), (window.until + timedelta(days=1)).isoformat()


def _audit_predicate(window: Window) -> tuple[str, list[Any]]:
    """三张审计表的 ``WHERE`` 主体（列名三表一致：``ts`` / ``ts_ms`` / ``session_id``）。

    不筛 ``session_id IS NOT NULL``：无会话的调用行仍是真实调用（该进 ``llm_calls``
    与 token），只是进不了任何会话桶——``COUNT(DISTINCT session_id)`` 本来就忽略
    NULL，``by_session`` 再丢掉这类分组。
    """
    since, until_exclusive = _day_bounds(window)
    low, high = _ms_envelope(window)
    sql = "ts >= ? AND ts < ? AND ts_ms >= ? AND ts_ms < ?"
    params: list[Any] = [since, until_exclusive, low, high]
    scope, scope_params = _scope_predicate(window)
    return sql + scope, params + scope_params


def _contributions(window: Window) -> tuple[str, list[Any]]:
    """三张审计表 → 每行一条贡献向量（列名统一成度量名）的 ``UNION ALL``。

    摊平是同一条流上 ``COUNT(DISTINCT session_id)`` 的前提：``sessions`` 必须跨表
    去重（同一会话既调模型又用工具时，两次 ``COUNT(DISTINCT)`` 相加会翻倍）。
    定向答复行不进用量统计（会话去重与日期桶都不参与）——审计表保留两类行，
    用量只读 accepted 输入（``tool_call_id IS NULL``）。
    """
    where, params = _audit_predicate(window)
    sql = (
        "SELECT session_id AS session_id, substr(ts, 1, 10) AS day,"
        " 1 AS llm_calls, 0 AS tool_calls, 0 AS tool_errors, 0 AS user_messages,"
        " 0 AS human_messages, prompt_tokens AS prompt_tokens,"
        " completion_tokens AS completion_tokens,"
        " cached_tokens AS cached_tokens, COALESCE(duration_ms, 0) AS llm_time_ms,"
        " 0 AS tool_time_ms"
        f" FROM audit_llm_call WHERE {where}"
        " UNION ALL"
        " SELECT session_id, substr(ts, 1, 10), 0, 1,"
        " CASE WHEN success = 0 THEN 1 ELSE 0 END, 0, 0, 0, 0, 0, 0,"
        " COALESCE(duration_ms, 0)"
        f" FROM audit_tool_call WHERE {where}"
        " UNION ALL"
        " SELECT session_id, substr(ts, 1, 10), 0, 0, 0, 1,"
        " CASE WHEN sender_kind = 'user' THEN 1 ELSE 0 END,"
        " 0, 0, 0, 0, 0"
        f" FROM audit_user_message WHERE {where} AND tool_call_id IS NULL"
    )
    return sql, params * 3


@dataclass(frozen=True, slots=True)
class _Sources:
    """一次聚合读的三条**源**子查询 + 各自的位置绑定参数。

    卷源与现算源的列形状逐列相同（``contributions`` 12 列、``model`` 8 列、``tool``
    5 列），所以维度查询本身对两条源一视同仁。
    """

    contributions: tuple[str, list[Any]]
    model: tuple[str, list[Any]]
    tool: tuple[str, list[Any]]


def _rollup_sources(window: Window) -> _Sources:
    """卷源：``usage_rollup`` 上的三条子查询（``day`` 窗口 + 原样的作用域谓词）。"""
    since, until_exclusive = _day_bounds(window)
    scope, scope_params = _scope_predicate(window)
    params = [since, until_exclusive, *scope_params]

    def _one(sql: str) -> tuple[str, list[Any]]:
        return sql.format(scope=scope), list(params)

    return _Sources(
        contributions=_one(_ROLLUP_CONTRIBUTIONS),
        model=_one(_ROLLUP_MODEL_CONTRIBUTIONS),
        tool=_one(_ROLLUP_TOOL_CONTRIBUTIONS),
    )


def _live_sources(window: Window) -> _Sources:
    """现算源（卷没建起来时的回退，也是**对拍单测**的参照实现）。

    任何情况下都不返回全零：``ensure_usage_rollup()`` 为 False 时读的是这条路径。
    """
    where, params = _audit_predicate(window)
    return _Sources(
        contributions=_contributions(window),
        model=(_MODEL_CONTRIBUTIONS.format(audit=where), params),
        tool=(_TOOL_CONTRIBUTIONS.format(audit=where), params),
    )


class MetricsStore:
    """``audit_*`` / ``usage_rollup`` / ``session_catalog`` 的只读聚合（每次现读库，无缓存）。"""

    def __init__(self, database: Database | None = None) -> None:
        self._database = database if database is not None else get_database()
        # 「卷可用吗」在本实例（= 一次请求）内只问一次：`ensure_usage_rollup` 成功时
        # 是一条 meta 读（µs 级、幂等），但 ``built=0`` 且建不起来时每次问都要等一次
        # 写锁（诊断档 250 ms）——四个读方法各问一次就是四倍。
        self._rollup_ready: bool | None = None

    def database(self) -> Database:
        """本仓储读的那条连接（``database`` 参数只给测试 / 显式装配用）。"""
        return self._database

    def is_available(self) -> bool:
        """库可用吗（``wing.db`` 打不开时整条读路径降级为全零）。

        404 判据要用它：库降级时「读不到」不等于「不存在」，不能据此回 ``not_found``。
        """
        return self._database.ready

    def _rows(self, sql: str, params: list[Any] | tuple[Any, ...]) -> list[sqlite3.Row]:
        return self.database().query(
            sql, params, busy_timeout_ms=DIAGNOSTIC_BUSY_TIMEOUT_MS
        )

    def rollup_ready(self) -> bool:
        """卷可用吗（本实例内只问一次）。

        端点路径上唯一会写库的一次调用：卷没建好就现建一次。建不起来返回 ``False``，
        此后本实例的每次读都走现算源（``_live_sources``）——不会静默返回全零。
        """
        if self._rollup_ready is None:
            self._rollup_ready = ensure_usage_rollup(self._database)
        return self._rollup_ready

    def _sources(self, window: Window) -> _Sources:
        """本次读用哪套源：卷建好/建起来了就用卷，否则回退现算。"""
        if self.rollup_ready():
            return _rollup_sources(window)
        return _live_sources(window)

    # ── 读 ───────────────────────────────────────

    def totals(self, window: Window) -> Measures:
        """整段窗口的总量。"""
        sql, params = self._sources(window).contributions
        rows = self._rows(_TOTALS.format(contributions=sql), params)
        return _measures(rows[0]) if rows else Measures()

    def by_day(self, window: Window) -> dict[str, Measures]:
        """按天聚合（只含有数据的天；稠密化归 ``report``）。"""
        sql, params = self._sources(window).contributions
        return {
            day: _measures(row)
            for row in self._rows(_BY_DAY.format(contributions=sql), params)
            if (day := _text(row["day"])) is not None
        }

    def by_session(self, window: Window) -> list[SessionBucket]:
        """按会话聚合（脏行丢弃：``session_id`` 不是文本就无法归因）。"""
        sql, params = self._sources(window).contributions
        buckets: list[SessionBucket] = []
        for row in self._rows(_BY_SESSION.format(contributions=sql), params):
            session_id = _text(row["session_id"])
            if session_id is None:
                continue
            buckets.append(
                SessionBucket(
                    session_id=session_id,
                    measures=_measures(row),
                    parent_session_id=_text(row["parent_session_id"]),
                    workspace=_text(row["workspace"]),
                    template_name=_text(row["template_name"]),
                )
            )
        return buckets

    def by_origin(self, window: Window) -> tuple[Measures, Measures, Measures]:
        """从同一读快照取出 ``(me, agents, totals)``。"""
        sql, params = self._sources(window).contributions
        buckets = {
            row["is_agent"]: Measures(
                **{
                    name: (_count(row[f"high_{name}"]) << _SUM_BITS) + _count(row[name])
                    for name in MEASURE_FIELDS
                }
            )
            for row in self._rows(_BY_ORIGIN.format(contributions=sql), params * 2)
        }
        zero = Measures()
        return buckets.get(0, zero), buckets.get(1, zero), buckets.get(None, zero)

    def by_model(self, window: Window) -> list[ModelBucket]:
        """按 ``(provider, model)`` 聚合（``model`` 是调用名，provider 是承载它的那个）。"""
        sql, params = self._sources(window).model
        buckets: list[ModelBucket] = []
        for row in self._rows(_BY_MODEL.format(model=sql), params):
            model = _text(row["model"])
            if model is None:
                continue
            buckets.append(
                ModelBucket(
                    provider=_text(row["provider"]) or "",
                    model=model,
                    measures=_measures(row),
                )
            )
        return buckets

    def by_tool(self, window: Window) -> list[ToolBucket]:
        """按工具名聚合。"""
        sql, params = self._sources(window).tool
        buckets: list[ToolBucket] = []
        for row in self._rows(_BY_TOOL.format(tool=sql), params):
            tool_name = _text(row["tool_name"])
            if tool_name is None:
                continue
            buckets.append(ToolBucket(tool_name=tool_name, measures=_measures(row)))
        return buckets

    def earliest_day(self) -> str | None:
        """有记录的第一天（卷上 ``MIN(day)`` / 回退路径上三张 ``audit_*`` 的 ``MIN``）。

        两条源逐值相同（对拍单测钉住）：卷就是审计流水的投影，``day`` 与
        ``substr(ts, 1, 10)`` 是同一表达式。库为空 → ``None``。
        """
        sql = _ROLLUP_EARLIEST_DAY if self.rollup_ready() else _EARLIEST_DAY
        rows = self._rows(sql, ())
        return _text(rows[0]["day"]) if rows else None

    def has_usage_record(self, session_id: str) -> bool:
        """该 id 在统计口径上是否有任何痕迹（目录行**或**审计行）—— 404 判据。

        与 ``SessionManager.session_exists`` **不是同一个判据**：那边回答「这个会话
        现在能不能用」（内存 + 各 store + id 形状），这里回答「统计认识这个 id 吗」
        （只读库、不水合）。两边在归档会话与空会话上故意给出不同答案。
        """
        rows = self._rows(_SCOPE_EXISTS, (session_id,) * len(_SCOPE_TABLES))
        return bool(rows)
