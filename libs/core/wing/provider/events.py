"""协议适配器与共享响应收口器之间的内部事件契约。"""

from __future__ import annotations

from dataclasses import dataclass
from typing import Literal, TypeAlias

BlockKind: TypeAlias = Literal["text", "thinking", "tool_use"]


@dataclass(frozen=True, slots=True)
class BlockStarted:
    """声明一个模型输出块及其协议元数据。"""

    index: int
    kind: BlockKind
    tool_id: str = ""
    tool_name: str = ""
    signature: str | None = None
    redacted: bool = False


@dataclass(frozen=True, slots=True)
class TextDelta:
    """正文或 thinking 的已解码增量。"""

    index: int
    text: str
    kind: Literal["text", "thinking"]


@dataclass(frozen=True, slots=True)
class ThinkingSignatureDelta:
    """thinking 块的签名增量。"""

    index: int
    signature: str


@dataclass(frozen=True, slots=True)
class ToolArgumentsDelta:
    """工具参数的原始 JSON 片段，不做 partial JSON 解析。"""

    index: int
    arguments: str


@dataclass(frozen=True, slots=True)
class BlockFinished:
    """声明一个块已经收口。"""

    index: int


@dataclass(frozen=True, slots=True)
class UsageSnapshot:
    """上游当前报告的 usage 快照。"""

    prompt_tokens: int = 0
    completion_tokens: int = 0
    cached_tokens: int = 0
    request_id: str = ""


@dataclass(frozen=True, slots=True)
class GenerationFinished:
    """声明一次生成正常结束。"""

    stop_reason: str | None = None
    empty: bool = False


@dataclass(frozen=True, slots=True)
class ProviderFailure:
    """一次 Provider 尝试的失败事实。重试仍由 with_retry 拥有。"""

    error_class: str
    message: str
    request_id: str = ""


ProviderEvent: TypeAlias = (
    BlockStarted
    | TextDelta
    | ThinkingSignatureDelta
    | ToolArgumentsDelta
    | BlockFinished
    | UsageSnapshot
    | GenerationFinished
    | ProviderFailure
)
