"""wing/audit/recorder.py — 将事件与定向 Ask 答复追加到 ``audit_*`` 表。

每条审计事实一次 INSERT（同步、自动提交、微秒级），不再有「读整份 JSON → 聚合 → 重写」
的写放大。记录器只做分发与取值，落库语义（降级 / 迁移）全在 ``wing.db``。

不变量：
  - ``ToolCallResultEvent.duration_ms is None`` = 未真实执行（中断合成 / 参数非法 /
    未知工具短路），**不写行**——与会话用量账本 ``UsageTracker.record_tool_call``
    同口径：那不是一次执行。
  - 无 ``session_id`` 的压缩 / 用户消息事件不写行（两列都是 NOT NULL，且会话无关的
    事实无法归因）。
  - 任何异常都在本层兜住（``wing.db`` 已降级 + 这里第二道网）：审计失败绝不影响 agent。
"""

from __future__ import annotations

from datetime import datetime

from wing.common.logger import log
from wing.db import Database, get_database
from wing.event import (
    CompactDoneEvent,
    LLMCallMetricsEvent,
    ToolCallResultEvent,
    UserMessageAcceptedEvent,
    WingEvent,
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
    """EventBus 订阅者：按事件类型把一行行事实写进 ``wing.db``。

    ``database`` 缺省时每条事件现取进程单例 ``get_database()``——``reset_database()``
    之后的状态切换对已订阅的记录器透明（测试隔离依赖这一点）。
    """

    def __init__(self, database: Database | None = None) -> None:
        self._database = database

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

    def _record_llm_call(self, event: LLMCallMetricsEvent) -> None:
        ts_ms, ts = _stamp(event.created_at)
        self._db().execute(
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
        )

    def _record_tool_call(self, event: ToolCallResultEvent) -> None:
        if event.duration_ms is None:
            return
        ts_ms, ts = _stamp(event.created_at)
        self._db().execute(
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
        )

    def _record_compaction(self, event: CompactDoneEvent) -> None:
        if not event.session_id:
            return
        ts_ms, ts = _stamp(event.created_at)
        self._db().execute(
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
        """记录一条 accepted 输入或成功投递的定向 Ask 答复。"""
        if not session_id:
            return
        try:
            ts_ms, ts = _stamp(created_at)
            self._db().execute(
                _INSERT_USER_MESSAGE,
                (ts_ms, ts, session_id, origin_session_id, sender, tool_call_id),
            )
        except Exception as exc:
            log.error(f"audit: failed to record user message for {session_id}: {exc!r}")

    # ── 内部 ─────────────────────────────────────

    def _db(self) -> Database:
        return self._database if self._database is not None else get_database()
