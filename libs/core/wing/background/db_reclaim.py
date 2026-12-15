"""db-reclaim —— wing.db 空间回收（阈值门控的 VACUUM）。"""

from __future__ import annotations

import asyncio

from wing.background.job import PeriodicJob
from wing.db import get_database

#: job 名称（宿主里的身份；重装靠它 replace）。
JOB_NAME = "db-reclaim"

#: wing.db 空间回收的巡检周期与首轮延迟（秒）。
#: 每天一轮：门控（``RECLAIM_MIN_FREE_*``）只在真的攒出一大批空页时才命中，平时这
#: 个 job 的载荷只是三条只读 PRAGMA。首轮排在启动后 15 s——避开开机第一波（会话
#: 加载 / 列表订阅），那时 VACUUM 的秒级持锁最容易撞上正事。
DB_RECLAIM_INTERVAL_SECONDS = 86400.0
DB_RECLAIM_STARTUP_DELAY_SECONDS = 15.0


async def _reclaim_db() -> None:
    """job 的载荷：整条回收路径（含懒打开）都在工作线程里跑。

    取库与 VACUUM 都放进 ``to_thread``：``BackgroundScheduler`` 是**单 asyncio task
    顺序驱动**，直接在循环线程上调它，连「库还没打开时的迁移重试」（最长 2 s 的
    ``time.sleep``）都会冻在循环上。首跑会懒打开库并按需建出 schema——一个从没写过
    一行数据的安装也会因此多出 ``core/wing.db``。

    **注意这不能免除持锁**：``reclaim_free_pages`` 全程在门面锁内（连接跨线程共享），
    VACUUM 持锁那几秒里事件循环线程上的 DB 访问（审计写入等）仍会等锁——见
    ``Database.reclaim_free_pages`` 的边界说明。这里是「别让循环陪着 VACUUM 干等」，
    不是「VACUUM 期间循环一定不卡」。
    """
    await asyncio.to_thread(lambda: get_database().reclaim_free_pages())


def db_reclaim_job() -> PeriodicJob:
    """wing.db 空间回收：每天一轮、启动后 15 s 首跑（依赖：进程内的库单例）。

    命中门控才真的 VACUUM（平时只是三条只读 PRAGMA）。载荷是 :func:`_reclaim_db`——
    回收同步阻塞，必须在 ``to_thread`` 里跑（见那里的说明：它保证的不是「循环不卡」，
    而是「循环不必陪着 VACUUM 干等」）。
    """
    return PeriodicJob(
        name=JOB_NAME,
        interval_seconds=DB_RECLAIM_INTERVAL_SECONDS,
        callback=_reclaim_db,
        initial_delay_seconds=DB_RECLAIM_STARTUP_DELAY_SECONDS,
    )
