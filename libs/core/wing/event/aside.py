# wing/event/aside.py
"""旁路调用（Aside）事件——全部 ``persist=False``。

旁路在会话里没有身份：事件只广播、永不重放（不进 history、不进 `get_active_events`）。
客户端按自己发起的 `request_id` 认领（`set_request_context` 注入）；另一个订阅者看到
不认识的 id 直接忽略即可。`aside_started` 不带用户原文（隐私面）。

字段与语义的冻结形状见任务约定的 wire 契约：`purpose` 目前恒为 ``"btw"``；
`tools_ignored` 是模型试图调用、被丢弃的工具名（**永不执行**）；`cache_verdict` 取缓存
账本的判定词表（空串 = 未记账 / 探针关闭）。
"""

from __future__ import annotations

from typing import ClassVar, Literal

from pydantic import Field

from .base import WingEvent


class AsideStartedEvent(WingEvent):
    """受理信号：其它订阅者据此知道「有个旁路在跑」。"""

    type: Literal["aside_started"] = "aside_started"
    persist: ClassVar[bool] = False
    purpose: str = ""


class AsideDeltaEvent(WingEvent):
    """流式正文增量（只流正文，不流 reasoning）。

    观感面：`aside_done.content` 才是权威全文（漏帧 / 断流时用它对账）。
    """

    type: Literal["aside_delta"] = "aside_delta"
    persist: ClassVar[bool] = False
    purpose: str = ""
    content: str = ""


class AsideDoneEvent(WingEvent):
    """旁路终局（正文的权威副本 + 用量 + 被丢弃的工具调用 + 缓存归因）。"""

    type: Literal["aside_done"] = "aside_done"
    persist: ClassVar[bool] = False
    purpose: str = ""
    content: str = ""
    reasoning_content: str | None = None
    stop_reason: str | None = None
    prompt_tokens: int = 0
    completion_tokens: int = 0
    cached_tokens: int = 0
    tools_ignored: list[str] = Field(default_factory=list)
    cache_expected_tokens: int | None = None
    """理论可命中 token（没有参照时为 None）。"""
    cache_verdict: str = ""
    """缓存判定词表（空串 = 未记账 / 探针关闭）。"""
    duration_ms: int = 0
    model: str = ""


class AsideFailedEvent(WingEvent):
    """失败可见（空响应 / 上游错误 / 被打断）——旁路绝不给静默空答案。"""

    type: Literal["aside_failed"] = "aside_failed"
    persist: ClassVar[bool] = False
    purpose: str = ""
    message: str = ""


__all__ = [
    "AsideDeltaEvent",
    "AsideDoneEvent",
    "AsideFailedEvent",
    "AsideStartedEvent",
]
