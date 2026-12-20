# wing/gateway/loop_watchdog.py — 事件循环看门狗

"""心跳迟到时把**事件循环线程**的 Python 栈打进日志（卡顿归因）。

`LoopLagSampler`（`gateway/metrics.py`）只回答「迟到了多久」；要知道「那几秒循环
线程在跑哪一行」，得在卡住的时候去看它的栈。这里用一个 daemon 线程盯一个 asyncio
心跳：迟到 ≥ threshold 时取 `sys._current_frames()` 里循环线程的那一帧，沿
`f_back` 往外走、碰到 `asyncio/` 就停（再往外是 `_run` / `_run_once` /
`run_forever` 这些固定尾巴，没有信息量），连同**该窗口的进程 CPU 增量**与**当时
的 1 分钟 loadavg** 打一条 WARNING。

只用来归因，不做任何自动判定：帧是采样瞬间的快照（CPython 明说 `f_lineno` 可能
漂一两行）；GIL 被别的线程长期占住时看门狗自己也会被饿住，等它醒来循环已经恢复
——所以一条里同时给出「迟到起始时刻」与「本窗口 CPU 增量」，读的人据此能分辨
「当场抓拍」与「迟到后补拍」。

「本窗口」= 自上一次心跳（一次卡顿的第一条）或自上一拍转储（持续卡顿的复报）——
复报不报整段卡顿的累计值，否则 0.8 / 1.6 / 2.4 s 这种递增数字会被读成「CPU 越来
越重」的趋势。
"""

from __future__ import annotations

import asyncio
import os
import sys
import threading
import time
from collections.abc import Callable
from datetime import datetime, timedelta
from pathlib import Path
from types import FrameType

from wing.common.clock import Clock, coerce_clock
from wing.common.logger import NO_CORRELATION, log, source_path
from wing.telemetry.registry import registry

#: 走到 asyncio 的这一步就停：再往外全是 asyncio 自己的调用链。
_ASYNCIO_DIR = Path(asyncio.__file__).resolve().parent
#: 一条栈最多这么长：再往外是框架模板代码，只会把有用的那几行挤掉。
_MAX_FRAMES = 8
#: `stop()` 等线程退出的上限。线程每个 poll 周期醒一次看 stop，正常远小于它。
_JOIN_TIMEOUT_S = 1.0
#: 每分钟上限的固定窗口长度（从窗口里第一条起算）。
_MINUTE_S = 60.0

_dumps = registry.counter(
    "wing_event_loop_stall_dumps_total",
    "Event loop stall stack dumps",
)


def _is_asyncio_frame(rendered: str) -> bool:
    """这一帧是不是 asyncio 自己的调用链（走到它就没信息量了）。

    `rendered` 是 `common.logger.source_path` 的产物：包外的路径已经是 resolve
    过的绝对路径（asyncio 住在标准库目录、不在 wing 包下），包内的是相对的
    ``wing/...`` ——所以这里判边界不必再 resolve 一次（一帧只 realpath 一次）。
    """
    path = Path(rendered)
    return path.is_absolute() and path.is_relative_to(_ASYNCIO_DIR)


def format_stack(frame: FrameType | None) -> str:
    """循环线程的帧链：最内层在左、``<-`` 连接，走到 ``asyncio/`` 边界或 8 帧为止。"""
    if frame is None:
        return "<no frame>"
    parts: list[str] = []
    while frame is not None and len(parts) < _MAX_FRAMES:
        rendered = source_path(frame.f_code.co_filename)
        if _is_asyncio_frame(rendered):
            break
        parts.append(f"{rendered}:{frame.f_lineno}:{frame.f_code.co_name}")
        frame = frame.f_back
    return " <- ".join(parts) if parts else "<no python frame>"


def _load1() -> str:
    """当时的 1 分钟 loadavg；`os.getloadavg` 是 unix-only，拿不到就写 ``n/a``。"""
    getter = getattr(os, "getloadavg", None)
    if getter is None:
        return "n/a"
    try:
        return f"{getter()[0]:.1f}"
    except OSError:
        return "n/a"


class _StallGate:
    """「这一拍该不该出一条日志」的状态机（时间由调用方喂进来）。

    三条规则：一次卡顿只出一条（心跳恢复后重新布防）；还在卡时每 ``repeat_s``
    复报一次、每次卡顿最多 ``max_per_stall`` 条；全局每 60 s 最多
    ``max_per_minute`` 条（防病态洪水）。纯状态机 = 边界全部可由假时钟单测钉住，
    真线程只负责轮询它。
    """

    def __init__(
        self,
        *,
        threshold_s: float,
        repeat_s: float,
        max_per_stall: int,
        max_per_minute: int,
    ) -> None:
        self._threshold_s = threshold_s
        self._repeat_s = repeat_s
        self._max_per_stall = max_per_stall
        self._max_per_minute = max_per_minute
        self._armed = True
        self._sent = 0
        self._next_at = 0.0
        self._minute_at: float | None = None
        self._minute_sent = 0

    def check(self, now: float, beat: float) -> bool:
        """``now - beat`` 是心跳迟到量；返回 True = 这一拍该出一条。"""
        if now - beat < self._threshold_s:
            # 心跳是新的：不在卡顿里 → 重新布防（下一次卡顿又是「一条」）。
            self._armed = True
            self._sent = 0
            return False
        if self._armed:
            self._armed = False
            self._sent = 0
            self._next_at = now
        if self._sent >= self._max_per_stall or now < self._next_at:
            return False
        if not self._take_slot(now):
            # 被每分钟上限拒掉的一拍**不占**本段额度、也不推进复报时刻：下一拍
            # 立刻重试。反过来（先记账再取额度）会让一段长卡顿被 dump 风暴后的
            # 满额窗口永久钉成静默——恰恰在最需要证据的时候一条都没有。
            return False
        self._sent += 1
        self._next_at = now + self._repeat_s
        return True

    def _take_slot(self, now: float) -> bool:
        """每分钟上限（固定窗口，从窗口里那条起算 60 s）。"""
        if self._minute_at is None or now - self._minute_at >= _MINUTE_S:
            self._minute_at = now
            self._minute_sent = 0
        if self._minute_sent >= self._max_per_minute:
            return False
        self._minute_sent += 1
        return True


class LoopWatchdog:
    """心跳迟到 ≥ threshold 时，把**事件循环线程**的 Python 栈打进日志。

    与 `LoopLagSampler` 正交：那边出「迟到了多久」的时序（Prometheus 指标），
    这边出「那几秒在跑哪一行」的归因（当天日志 + `wing_event_loop_stall_dumps_total`）。
    """

    def __init__(
        self,
        *,
        threshold_s: float = 0.5,
        beat_interval_s: float = 0.1,
        #: 看门狗线程的轮询间隔（20 Hz 唤醒）。取舍：检出延迟 = 阈值 + 至多一个
        #: poll，0.05 s 让最坏延迟贴着 0.5 s 的阈值；空载成本实测 ~1 ms/s。
        poll_interval_s: float = 0.05,
        repeat_s: float = 2.0,
        max_per_stall: int = 5,
        max_per_minute: int = 20,
        clock: Clock | Callable[[], float] | None = None,
        cpu_clock: Callable[[], float] = time.process_time,
    ) -> None:
        self._beat_interval_s = beat_interval_s
        self._poll_interval_s = poll_interval_s
        self._clock = coerce_clock(clock)
        self._cpu_clock = cpu_clock
        self._gate = _StallGate(
            threshold_s=threshold_s,
            repeat_s=repeat_s,
            max_per_stall=max_per_stall,
            max_per_minute=max_per_minute,
        )
        self._loop_ident = 0
        #: (monotonic, 进程 CPU) 成对写成一个元组：单写单读，GIL 下读到的两半
        #: 一定来自同一次心跳，不需要锁。
        self._beat = (0.0, 0.0)
        #: 上一次转储时的进程 CPU —— 复报只报「距上一拍」的增量。
        self._dumped_cpu = 0.0
        self._task: asyncio.Task[None] | None = None
        self._thread: threading.Thread | None = None
        self._stop: threading.Event | None = None

    async def start(self) -> None:
        """起心跳 task + 看门狗 daemon 线程（必须在事件循环线程上调用）。

        `sys._current_frames()` 是 CPython 的调试接口（本项目就是 CPython）：
        拿不到就整个降级成 no-op —— 纯归因仪器不该成为网关的启动失败源。no-op
        时**不起线程也不起心跳**，`stop()` 因此不必认半边状态。
        """
        if self._task is not None or not hasattr(sys, "_current_frames"):
            return
        self._loop_ident = threading.get_ident()
        # 初值在这儿定：否则线程起来的第一拍会把「还没跳过」读成一次卡顿。
        self._beat = (self._clock.monotonic(), self._cpu_clock())
        stop = threading.Event()
        self._stop = stop
        try:
            self._task = asyncio.create_task(self._beat_loop())
            self._thread = threading.Thread(
                target=self._watch, args=(stop,), name="wing-loop-watchdog", daemon=True
            )
            self._thread.start()
        except Exception:  # noqa: BLE001 - 纯归因仪器不得成为网关的启动失败源
            # 起不来就退回 no-op：落一条日志（不静默），把字段**回滚**干净——否则
            # 会留下「有 task、没线程」的半死状态，之后的 start() 还会 early-return
            # 成永久不出转储。
            stop.set()
            task, self._task = self._task, None
            self._thread = self._stop = None
            if task is not None:
                task.cancel()
                await asyncio.gather(task, return_exceptions=True)
            log.warning(
                "事件循环看门狗启动失败，本进程不做卡顿归因",
                exc_info=True,
                extra={NO_CORRELATION: True},
            )

    async def stop(self) -> None:
        """置停 → cancel 心跳 → join 线程。可重复调用。"""
        task, self._task = self._task, None
        thread, self._thread = self._thread, None
        stop, self._stop = self._stop, None
        if stop is not None:
            stop.set()
        if task is not None:
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)
        if thread is not None:
            # 线程每个 poll 周期醒一次看 stop，join 正常在一个 poll 内返回；这里
            # 阻塞的是 lifespan 收尾那一刻（至多 _JOIN_TIMEOUT_S），值当。
            thread.join(_JOIN_TIMEOUT_S)

    async def _beat_loop(self) -> None:
        while True:
            await self._clock.sleep(self._beat_interval_s)
            self._beat = (self._clock.monotonic(), self._cpu_clock())

    def _watch(self, stop: threading.Event) -> None:
        while not stop.wait(self._poll_interval_s):
            try:
                self._tick()
            except Exception:  # noqa: BLE001 - 归因仪器不得把自己的 bug 变成循环的故障
                # 只落一条然后退出：这条线程是纯观测，死了不影响网关，但「它死了」
                # 要在当天日志里看得见 —— 否则就成了「从此再无卡顿样本」的静默死路。
                log.warning(
                    "事件循环看门狗线程异常退出",
                    exc_info=True,
                    extra={NO_CORRELATION: True},
                )
                return

    def _tick(self) -> None:
        now = self._clock.monotonic()
        beat, beat_cpu = self._beat
        if not self._gate.check(now, beat):
            return
        age = now - beat
        started = datetime.now() - timedelta(seconds=age)
        cpu = self._cpu_clock()
        # 复报（同一段卡顿的第 2–5 条）报的是「距上一拍转储」的增量：心跳一直没
        # 更新，直接拿 beat_cpu 会报出递增的累计值，读起来像「CPU 越来越重」。
        burnt = max(0.0, cpu - max(beat_cpu, self._dumped_cpu))
        self._dumped_cpu = cpu
        _dumps.inc()
        log.warning(
            "事件循环卡顿 %.2f s（迟到起始 %s，本窗口进程 CPU +%.2f s，load1m %s）：%s",
            age,
            f"{started:%H:%M:%S}.{started.microsecond // 100_000}",
            burnt,
            _load1(),
            format_stack(sys._current_frames().get(self._loop_ident)),
            extra={NO_CORRELATION: True},
        )
