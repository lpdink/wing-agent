"""wing/audit/recorder.py — 将事件与定向 Ask 答复追加到 ``audit_*`` 表。

网关在专用线程批量追加审计事实，使用事实发生时的时间戳。数据库降级与迁移由 ``wing.db`` 处理。

用量口径的三条（LLM 调用 / 真实执行的工具调用 / accepted 用户消息）在**同一个事务**里
跟着一行 ``usage_rollup`` 的 upsert（``wing/metrics/usage_rollup.py``）——卷是审计流水的
派生投影，正常情况下两者同生共死（不变量：卷的度量和 == 审计行数，见
``tests/test_usage_rollup.py``）。异常时**事实源优先**：卷写不进去就把审计行补写上去
（见 :func:`wing.audit.writer.write_batch`），卷少算由下一次重建补回。
**加新的审计写入方必须同事务维护卷**。

不变量：
  - ``ToolCallResultEvent.duration_ms is None`` = 未真实执行（中断合成 / 参数非法 /
    未知工具短路），**不写行**——与会话用量账本 ``UsageTracker.record_tool_call``
    同口径：那不是一次执行。卷的 upsert 因此在早退**之后**（合成结果也不进卷）。
  - 无 ``session_id`` 的压缩 / 用户消息事件不写行（两列都是 NOT NULL，且会话无关的
    事实无法归因）。
  - ``record_user_message(..., tool_call_id=...)`` 是成功投递的**定向 Ask 答复**：审计
    照写，但用量口径不收（读侧 ``tool_call_id IS NULL``、卷也只在它为 NULL 时写）。
  - ``audit_compaction`` 不在用量口径里（不写卷）。
  - 任何异常都在本层兜住（``wing.db`` 已降级 + 这里第二道网）：审计失败绝不影响 agent。
"""

from __future__ import annotations

from datetime import datetime
from typing import Any

from wing.audit.writer import AuditRow, AuditWriter, write_batch
from wing.common.logger import log
from wing.db import Database, get_database
from wing.event import (
    CompactDoneEvent,
    LLMCallMetricsEvent,
    ToolCallResultEvent,
    UserMessageAcceptedEvent,
    WingEvent,
)
from wing.metrics.usage_rollup import (
    UPSERT_LLM_CALL,
    UPSERT_TOOL_CALL,
    UPSERT_USER_MESSAGE,
)
from wing.schema import MessageSender

_INSERT_LLM_CALL = """
INSERT INTO audit_llm_call (
    ts_ms, ts, session_id, request_id, model, provider,
    prompt_tokens, completion_tokens, cached_tokens,
    first_chunk_rt_ms, tokens_per_sec, duration_ms, stop_reason
) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
"""

_INSERT_TOOL_CALL = """
INSERT INTO audit_tool_call (
    ts_ms, ts, session_id, request_id, tool_name, tool_call_id, success, duration_ms
) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
"""

_INSERT_COMPACTION = """
INSERT INTO audit_compaction (
    ts_ms, ts, session_id, model, original_tokens, compressed_tokens
) VALUES (?, ?, ?, ?, ?, ?)
"""

_INSERT_USER_MESSAGE = """
INSERT INTO audit_user_message (
    ts_ms, ts, session_id, origin_session_id, sender_kind, tool_call_id
) VALUES (?, ?, ?, ?, ?, ?)
"""


def _stamp(created_at: datetime) -> tuple[int, str]:
    """事实发生的时刻，保存为 epoch 毫秒与本地 ISO 时间。"""
    return int(created_at.timestamp() * 1000), created_at.isoformat()


class AuditRecorder:
    """将 EventBus 事件和成功投递的定向答复写入 ``wing.db``。

    ``database`` 缺省时每次写入现取进程单例 ``get_database()``——``reset_database()``
    之后的状态切换对已订阅的记录器透明（测试隔离依赖这一点）。
    """

    def __init__(self, database: Database | None = None) -> None:
        self._database = database
        self._writer: AuditWriter | None = None

    def start(self) -> None:
        """网关 lifespan 启动批写，独立使用时仍同步写入。"""
        if self._writer is None:
            self._writer = AuditWriter(self._db)

    def flush(self) -> None:
        writer = self._writer
        if writer is not None:
            writer.flush()

    def stop(self) -> None:
        if self._writer is not None:
            self._writer.close()
            self._writer = None

    def on_event(self, event: WingEvent) -> None:
        try:
            if isinstance(event, LLMCallMetricsEvent):
                self._record_llm_call(event)
            elif isinstance(event, ToolCallResultEvent):
                self._record_tool_call(event)
            elif isinstance(event, CompactDoneEvent):
                self._record_compaction(event)
            elif isinstance(event, UserMessageAcceptedEvent):
                self.record_user_message(
                    event.session_id,
                    created_at=event.created_at,
                    origin_session_id=event.origin_session_id,
                    sender=event.sender,
                )
        except Exception as exc:  # 兜底：审计失败不影响 agent
            log.error(f"audit: failed to record {type(event).__name__}: {exc!r}")

    def _append(
        self,
        sql: str,
        params: tuple[Any, ...],
        rollup: tuple[str, tuple[Any, ...]] | None = None,
    ) -> None:
        row = AuditRow(sql, params, rollup)
        writer = self._writer
        if writer is None:
            write_batch(self._db(), [row])
        else:
            writer.submit(row)

    def _record_llm_call(self, event: LLMCallMetricsEvent) -> None:
        ts_ms, ts = _stamp(event.created_at)
        self._append(
            _INSERT_LLM_CALL,
            (
                ts_ms,
                ts,
                event.session_id,
                event.request_id,
                event.model,
                event.provider,
                event.prompt_tokens,
                event.completion_tokens,
                event.cached_tokens,
                event.first_chunk_rt_ms,
                event.tokens_per_sec,
                event.duration_ms,
                event.stop_reason,
            ),
            rollup=(
                UPSERT_LLM_CALL,
                (
                    ts,
                    event.session_id,
                    event.provider,
                    event.model,
                    event.prompt_tokens,
                    event.completion_tokens,
                    event.cached_tokens,
                    event.duration_ms,
                ),
            ),
        )

    def _record_tool_call(self, event: ToolCallResultEvent) -> None:
        if event.duration_ms is None:
            return
        ts_ms, ts = _stamp(event.created_at)
        self._append(
            _INSERT_TOOL_CALL,
            (
                ts_ms,
                ts,
                event.session_id,
                event.request_id,
                event.tool_name,
                event.tool_call_id,
                1 if event.tool_success else 0,
                event.duration_ms,
            ),
            rollup=(
                UPSERT_TOOL_CALL,
                (
                    ts,
                    event.session_id,
                    event.tool_name,
                    0 if event.tool_success else 1,
                    event.duration_ms,
                ),
            ),
        )

    def _record_compaction(self, event: CompactDoneEvent) -> None:
        if not event.session_id:
            return
        ts_ms, ts = _stamp(event.created_at)
        self._append(
            _INSERT_COMPACTION,
            (
                ts_ms,
                ts,
                event.session_id,
                event.model,
                event.original_tokens,
                event.compressed_tokens,
            ),
        )

    def record_user_message(
        self,
        session_id: str | None,
        *,
        created_at: datetime,
        origin_session_id: str | None,
        sender: MessageSender | None,
        tool_call_id: str | None = None,
    ) -> None:
        """记录一条 accepted 输入或成功投递的定向 Ask 答复。

        两条审计行（``tool_call_id`` 区分）都写；卷只收用量口径里的那一条——
        ``tool_call_id is None``（定向答复今天就不进用量，与读侧的
        ``AND tool_call_id IS NULL`` 同一个 gate）。
        """
        if not session_id:
            return
        try:
            ts_ms, ts = _stamp(created_at)
            self._append(
                _INSERT_USER_MESSAGE,
                (ts_ms, ts, session_id, origin_session_id, sender, tool_call_id),
                # 定向 Ask 答复（带 tool_call_id）不进用量口径：审计照写，卷不写
                # （与读侧的 `AND tool_call_id IS NULL` 同一个 gate）。
                rollup=(
                    (
                        UPSERT_USER_MESSAGE,
                        (ts, session_id, 1 if sender == "user" else 0),
                    )
                    if tool_call_id is None
                    else None
                ),
            )
        except Exception as exc:
            log.error(f"audit: failed to record user message for {session_id}: {exc!r}")

    # ── 内部 ─────────────────────────────────────

    def _db(self) -> Database:
        return self._database if self._database is not None else get_database()
