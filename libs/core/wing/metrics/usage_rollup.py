# wing/metrics/usage_rollup.py — 用量卷（``usage_rollup``）的写侧：回填 + upsert 常量
"""``usage_rollup`` 是**审计流水的派生投影**（事实源是三张 ``audit_*`` 表，本表可随时重建）。

粒度 ``(day, session_id, provider, model, tool_name)``：一格 = 「某天某会话的某模型调用」
（``tool_name=''``）/「某工具调用」（``provider=model=''``）/「用户消息」（三列全 ``''``）。
与调用次数无关——20.8 万行流水只折成 5.7k 行，所以按窗口聚合的成本不随库龄线性涨。

写侧只有两处（与 ``audit/recorder.py`` 是审计表的**唯一**写入方同一前提）：

- :data:`UPSERT_LLM_CALL` / :data:`UPSERT_TOOL_CALL` / :data:`UPSERT_USER_MESSAGE`——
  由 ``audit/recorder.py`` 在**同一个事务**里跟着审计行发（一格一行，冲突则累加）。
  **加新的审计写入方必须同事务维护卷**（否则卷少算，且只在下一次重建时才暴露）。
- :func:`ensure_usage_rollup`——``built != 1`` 时从三张审计表重建（网关启动后的后台
  job + 读侧兜底，见 ``wing.background.usage_rollup`` 与 ``metrics/report.py``）。

失败语义（读侧的红线）：``ensure_usage_rollup`` 返回 ``False``（库降级 / 拿不到写锁 /
事务没提交）时，``wing.metrics.store`` **回退到现算路径**——任何情况下都不返回全零。
失败同时留一行 WARNING + ``record_error("db", "usage_rollup_build_failed")``。

**回填期间门面锁被整段持有**：`Database.transaction()` 在整个 with 块里握着进程级的
`_lock`（SQLite 也只有一条写连接、一把写锁）——所以重建期间同进程其它线程的 DB 访问
（含事件循环线程上的审计写入）会排队等它跑完。`to_thread` 只是不让**调用线程**干等，
不等于不阻塞事件循环。这正是它只在 ``built=0`` 的那一次发生的原因：后台 job 在启动后
15 s 触发（不占首屏），读侧每实例只问一次（见 ``MetricsStore.rollup_ready``），此后
``built=1`` 短路成一条 meta 读。今天的实测：温 ~90 ms / 冷 ~0.55 s（700 MB 库）。

空值口径：源表可空的 ``session_id`` / ``provider`` 落 ``''``（``COALESCE``；DDL 是
NOT NULL，裸插 NULL 会炸）；``sender_kind`` 可空 → ``CASE WHEN sender_kind='user'``
（NULL → 0），与读侧现算路径同一表达式。``''`` 因此读作「无会话」（``''`` 不是合法
session id，两种写法在卷里同格）。

本模块只 import ``wing.db`` / logger / telemetry（不 import ``wing.audit``：recorder
才是写侧调用方，方向是 audit → metrics）。
"""

from __future__ import annotations

from wing.common.logger import log
from wing.db import DIAGNOSTIC_BUSY_TIMEOUT_MS, Database, get_database
from wing.telemetry.errors import record_error

# ── 写侧 upsert（audit/recorder.py 在同一事务里跟着审计行发）──────────

#: LLM 格：``tool_name=''``；``session_id`` / ``provider`` 源列可空 → ``COALESCE``。
UPSERT_LLM_CALL = """
INSERT INTO usage_rollup (
    day, session_id, provider, model, tool_name, llm_calls,
    prompt_tokens, completion_tokens, cached_tokens, llm_time_ms
) VALUES (substr(?, 1, 10), COALESCE(?, ''), COALESCE(?, ''), ?, '', 1, ?, ?, ?, ?)
ON CONFLICT(day, session_id, provider, model, tool_name) DO UPDATE SET
    llm_calls = llm_calls + 1,
    prompt_tokens = prompt_tokens + excluded.prompt_tokens,
    completion_tokens = completion_tokens + excluded.completion_tokens,
    cached_tokens = cached_tokens + excluded.cached_tokens,
    llm_time_ms = llm_time_ms + excluded.llm_time_ms
"""

#: 工具格：``provider=model=''``、``tool_name=?``（调用方只在真实执行后发）。
UPSERT_TOOL_CALL = """
INSERT INTO usage_rollup (
    day, session_id, provider, model, tool_name, tool_calls, tool_errors, tool_time_ms
) VALUES (substr(?, 1, 10), COALESCE(?, ''), '', '', ?, 1, ?, ?)
ON CONFLICT(day, session_id, provider, model, tool_name) DO UPDATE SET
    tool_calls = tool_calls + 1,
    tool_errors = tool_errors + excluded.tool_errors,
    tool_time_ms = tool_time_ms + excluded.tool_time_ms
"""

#: 消息格：三列全 ``''``（调用方只在 ``tool_call_id IS NULL`` 时发——定向 Ask 答复
#: 今天就不进用量口径，与读侧 ``AND tool_call_id IS NULL`` 同一个 gate）。
UPSERT_USER_MESSAGE = """
INSERT INTO usage_rollup (
    day, session_id, provider, model, tool_name, user_messages, human_messages
) VALUES (substr(?, 1, 10), COALESCE(?, ''), '', '', '', 1, ?)
ON CONFLICT(day, session_id, provider, model, tool_name) DO UPDATE SET
    user_messages = user_messages + 1,
    human_messages = human_messages + excluded.human_messages
"""

# ── 回填（三张审计表 → 卷）────────────────────────────────────
#
# 三条语句与上面的 upsert 同一口径（同一列 → 同一度量），差别只是从「一条事件」
# 变成「全表按格分组」。回填前 :data:`_CLEAR_ROLLUP` 先把卷清空：审计流水是事实源，
# 写侧 upsert 出来的那部分行会被重建覆盖——**叠加**会让同一条事实算两遍。
#
# `ON CONFLICT ... DO UPDATE SET x = x + excluded.x` 与 upsert 同形：一条 ``model``/``provider``
# 为空的 LLM 行（或 ``tool_name`` 为空的工具行）与消息格同键，写侧会把它们累加进同一格，
# 回填也必须合并——否则这里撞主键、整笔回滚，`built` 永远置不上（确定性失败）。

_BACKFILL_LLM_CALL = """
INSERT INTO usage_rollup (
    day, session_id, provider, model, tool_name, llm_calls,
    prompt_tokens, completion_tokens, cached_tokens, llm_time_ms
)
SELECT substr(ts, 1, 10), COALESCE(session_id, ''), COALESCE(provider, ''), model, '',
       COUNT(*), SUM(prompt_tokens), SUM(completion_tokens), SUM(cached_tokens),
       SUM(COALESCE(duration_ms, 0))
FROM audit_llm_call
GROUP BY substr(ts, 1, 10), COALESCE(session_id, ''), COALESCE(provider, ''), model
ON CONFLICT(day, session_id, provider, model, tool_name) DO UPDATE SET
    llm_calls = llm_calls + excluded.llm_calls,
    prompt_tokens = prompt_tokens + excluded.prompt_tokens,
    completion_tokens = completion_tokens + excluded.completion_tokens,
    cached_tokens = cached_tokens + excluded.cached_tokens,
    llm_time_ms = llm_time_ms + excluded.llm_time_ms
"""

_BACKFILL_TOOL_CALL = """
INSERT INTO usage_rollup (
    day, session_id, provider, model, tool_name, tool_calls, tool_errors, tool_time_ms
)
SELECT substr(ts, 1, 10), COALESCE(session_id, ''), '', '', tool_name,
       COUNT(*), SUM(CASE WHEN success = 0 THEN 1 ELSE 0 END),
       SUM(COALESCE(duration_ms, 0))
FROM audit_tool_call
GROUP BY substr(ts, 1, 10), COALESCE(session_id, ''), tool_name
ON CONFLICT(day, session_id, provider, model, tool_name) DO UPDATE SET
    tool_calls = tool_calls + excluded.tool_calls,
    tool_errors = tool_errors + excluded.tool_errors,
    tool_time_ms = tool_time_ms + excluded.tool_time_ms
"""

_BACKFILL_USER_MESSAGE = """
INSERT INTO usage_rollup (
    day, session_id, provider, model, tool_name, user_messages, human_messages
)
SELECT substr(ts, 1, 10), COALESCE(session_id, ''), '', '', '',
       COUNT(*), SUM(CASE WHEN sender_kind = 'user' THEN 1 ELSE 0 END)
FROM audit_user_message
WHERE tool_call_id IS NULL
GROUP BY substr(ts, 1, 10), COALESCE(session_id, '')
ON CONFLICT(day, session_id, provider, model, tool_name) DO UPDATE SET
    user_messages = user_messages + excluded.user_messages,
    human_messages = human_messages + excluded.human_messages
"""

_BACKFILL: tuple[str, ...] = (
    _BACKFILL_LLM_CALL,
    _BACKFILL_TOOL_CALL,
    _BACKFILL_USER_MESSAGE,
)

_CLEAR_ROLLUP = "DELETE FROM usage_rollup"
_BUILT = "SELECT built FROM usage_rollup_meta WHERE id = 1"
_MARK_BUILT = "INSERT OR REPLACE INTO usage_rollup_meta (id, built) VALUES (1, 1)"


def _built(database: Database) -> bool:
    """卷建好了吗（``built == 1``）。

    表还不存在（迁移没跑成）/ 库降级 → 当作「没建」：``Database.query`` 自己吞异常
    返回空列表，这里再兜一层裸异常——一条 meta 读不该把 ``/api/usage`` 打成 500，
    后面的 :func:`ensure_usage_rollup` 事务分支会给出权威答案（拿不到就是回退现算）。

    等锁上限收紧到诊断档（与 ``MetricsStore._rows`` 同一条纪律）：这是每个读方法都
    会走的一次查询，不该把门面锁按住稳态的 5 秒。
    """
    try:
        rows = database.query(_BUILT, busy_timeout_ms=DIAGNOSTIC_BUSY_TIMEOUT_MS)
    except Exception as exc:  # pragma: no cover - query 自己就吞异常，这里是第二道网
        log.warning(f"usage_rollup: cannot read meta: {exc!r}")
        return False
    return bool(rows) and rows[0]["built"] == 1


def _build_failed(reason: str) -> None:
    """回填没成：留一行 WARNING + 一个计数（读侧会回退现算，不会静默全零）。"""
    log.warning(f"usage_rollup: build failed ({reason}) — using live aggregation")
    record_error("db", "usage_rollup_build_failed")


def ensure_usage_rollup(
    database: Database | None = None, *, force: bool = False
) -> bool:
    """卷可用吗；不可用（或 ``force``）就从三张审计表重建一次。

    幂等：``built == 1`` 时只读一条 meta（µs 级）直接返回 ``True``——所以每个读
    方法都可以无脑调它（`MetricsStore` 还会把答案缓存在实例上，一次请求只问一次）。
    ``force=True`` 跳过这条短路（重建 = 先清空再回填，结果逐值相同，见
    ``test_usage_rollup.py``）。

    等锁上限收紧到诊断档：拿不到写锁时宁可这次不建（读侧回退现算、后台 job 明天
    再来），也不要把进程级的库门面锁按住 5 秒。回填本身（温 ~90 ms / 冷 ~0.55 s）
    在事务里持锁——重建期间同进程其它线程的 DB 访问（含事件循环线程上的审计写入）
    会排队，所以它只在 ``built=0`` 的那一次发生（后台 job 在启动后 15 s 触发 +
    读侧每实例只问一次，见模块头）。

    Returns:
        ``True`` = 卷已建好且提交了（读侧可以读卷）；``False`` = 没建起来（库降级 /
        拿不到写锁 / 事务回滚）→ **调用方必须回退到现算路径**，不许返回全零。
    """
    db = database if database is not None else get_database()
    if not force and _built(db):
        return True
    with db.transaction(busy_timeout_ms=DIAGNOSTIC_BUSY_TIMEOUT_MS) as txn:
        if not txn.live:
            # 库降级，或 BEGIN IMMEDIATE 没开起来：块内语句会退化成逐条自动提交
            # （半份卷 + 没置位 = 读侧拿到一份少算的卷），所以一行都不发。
            _build_failed("transaction not live")
            return False
        db.execute(_CLEAR_ROLLUP)
        for sql in _BACKFILL:
            db.execute(sql)
        db.execute(_MARK_BUILT)
    if not txn.committed:
        # 块内任一语句失败 / COMMIT 失败都会走到这里：卷没有建成，`built` 也没置位。
        _build_failed("rolled back")
        return False
    log.info("usage_rollup: rebuilt from audit rows")
    return True
