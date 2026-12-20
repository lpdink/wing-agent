"""OpenAI 兼容协议 Provider。

稳定入口是 ``OpenAICompatProvider``。请求序列化由 ``serialize`` 负责，SSE
载荷翻译和请求泵由 ``provider`` 负责，领域结果统一由共享 assembler 收口。
"""

from __future__ import annotations

from .provider import OpenAICompatProvider

__all__ = ["OpenAICompatProvider"]
