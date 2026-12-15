"""PeriodicJob —— 一个周期后台任务的完整声明。

每个任务模块（:mod:`wing.background.session_eviction` 等）交出一个 :class:`PeriodicJob`，
「名称 / 周期 / 首轮延迟 / 回调 / 依赖谁」都写在任务自己那里：依赖由任务工厂函数的显式
入参表达，组合根只把它们装上宿主。
"""

from __future__ import annotations

from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from typing import Any

JobCallback = Callable[[], Awaitable[Any] | None]
"""周期 job 的形态：同步函数或协程函数（返回值忽略）。"""


@dataclass(frozen=True)
class PeriodicJob:
    """周期任务的声明（host 侧的一切参数都在这一处）。

    Attributes:
        name: job 名称（宿主里的身份；同名重装 = replace）
        interval_seconds: 周期（秒）
        callback: 本轮要调的入口（同步或协程）
        initial_delay_seconds: 首轮触发延迟（秒）；``None`` = 一个完整周期之后
            （见 :meth:`wing.background.scheduler.BackgroundScheduler.add_job`）
    """

    name: str
    interval_seconds: float
    callback: JobCallback
    initial_delay_seconds: float | None = None
