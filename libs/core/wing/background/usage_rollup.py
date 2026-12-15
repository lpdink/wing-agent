"""usage-rollup —— 用量卷（``usage_rollup``）的回填。

``GET /api/usage`` 的读侧有自己的兜底（``WingRuntime.usage_report`` 里先问一次
``ensure_usage_rollup``），但那条路在**请求里**：第一次点开用量面板的人要陪着
一次性回填（冷缓存 ~0.55 s，回填事务期间攥着写锁）。这个 job 把那次回填挪到
后台，读侧就只剩一条 meta 读。
"""

from __future__ import annotations

from typing import TYPE_CHECKING

from wing.background.job import PeriodicJob

if TYPE_CHECKING:
    from wing.runtime import WingRuntime

#: job 名称（宿主里的身份；重装靠它 replace）。
JOB_NAME = "usage-rollup"

#: 复查周期（秒）：每天一轮。``built=1`` 时一整轮只是一条 meta 读（幂等短路）——
#: 只有卷没建好 / 被重置时才真的回填。
USAGE_ROLLUP_INTERVAL_SECONDS = 86400.0

#: 首轮延迟（秒）：让位给首屏与首轮请求（那时的冷回填 ~0.55 s）。
USAGE_ROLLUP_STARTUP_DELAY_SECONDS = 15.0


def usage_rollup_job(runtime: WingRuntime) -> PeriodicJob:
    """把用量卷从审计流水建好（依赖：runtime）。

    首轮在启动后 :data:`USAGE_ROLLUP_STARTUP_DELAY_SECONDS` 秒——把一次性回填
    （今天的冷缓存 ~0.55 s，回填事务期间攥着写锁）挪开首屏与首轮请求；之后每天
    复查一次（``built=1`` 短路成一条 meta 读）。回填本身在 ``to_thread`` 里做
    （见 ``WingRuntime.ensure_usage_rollup``）：job 体是 runtime 的 async 方法，
    不是 gateway 直接穿透到 ``wing.metrics``。
    """
    return PeriodicJob(
        name=JOB_NAME,
        interval_seconds=USAGE_ROLLUP_INTERVAL_SECONDS,
        callback=runtime.ensure_usage_rollup,
        initial_delay_seconds=USAGE_ROLLUP_STARTUP_DELAY_SECONDS,
    )
