"""wing/background —— 进程内周期后台任务。

两块：

  - **宿主**：:class:`BackgroundScheduler`（单 task 顺序驱动，见 :mod:`wing.background.scheduler`）；
  - **任务**：每个任务一个同级模块，自己声明名称 / 周期 / 首轮延迟 / 回调 / 依赖：
    :mod:`~wing.background.session_eviction`（空闲会话逐出）、
    :mod:`~wing.background.session_archive`（过期会话自动归档）、
    :mod:`~wing.background.session_catalog`（用量目录回填）、
    :mod:`~wing.background.db_reclaim`（wing.db 空间回收）、
    :mod:`~wing.background.spill_retention`（溢写文件保留策略 + 它的清扫任务）。

组合根只做一次装配——:func:`install_background_jobs`（清单在
:func:`build_background_jobs`，那是「有哪些后台任务」的唯一一份答案）。
"""

from __future__ import annotations

from pathlib import Path
from typing import TYPE_CHECKING

from wing.background.db_reclaim import db_reclaim_job
from wing.background.job import PeriodicJob
from wing.background.scheduler import BackgroundScheduler
from wing.background.session_archive import archive_job
from wing.background.session_catalog import catalog_job
from wing.background.session_eviction import eviction_job
from wing.background.spill_retention import spill_retention_job

if TYPE_CHECKING:
    from wing.config import Config
    from wing.runtime import WingRuntime


def build_background_jobs(
    *, config: Config, runtime: WingRuntime, wing_home: Path
) -> list[PeriodicJob]:
    """本轮启动要装的全部周期任务（唯一一份清单）。

    每一项由任务自己的模块给出；这里的显式入参就是它们的依赖（``config`` /
    ``runtime`` / ``wing_home``）。
    """
    return [
        eviction_job(config, runtime),
        archive_job(config, runtime),
        catalog_job(runtime),
        db_reclaim_job(),
        spill_retention_job(wing_home),
    ]


def install_background_jobs(
    scheduler: BackgroundScheduler,
    *,
    config: Config,
    runtime: WingRuntime,
    wing_home: Path,
) -> None:
    """把全部周期任务装上宿主（幂等：同名先摘再装 = replace）。"""
    for job in build_background_jobs(
        config=config, runtime=runtime, wing_home=wing_home
    ):
        scheduler.replace_job(job)


__all__ = [
    "BackgroundScheduler",
    "PeriodicJob",
    "build_background_jobs",
    "install_background_jobs",
]
