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

#: ``aside_delta.kind`` 的封闭词表：正文 / 思考（构造这两个值都用它们）。
ASIDE_DELTA_TEXT = "text"
ASIDE_DELTA_REASONING = "reasoning"
ASIDE_DELTA_KINDS = (ASIDE_DELTA_TEXT, ASIDE_DELTA_REASONING)

AsideDeltaKind = Literal["text", "reasoning"]
"""通道类型（`kind` 的取值域，与上面两个常量同一组值——`test_aside.py` 钉住相等）。
未知值 / 空串 / 缺字段一律解码失败：事件与客户端镜像同批发布，没有兜底分支。"""


class AsideStartedEvent(WingEvent):
    """受理信号：其它订阅者据此知道「有个旁路在跑」。"""

    type: Literal["aside_started"] = "aside_started"
    persist: ClassVar[bool] = False
    purpose: str = ""


class AsideDeltaEvent(WingEvent):
    """流式增量：``kind`` 说明这一段是正文还是思考。

    观感面：`aside_done.content` / `aside_done.reasoning_content` 才是权威副本（漏帧 /
    断流时用它们对账）。reasoning 让等待答案的卡片有东西可显示（最近 2 行）而不是干等：
    两条流在不同时刻到达，客户端按 ``kind`` 分流。

    ``kind`` **必填**且是封闭词表（[`AsideDeltaKind`]）：事件与客户端镜像同批发布。
    """

    type: Literal["aside_delta"] = "aside_delta"
    persist: ClassVar[bool] = False
    purpose: str = ""
    kind: AsideDeltaKind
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
    "ASIDE_DELTA_KINDS",
    "ASIDE_DELTA_REASONING",
    "ASIDE_DELTA_TEXT",
    "AsideDeltaEvent",
    "AsideDeltaKind",
    "AsideDoneEvent",
    "AsideFailedEvent",
    "AsideStartedEvent",
]
