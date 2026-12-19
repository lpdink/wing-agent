# wing/aside/__init__.py
"""wing/aside — 复用活上下文的一次性旁路调用（Aside）。

公共 API 经此 re-export：
    from wing.aside import AsideRunner, AsideSpec, AsideResult, btw_spec

分区：
``spec``（目的词 / 输入 / 结果 / 错误）· ``runner``（一次调用，无写能力）·
``prompts``（各 purpose 的尾消息构造）。会话绑定、事件、账本与生命周期的编排在
``wing.agent.aside.AsideChannel``——那里才允许知道「会话」。
"""

from .prompts import btw_spec, dream_spec
from .runner import AsideRunner
from .spec import (
    DELTA_KINDS,
    DELTA_REASONING,
    DELTA_TEXT,
    PURPOSE_BTW,
    PURPOSE_DREAM,
    AsideEmpty,
    AsideError,
    AsideInterrupted,
    AsideProtocolError,
    AsideResult,
    AsideSpec,
    DeltaKind,
    ledger_purpose,
)

__all__ = [
    "DELTA_KINDS",
    "DELTA_REASONING",
    "DELTA_TEXT",
    "PURPOSE_BTW",
    "PURPOSE_DREAM",
    "AsideEmpty",
    "AsideError",
    "AsideInterrupted",
    "AsideProtocolError",
    "AsideResult",
    "AsideRunner",
    "AsideSpec",
    "DeltaKind",
    "btw_spec",
    "dream_spec",
    "ledger_purpose",
]
