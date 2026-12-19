"""wing/background —— 进程内周期后台任务。

两块：

  - **宿主**：:class:`BackgroundScheduler`（单 task 顺序驱动，见 :mod:`wing.background.scheduler`）；
  - **任务**：每个任务一个同级模块，自己声明名称 / 周期 / 首轮延迟 / 回调 / 依赖。

组合根只做一次装配——:func:`install_background_jobs`；:func:`build_background_jobs`
是「有哪些后台任务」的唯一一份答案（任务清单不在这里逐个点名，看那份函数）。
"""

from __future__ import annotations

from typing import TYPE_CHECKING

from wing.background.archive_compress import archive_compress_job
from wing.background.db_reclaim import db_reclaim_job
from wing.background.job import PeriodicJob
from wing.background.memory_trace import trace_job
from wing.background.scheduler import BackgroundScheduler
from wing.background.session_archive import archive_job
from wing.background.session_catalog import catalog_job
from wing.background.session_eviction import eviction_job
from wing.background.spill_retention import spill_retention_job
from wing.background.terminal_reap import terminal_reap_job
from wing.background.usage_rollup import usage_rollup_job

if TYPE_CHECKING:
    from wing.config import Config
    from wing.gateway.terminal.service import TerminalService
    from wing.runtime import WingRuntime


def build_background_jobs(
    *,
    config: Config,
    runtime: WingRuntime,
    terminals: TerminalService,
) -> list[PeriodicJob]:
    """本轮启动要装的全部周期任务（唯一一份清单）。

    每一项由任务自己的模块给出；这里的显式入参就是它们的依赖（``config`` /
    ``runtime`` / ``terminals``）——不需要它们的任务（如只读进程级单例的）就无参。

    ``terminals`` 是 gateway 的终端服务（``app.state.terminals`` 上挂的是同一个
    实例）：它不挂在 runtime 上，所以在这里显式交进来，``terminal-reap`` 装的那一刻
    就能拿到（组合根在 ``create_app`` 之前装配）。
    """
    jobs = [
        eviction_job(config, runtime),
        archive_job(config, runtime),
        catalog_job(runtime),
        archive_compress_job(runtime),
        db_reclaim_job(),
        spill_retention_job(),
        usage_rollup_job(runtime),
        terminal_reap_job(terminals),
    ]
    if runtime.trace is not None:
        jobs.append(trace_job(runtime.trace))
    return jobs


def install_background_jobs(
    scheduler: BackgroundScheduler,
    *,
    config: Config,
    runtime: WingRuntime,
    terminals: TerminalService,
) -> None:
    """把全部周期任务装上宿主（幂等：同名先摘再装 = replace）。"""
    for job in build_background_jobs(
        config=config, runtime=runtime, terminals=terminals
    ):
        scheduler.replace_job(job)


__all__ = [
    "BackgroundScheduler",
    "PeriodicJob",
    "build_background_jobs",
    "install_background_jobs",
]
