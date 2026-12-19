# wing/agent/tool_context.py
"""ToolContext — 工具侧窄接口 Protocol。

工具函数通过此 Protocol 访问 agent 能力，而非持有 WingAgent 全量引用。
WingAgent 实现此 Protocol（结构化子类型，无需显式继承）。
"""

from __future__ import annotations

from collections.abc import Callable
from contextlib import AbstractContextManager, nullcontext
from contextvars import ContextVar
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Protocol, Unpack, runtime_checkable

from wing.memory.types import MISSING

if TYPE_CHECKING:
    from wing.config import ModelCapabilities
    from wing.event import AskEvent, WingEvent
    from wing.media import MediaAccess
    from wing.memory.types import (
        BrowseOptions,
        Detail,
        Missing,
        Page,
        Receipt,
        WriteOptions,
    )


class MemoryAccess(Protocol):
    async def write(
        self, *, action: str, **options: Unpack[WriteOptions]
    ) -> Receipt | int: ...

    async def query(
        self, *, id: int | Missing = MISSING, **options: Unpack[BrowseOptions]
    ) -> Page | Detail: ...


@runtime_checkable
class ToolContext(Protocol):
    """工具执行时可用的 agent 能力窄接口。"""

    @property
    def session_id(self) -> str: ...

    @property
    def memory(self) -> MemoryAccess | None: ...

    @property
    def media(self) -> MediaAccess | None:
        """会话媒体读写窄接口（工具写图 / 读图）。

        None = 该 agent 无媒体存储（裸测试构造）——工具必须安全拒绝，
        不得假定可用。
        """
        ...

    @property
    def model(self) -> str:
        """当前模型的实际调用名（门禁文案用裸名，不带 provider 前缀）。"""
        ...

    @property
    def capabilities(self) -> ModelCapabilities:
        """当前模型的能力声明（读图门禁的唯一依据）。

        实时解析、无缓存——会话中 `/model` 切换后返回值随之变化。
        未声明 = text-only（`vision=False`），见 ``resolve_model_capabilities``。
        """
        ...

    @property
    def yolo(self) -> bool: ...

    @property
    def cwd(self) -> Path | None: ...

    def set_yolo(self, value: bool) -> None: ...

    def set_cwd(self, path: Path | None) -> None: ...

    async def ask_feedback(self, event: AskEvent, timeout: float) -> str: ...

    def emit(self, event: WingEvent) -> None: ...

    def register_interrupt_hook(self, hook: Callable[[], None]) -> str: ...

    def unregister_interrupt_hook(self, hook_id: str) -> None: ...


@dataclass(frozen=True)
class ToolExecutionOrigin:
    model_name: str
    workspace: str | None


_tool_execution_origin: ContextVar[ToolExecutionOrigin | None] = ContextVar(
    "tool_execution_origin", default=None
)


def tool_execution_origin() -> ToolExecutionOrigin | None:
    return _tool_execution_origin.get()


def tool_cwd(ctx: ToolContext) -> Path | None:
    """Resolve the batch's default directory, or the session's for direct calls."""
    origin = tool_execution_origin()
    if origin is None:
        return ctx.cwd
    return Path(origin.workspace) if origin.workspace is not None else None


_tool_interruption_hint: ContextVar[Callable[[str], None] | None] = ContextVar(
    "tool_interruption_hint", default=None
)


def set_tool_interruption_hint(hint: str) -> None:
    """Give an in-progress tool a recovery hint if its result is interrupted."""
    register_hint = _tool_interruption_hint.get()
    if register_hint is not None:
        register_hint(hint)


_tool_execution_measurement: ContextVar[
    Callable[[float], AbstractContextManager[None]]
] = ContextVar("tool_execution_measurement", default=lambda _: nullcontext())


def measure_tool_execution(timeout: float) -> AbstractContextManager[None]:
    """Measure the tool's timeout boundary when running under the executor."""
    return _tool_execution_measurement.get()(timeout)
