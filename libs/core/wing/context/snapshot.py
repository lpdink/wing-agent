# wing/context/snapshot.py
"""RequestSnapshot —— 一次模型调用的请求前缀（唯一形态）。

两条路径共用它：主调用（`ContextManager.get_messages_for_llm`）与旁路调用
（`wing.aside`）。前缀只在这里成型，任何「再拼一份 system + 窗口 + 工具声明」的
代码都是第二份事实——迟早与主路径漂移，漂移即缓存碎裂且无人发现。
"""

from __future__ import annotations

from dataclasses import dataclass

from wing.schema import CachePart, Message, Tool


@dataclass(frozen=True)
class RequestSnapshot:
    """某一时刻请求前缀的冻结快照。

    取到之后主链怎么变都与它无关——它回答的是「此刻的上下文」。

    - ``messages``：``system`` + 活跃窗口（只读视图，不复制消息）；
    - ``tools``：声明集（缓存身份来源，不是可执行集）；
    - ``cache_parts``：system 侧分段（缓存账本探针的输入；探针关闭时为空元组）。
    """

    messages: tuple[Message, ...]
    tools: tuple[Tool, ...]
    cache_parts: tuple[CachePart, ...]

    def extend(self, tail: Message) -> list[Message]:
        """唯一允许的差异：尾部追加（返回新列表，快照本身不变）。"""
        return [*self.messages, tail]


__all__ = ["RequestSnapshot"]
