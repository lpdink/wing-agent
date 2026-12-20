"""OpenAI 流式适配器的扩展点。

响应状态和领域结果由 ``ResponseAssembler`` 拥有。OpenAI provider 只负责把
上游 SSE 载荷翻译成内部事件。
"""

from __future__ import annotations


class _StreamMixin:
    """OpenAI provider 的协议扩展混入点。"""
