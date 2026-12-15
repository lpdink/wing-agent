"""session-archive —— 过期会话自动归档（``SessionArchiver``）。"""

from __future__ import annotations

from typing import TYPE_CHECKING

from wing.background.job import PeriodicJob

if TYPE_CHECKING:
    from wing.config import Config
    from wing.runtime import WingRuntime

#: job 名称（宿主里的身份；重装靠它 replace）。
JOB_NAME = "session-archive"


def archive_job(config: Config, runtime: WingRuntime) -> PeriodicJob:
    """归档超过 ``idle_days`` 的会话（依赖：配置 + runtime）。

    首轮扫描延迟 ``sessions.archive.startup_delay_seconds``（"启动过一会先扫一轮"），
    之后按 ``sweep_interval_seconds`` 周期运行；阈值每个 sweep 现读配置，热重载即时生效。
    """
    return PeriodicJob(
        name=JOB_NAME,
        interval_seconds=config.sessions.archive.sweep_interval_seconds,
        callback=runtime.archive_stale_sessions,
        initial_delay_seconds=config.sessions.archive.startup_delay_seconds,
    )
