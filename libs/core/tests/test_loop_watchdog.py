"""事件循环看门狗：栈格式、决策边界（假时钟）、真循环集成。"""

from __future__ import annotations

import asyncio
import os
import sys
import threading
import time
from pathlib import Path

import pytest

from wing.gateway.loop_watchdog import (
    LoopWatchdog,
    _load1,
    _StallGate,
    format_stack,
)
from wing.telemetry.registry import registry

#: 假时钟单测的起点（`_StallGate` 只看相对量）。
BEAT = 0.0


def _gate(
    *,
    threshold_s: float = 0.5,
    repeat_s: float = 2.0,
    max_per_stall: int = 5,
    max_per_minute: int = 20,
) -> _StallGate:
    return _StallGate(
        threshold_s=threshold_s,
        repeat_s=repeat_s,
        max_per_stall=max_per_stall,
        max_per_minute=max_per_minute,
    )


def _dump_count() -> float:
    """`wing_event_loop_stall_dumps_total` 的当前读数（没出过一条时没有 sample 行）。"""
    for line in registry.render().splitlines():
        if line.startswith("wing_event_loop_stall_dumps_total "):
            return float(line.split(" ", 1)[1])
    return 0.0


def _stack_here() -> str:
    return format_stack(sys._getframe())


def _recurse(depth: int) -> str:
    return format_stack(sys._getframe()) if depth == 0 else _recurse(depth - 1)


def _block_the_loop(seconds: float) -> None:
    """同步按住事件循环。模块级 Python 帧：`time.sleep` 在 C 里，这一帧在栈上。"""
    time.sleep(seconds)


# ───────────────────────── 决策（假时钟）─────────────────────────


def test_gate_emits_at_threshold_once_and_rearms_after_recovery() -> None:
    gate = _gate()
    # 迟到量 < 阈值：不出
    assert [gate.check(t, BEAT) for t in (0.1, 0.25, 0.49)] == [False] * 3
    # 到阈值：一条
    assert gate.check(0.5, BEAT) is True
    # 同一段卡顿的后续轮询不再出（要等 repeat_s=2 s）
    assert [gate.check(t, BEAT) for t in (0.55, 1.0, 2.0, 2.49)] == [False] * 4
    # 心跳恢复 → 重新布防
    assert gate.check(3.0, 3.0) is False
    # 下一次卡顿又是一条
    assert gate.check(3.5, 3.0) is True


def test_gate_repeats_while_stalled_and_caps_one_stall_at_five() -> None:
    gate = _gate()
    polls = (0.5, 1.0, 2.5, 2.6, 4.5, 4.6, 6.5, 8.5, 10.5, 12.5, 20.0, 40.0)
    assert [t for t in polls if gate.check(t, BEAT)] == [0.5, 2.5, 4.5, 6.5, 8.5]


def test_gate_caps_total_dumps_per_minute() -> None:
    gate = _gate()
    emitted: list[float] = []
    # 5 段卡顿 × 5 条 = 25 次尝试，全部落在同一个 60 s 窗口里 → 只出 20 条
    for episode in range(5):
        start = episode * 12.0
        for t in (start + 0.5, start + 2.5, start + 4.5, start + 6.5, start + 8.5):
            if gate.check(t, BEAT):
                emitted.append(t)
        # 段与段之间心跳恢复（重新布防）
        assert gate.check(start + 11.0, start + 11.0) is False
    assert len(emitted) == 20
    assert emitted[-1] == 44.5
    # 窗口过去（从第一条起算 60 s）之后恢复出数
    assert gate.check(60.5, BEAT) is True


def test_gate_does_not_burn_the_stall_budget_on_a_rate_limited_poll() -> None:
    gate = _gate()
    emitted: list[float] = []
    # 先在同一分钟里把 20 条额度用光（4 段 × 5 条）
    for episode in range(4):
        start = episode * 12.0
        for t in (start + 0.5, start + 2.5, start + 4.5, start + 6.5, start + 8.5):
            if gate.check(t, BEAT):
                emitted.append(t)
        assert gate.check(start + 11.0, start + 11.0) is False
    assert len(emitted) == 20
    # 额度用光之后来一段长卡顿：被限流拒掉的拍不占本段额度，窗口一翻篇就得
    # 接着出 —— 而不是被永久钉成静默（dump 风暴与长卡顿常常同源）。
    for t in (48.5, 50.5, 55.5, 59.0, 60.5, 62.5, 64.5):
        if gate.check(t, BEAT):
            emitted.append(t)
    assert emitted[20:] == [60.5, 62.5, 64.5]


def test_load1_falls_back_to_na(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(os, "getloadavg", lambda: (12.34, 1.0, 0.5))
    assert _load1() == "12.3"

    def unavailable() -> tuple[float, float, float]:
        raise OSError("loadavg unavailable")

    monkeypatch.setattr(os, "getloadavg", unavailable)
    assert _load1() == "n/a"

    monkeypatch.delattr(os, "getloadavg")
    assert _load1() == "n/a"


# ───────────────────────── 帧链格式 ─────────────────────────


def test_format_stack_caps_at_eight_frames() -> None:
    frames = _recurse(12).split(" <- ")
    assert len(frames) == 8
    assert all(frame.endswith(":_recurse") for frame in frames)


@pytest.mark.asyncio
async def test_format_stack_keeps_innermost_first_and_drops_the_tail() -> None:
    stack = _stack_here()
    frames = stack.split(" <- ")
    assert frames[0].endswith(":_stack_here")
    assert frames[1].endswith(
        ":test_format_stack_keeps_innermost_first_and_drops_the_tail"
    )
    # 不含 asyncio 的帧：尾巴是被「走到 asyncio 边界就停」裁掉的（不是靠 8 帧上限）
    assert "asyncio" not in stack

    # 整条链都在 asyncio 里（极端情况：阻塞在 C 扩展里）时不留空串
    frame = sys._getframe()
    while frame is not None and "asyncio" not in Path(frame.f_code.co_filename).parts:
        frame = frame.f_back
    assert frame is not None  # 协程的调用者一定是 asyncio
    assert format_stack(frame) == "<no python frame>"
    assert format_stack(None) == "<no frame>"


# ───────────────────────── 真循环集成 ─────────────────────────


@pytest.mark.skipif(
    not hasattr(sys, "_current_frames"), reason="sys._current_frames 是 CPython 的"
)
@pytest.mark.asyncio
async def test_real_stall_logs_the_blocking_frame(wing_warnings: list[str]) -> None:
    """按住循环 1.5 s（3× 阈值、< repeat_s）→ 至少一条带 `_block_the_loop` 的 WARNING。"""
    watchdog = LoopWatchdog()
    dumps_before = _dump_count()
    await watchdog.start()
    try:
        for _ in range(3):  # 极端负载下看门狗线程可能整段被饿死：多跑一轮，不假红
            _block_the_loop(1.5)
            await asyncio.sleep(0.3)  # 心跳恢复 → 重新布防
            stalls = [m for m in wing_warnings if ":_block_the_loop" in m]
            if stalls:
                break
    finally:
        await watchdog.stop()

    stalls = [m for m in wing_warnings if "事件循环卡顿" in m]
    assert stalls, wing_warnings
    assert any(":_block_the_loop" in message for message in stalls)
    # 最内层就是被按住的这个模块级函数（帧链「最内层在左」）
    assert any(
        message.split("：", 1)[1].split(" <- ", 1)[0].endswith(":_block_the_loop")
        for message in stalls
    )
    assert _dump_count() > dumps_before


@pytest.mark.skipif(
    not hasattr(sys, "_current_frames"), reason="sys._current_frames 是 CPython 的"
)
@pytest.mark.asyncio
async def test_stop_joins_the_thread_and_is_idempotent() -> None:
    watchdog = LoopWatchdog()
    await watchdog.start()
    await watchdog.start()  # 已在跑：不叠第二条心跳 / 第二个线程
    thread = watchdog._thread
    assert thread is not None and thread.is_alive()
    await watchdog.stop()
    assert not thread.is_alive()
    await watchdog.stop()  # 幂等
    await asyncio.sleep(0.01)  # 循环继续正常跑
    assert watchdog._task is None and watchdog._thread is None


@pytest.mark.asyncio
async def test_start_is_a_noop_without_current_frames(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.delattr(sys, "_current_frames", raising=False)
    watchdog = LoopWatchdog()
    await watchdog.start()
    assert watchdog._task is None and watchdog._thread is None
    await watchdog.stop()  # 半边状态也不该炸


@pytest.mark.asyncio
async def test_start_degrades_to_noop_when_the_thread_cannot_start(
    monkeypatch: pytest.MonkeyPatch, wing_warnings: list[str]
) -> None:
    """起不来线程就退回 no-op 并留一条日志 —— 不留「有 task、没线程」的半死状态。"""

    def no_threads(self: threading.Thread) -> None:
        raise RuntimeError("can't start new thread")

    monkeypatch.setattr(threading.Thread, "start", no_threads)
    watchdog = LoopWatchdog()
    await watchdog.start()
    assert watchdog._task is None
    assert watchdog._thread is None and watchdog._stop is None
    await watchdog.stop()  # 回滚干净 → stop() 无事可做，也不炸
    assert any("看门狗启动失败" in message for message in wing_warnings)


@pytest.mark.asyncio
async def test_watchdog_thread_reports_its_own_failure_and_exits(
    monkeypatch: pytest.MonkeyPatch, wing_warnings: list[str]
) -> None:
    """看门狗自己的 bug 要留一条日志（而不是静默地再无卡顿样本）。"""

    def boom() -> None:
        raise RuntimeError("tick exploded")

    watchdog = LoopWatchdog(threshold_s=0.001, poll_interval_s=0.01)
    monkeypatch.setattr(watchdog, "_tick", boom)
    await watchdog.start()
    try:
        thread = watchdog._thread
        assert thread is not None
        for _ in range(200):
            if not thread.is_alive():
                break
            await asyncio.sleep(0.01)
        assert not thread.is_alive()
    finally:
        await watchdog.stop()
    assert any("看门狗线程异常退出" in message for message in wing_warnings)
