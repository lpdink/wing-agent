# wing/aside/spec.py
"""Aside 的领域类型：目的词、输入（尾消息）、结果、错误。

Aside = 当前请求前缀的冻结快照 + 一条追加的尾消息 → 恰好一次模型调用。
它在会话里**没有身份**：不进链、不进 metadata、不改状态、不执行工具；只返回一个值，
把值写到哪里是调用方的第二个动作。
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import Final, Literal

from wing.schema import CacheObservation, LLMUsage, Message
from wing.schema.cache import PURPOSE_ASIDE

PURPOSE_BTW = "btw"
"""`/btw` 的 purpose 词（事件与账本共用）。"""

PURPOSE_DREAM = "dream"

DELTA_TEXT: Final = "text"
DELTA_REASONING: Final = "reasoning"
DELTA_KINDS = (DELTA_TEXT, DELTA_REASONING)
DeltaKind = Literal["text", "reasoning"]
"""增量通道词表（wire 契约的 ``aside_delta.kind``）与它的类型。

旁路叶子**不 import 事件层**（R7：它只允许 schema / common / provider / 快照），所以
机制在这里给自己的两个通道命名；事件层在 ``wing/event/aside.py`` 声明同一组值，channel
原样透传。两边相等由 ``test_aside.py`` 钉住，改一边就红。
"""


def ledger_purpose(purpose: str) -> str:
    """账本行的 purpose：``aside:<purpose>``（旁路叶子与请求链的区分面）。"""
    return f"{PURPOSE_ASIDE}:{purpose}"


@dataclass(frozen=True)
class AsideSpec:
    """一次旁路调用的输入。

    ``tail`` 必须是一条 **user** 消息：system 只能在前，插中间 / 再加一条 system 都会
    让前缀不再是主调用的前缀（碎缓存）。「恰好一条」由类型表达，不是约定。
    """

    purpose: str
    tail: Message

    def __post_init__(self) -> None:
        if self.tail.role != "user":
            raise ValueError(
                f"AsideSpec.tail must be a user message, got role={self.tail.role!r}"
            )


@dataclass(frozen=True)
class AsideResult:
    """一次旁路调用的结果（只读值，不含任何写口）。

    ``tools_ignored``：模型试图调用、被丢弃的工具名——**永不执行**。
    ``cache``：本次调用的缓存账本归因（None = 未记账 / 探针关闭）。
    """

    purpose: str
    content: str
    reasoning_content: str | None
    usage: LLMUsage
    stop_reason: str | None
    tools_ignored: tuple[str, ...]
    cache: CacheObservation | None
    model: str
    provider: str
    duration_ms: int
    tool_attempted: bool = False
    """Includes unusable tool blocks observed by the provider during a Dream."""


class AsideError(RuntimeError):
    """旁路调用失败（网关映射成 500：上游失败 / 空响应 / 流未闭合）。"""


class AsideEmpty(AsideError):
    """模型没给出正文（空响应，或只吐了工具调用）。"""


class AsideProtocolError(AsideError):
    """流未正常结束：provider 没有产出权威 `content_blocks`（与主 turn 同一判据）。"""


class AsideInterrupted(AsideError):
    """等待期间旁路被 interrupt / shutdown 取消（网关映射成 409）。"""


__all__ = [
    "DELTA_KINDS",
    "DELTA_REASONING",
    "DELTA_TEXT",
    "DeltaKind",
    "PURPOSE_BTW",
    "PURPOSE_DREAM",
    "AsideEmpty",
    "AsideError",
    "AsideInterrupted",
    "AsideProtocolError",
    "AsideResult",
    "AsideSpec",
    "ledger_purpose",
]
