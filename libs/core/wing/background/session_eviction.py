"""session-eviction —— 空闲会话逐出（``SessionReaper``）。"""

from __future__ import annotations

from typing import TYPE_CHECKING

from wing.background.job import PeriodicJob

if TYPE_CHECKING:
    from wing.config import Config
    from wing.runtime import WingRuntime

#: job 名称（宿主里的身份；重装靠它 replace）。
JOB_NAME = "session-eviction"


def eviction_job(config: Config, runtime: WingRuntime) -> PeriodicJob:
    """逐出超过 TTL 的空闲会话（依赖：配置 + runtime）。

    周期取 ``sessions.eviction.sweep_interval_seconds``（进入正常模式时读一次——
    config 热重载不改变已注册 job 的间隔）；阈值每个 sweep 现读配置，热重载即时生效。
    """
    return PeriodicJob(
        name=JOB_NAME,
        interval_seconds=config.sessions.eviction.sweep_interval_seconds,
        callback=runtime.reap_idle_sessions,
    )
