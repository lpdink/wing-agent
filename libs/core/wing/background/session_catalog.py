"""session-catalog —— 用量目录回填（``WingRuntime.backfill_session_catalog``）。"""

from __future__ import annotations

from typing import TYPE_CHECKING

from wing.background.job import PeriodicJob

if TYPE_CHECKING:
    from wing.runtime import WingRuntime

#: job 名称（宿主里的身份；重装靠它 replace）。
JOB_NAME = "session-catalog"

#: 回填周期（秒）：首轮在启动后第一个 tick，之后每天一次（差集语义，幂等）。
CATALOG_BACKFILL_INTERVAL_SECONDS = 86400.0


def catalog_job(runtime: WingRuntime) -> PeriodicJob:
    """把磁盘上的存量会话补进用量目录（依赖：runtime）。

    首轮在启动后第一个 tick 跑（``initial_delay_seconds=0``，不阻塞启动），此后每天
    一轮：回填是差集语义（只补「磁盘上有、目录里没有」的会话），周期跑等同一次自愈——
    运行期被拷进来的会话目录也能进目录。文件 I/O 在 ``to_thread`` 里做，不占事件循环。
    """
    return PeriodicJob(
        name=JOB_NAME,
        interval_seconds=CATALOG_BACKFILL_INTERVAL_SECONDS,
        callback=runtime.backfill_session_catalog,
        initial_delay_seconds=0,
    )
