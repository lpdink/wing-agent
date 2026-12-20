# wing/background/scheduler.py
"""BackgroundScheduler —— 进程内周期任务宿主。

单 asyncio task 顺序驱动多个周期 job。**不是真线程**：job 本身是 async 的
（如逐出会话要 await provider client 关闭），线程只会把并发推到别处。

设计约束：
  - **job 异常隔离**：单个 job 抛错只记日志，不影响其它 job 与循环本身；
  - **无重入**：单 task 顺序执行，job 之间不重叠（也就没有并发问题）；
  - **生命周期显式**：start/stop 由进程宿主调用（gateway lifespan），
    不 start 就完全不跑——单测与嵌入式使用零副作用。

本模块只有宿主，不含任何具体任务：每个任务自己声明名称 / 周期 / 首轮延迟 / 回调 /
依赖（同级模块，清单见 :func:`wing.background.install_background_jobs`）。
"""

from __future__ import annotations

import asyncio
import inspect
import time
from collections.abc import Callable
from dataclasses import dataclass

from wing.background.job import JobCallback, PeriodicJob
from wing.common.clock import Clock, Deadline, coerce_clock, wait_for_deadline
from wing.common.logger import log
from wing.telemetry.registry import registry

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


@dataclass
class _Job:
    name: str
    interval: float
    callback: JobCallback
    next_run: float


class BackgroundScheduler:
    """周期任务宿主（单 task 顺序驱动）。

    用法::

        scheduler = BackgroundScheduler()
        scheduler.add_job(PeriodicJob("example", 300.0, callback))
        scheduler.start()
        ...
        await scheduler.stop()
    """

    def __init__(self, *, clock: Clock | Callable[[], float] | None = None) -> None:
        self._clock = coerce_clock(clock)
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

    def add_job(self, job: PeriodicJob) -> None:
        """注册周期任务（缺省首轮触发在 ``interval_seconds`` 之后）。

        ``job.initial_delay_seconds`` 给定时改写**首轮**触发时刻（之后仍按
        ``interval_seconds`` 周期）——「启动过一会先跑一轮、之后按天运行」
        （如自动归档）靠它表达；``0`` = 下一个 tick 立即跑一轮。

        Raises:
            ValueError: 间隔非正、首轮延迟为负或名称重复
        """
        interval = float(job.interval_seconds)
        if interval <= 0:
            raise ValueError(f"job '{job.name}': interval must be > 0, got {interval}")
        if job.name in self._jobs:
            raise ValueError(f"job '{job.name}' is already registered")
        first_delay = (
            interval
            if job.initial_delay_seconds is None
            else float(job.initial_delay_seconds)
        )
        if first_delay < 0:
            raise ValueError(
                f"job '{job.name}': initial delay must be >= 0, got {first_delay}"
            )
        self._jobs[job.name] = _Job(
            name=job.name,
            interval=interval,
            callback=job.callback,
            next_run=self._clock.monotonic() + first_delay,
        )
        log.info(
            f"Background job registered: {job.name} "
            f"(every {interval:.1f}s, first in {first_delay:.1f}s)"
        )

    def replace_job(self, job: PeriodicJob) -> None:
        """装上一个任务声明（幂等：同名先摘再装 = replace）。

        幂等性是语义的一部分：转入正常模式失败后的重试会拿到一个**新的** runtime
        （同一份配置、新的 SessionManager），旧 job 若留着就会把回调绑在旧对象上——
        名字相同，``jobs`` 里始终只有一个。
        """
        self.remove_job(job.name)
        self.add_job(job)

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

    async def stop(self, deadline: Deadline | None = None) -> None:
        """停止调度循环（幂等）。

        会等待**正在执行**的 job 跑完（`await task` 语义），但不会再触发
        任何后续轮次。带 deadline 时会取消并收口超时的调度 task。
        """
        task, self._task = self._task, None
        if task is None:
            return
        self._stop.set()
        try:
            if deadline is None:
                await task
            elif deadline.expired():
                task.cancel()
                await asyncio.gather(task, return_exceptions=True)
                raise TimeoutError
            else:
                await wait_for_deadline(task, deadline)
        except TimeoutError:
            log.error("BackgroundScheduler stop deadline exceeded")
            raise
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
            wait = min(deadlines) - self._clock.monotonic()
            if wait <= 0:
                await self._clock.yield_once()
            else:
                try:
                    await wait_for_deadline(
                        self._stop.wait(), Deadline.after(self._clock, wait)
                    )
                    return
                except TimeoutError:
                    pass
            await self._run_due_jobs()

    async def _run_due_jobs(self) -> None:
        now = self._clock.monotonic()
        for job in list(self._jobs.values()):
            if job.next_run > now:
                continue
            # 先排下一次（即使本次失败也不进入忙循环）
            job.next_run = now + job.interval
            started = time.perf_counter()
            try:
                result = job.callback()
                if inspect.isawaitable(result):
                    await result
            except Exception:
                duration = time.perf_counter() - started
                _job_failures.inc(job=job.name)
                log.exception(f"Background job '{job.name}' failed")
            else:
                duration = time.perf_counter() - started
                _job_last_success.set(time.time(), job=job.name)
            _job_duration.set(duration, job=job.name)
