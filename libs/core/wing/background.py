# wing/background.py
"""BackgroundScheduler — 进程内周期任务宿主。

单 asyncio task 顺序驱动多个周期 job。**不是真线程**：job 本身是 async 的
（如逐出会话要 await provider client 关闭），线程只会把并发推到别处。

设计约束：
  - **job 异常隔离**：单个 job 抛错只记日志，不影响其它 job 与循环本身；
  - **无重入**：单 task 顺序执行，job 之间不重叠（也就没有并发问题）；
  - **生命周期显式**：start/stop 由进程宿主调用（gateway lifespan），
    不 start 就完全不跑——单测与嵌入式使用零副作用。

现有 job：session 逐出（``SessionReaper``）、自动归档（``SessionArchiver``）、
用量目录回填（``WingRuntime.backfill_session_catalog``）；将来的后台机制
（dreaming 等）直接 ``add_job`` 复用同一宿主。
"""

from __future__ import annotations

import asyncio
import inspect
import time
from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from typing import Any

from wing.common.logger import log
from wing.telemetry.registry import registry

_METRIC_JOBS = frozenset({"session-eviction", "session-archive", "session-catalog"})
_job_failures = registry.counter(
    "wing_background_job_failures_total",
    "Background job executions that failed",
    ("job",),
)
_job_duration = registry.gauge(
    "wing_background_job_duration_seconds",
    "Duration of the latest job execution",
    ("job",),
)
_job_last_success = registry.gauge(
    "wing_background_job_last_success_timestamp_seconds",
    "Unix timestamp of the latest successful job execution",
    ("job",),
)

JobCallback = Callable[[], Awaitable[Any] | None]
"""周期 job 的形态：同步函数或协程函数（返回值忽略）。"""


@dataclass
class _Job:
    name: str
    interval: float
    callback: JobCallback
    next_run: float
    last_duration: float | None = None
    last_success: float | None = None


class BackgroundScheduler:
    """周期任务宿主（单 task 顺序驱动）。

    用法::

        scheduler = BackgroundScheduler()
        scheduler.add_job("session-eviction", 300.0, reaper.sweep)
        scheduler.start()
        ...
        await scheduler.stop()
    """

    #: 最小等待间隔（秒）。job 时长超过 interval 时，`min(deadlines) - clock()`
    #: 会 ≤ 0，而 `asyncio.wait_for(timeout<=0)` 走特例分支**立即超时**——
    #: 连已 set 的停止事件也不观察（循环永远进不了 `except` 之外的分支）。
    #: 加一个下限，保证每轮都真的等待、都能看到停止信号。
    _MIN_TICK_SECONDS = 0.01

    def __init__(self, *, clock: Callable[[], float] = time.monotonic) -> None:
        self._clock = clock
        self._jobs: dict[str, _Job] = {}
        self._task: asyncio.Task[None] | None = None
        self._stop = asyncio.Event()

    @property
    def jobs(self) -> list[str]:
        """已注册的 job 名称（快照）。"""
        return list(self._jobs)

    @property
    def running(self) -> bool:
        return self._task is not None

    def add_job(
        self,
        name: str,
        interval_seconds: float,
        callback: JobCallback,
        *,
        initial_delay_seconds: float | None = None,
    ) -> None:
        """注册周期 job（缺省首轮触发在 ``interval_seconds`` 之后）。

        ``initial_delay_seconds`` 给定时改写**首轮**触发时刻（之后仍按
        ``interval_seconds`` 周期）——「启动过一会先跑一轮、之后按天运行」
        （如自动归档）靠它表达；``0`` = 下一个 tick 立即跑一轮。

        Raises:
            ValueError: 间隔非正、首轮延迟为负或名称重复
        """
        interval = float(interval_seconds)
        if interval <= 0:
            raise ValueError(f"job '{name}': interval must be > 0, got {interval}")
        if name in self._jobs:
            raise ValueError(f"job '{name}' is already registered")
        first_delay = (
            interval if initial_delay_seconds is None else float(initial_delay_seconds)
        )
        if first_delay < 0:
            raise ValueError(
                f"job '{name}': initial delay must be >= 0, got {first_delay}"
            )
        self._jobs[name] = _Job(
            name=name,
            interval=interval,
            callback=callback,
            next_run=self._clock() + first_delay,
        )
        log.info(
            f"Background job registered: {name} "
            f"(every {interval:.1f}s, first in {first_delay:.1f}s)"
        )

    def remove_job(self, name: str) -> None:
        """注销 job（未知名称静默忽略）。"""
        self._jobs.pop(name, None)

    def start(self) -> None:
        """启动调度循环（幂等；需在运行中的事件循环内调用）。"""
        if self._task is not None:
            return
        self._stop.clear()
        self._task = asyncio.create_task(self._run())
        log.info(f"BackgroundScheduler started: jobs={list(self._jobs)}")

    async def stop(self) -> None:
        """停止调度循环（幂等）。

        会等待**正在执行**的 job 跑完（`await task` 语义），但不会再触发
        任何后续轮次——调用方（gateway lifespan shutdown）需要的是
        "停止后不再有新的 job 启动"。
        """
        task, self._task = self._task, None
        if task is None:
            return
        self._stop.set()
        try:
            await task
        except asyncio.CancelledError:
            # 区分两种取消：调度循环自身被取消（如事件循环收尾）→ 吞掉；
            # 调用方自己被取消（await 被打断，循环其实没停）→ 继续向上传播
            # （吞掉会让 stop() 在外层取消/超时时假装"正常返回"）。
            if not task.cancelled():
                raise
        except Exception as e:  # 循环自身异常也不能从 stop 里逃出去
            log.error(f"BackgroundScheduler loop died with error: {e}")
        log.info("BackgroundScheduler stopped")

    # ── 内部 ──────────────────────────────────

    async def _run(self) -> None:
        while True:
            if self._stop.is_set():
                return
            deadlines = [job.next_run for job in self._jobs.values()]
            if not deadlines:
                await self._stop.wait()
                return
            wait = max(self._MIN_TICK_SECONDS, min(deadlines) - self._clock())
            try:
                await asyncio.wait_for(self._stop.wait(), timeout=wait)
                return
            except TimeoutError:
                pass
            await self._run_due_jobs()

    async def _run_due_jobs(self) -> None:
        now = self._clock()
        for job in list(self._jobs.values()):
            if job.next_run > now:
                continue
            # 先排下一次（即使本次失败也不进入忙循环）
            job.next_run = now + job.interval
            export_metrics = job.name in _METRIC_JOBS
            started = time.perf_counter()
            try:
                result = job.callback()
                if inspect.isawaitable(result):
                    await result
            except Exception:
                duration = time.perf_counter() - started
                if export_metrics:
                    _job_failures.inc(job=job.name)
                log.exception(f"Background job '{job.name}' failed")
            else:
                duration = time.perf_counter() - started
                job.last_success = time.time()
                if export_metrics:
                    _job_last_success.set(job.last_success, job=job.name)
            job.last_duration = duration
            if export_metrics:
                _job_duration.set(job.last_duration, job=job.name)
