"""Clock port tests keep logical time, scheduling, and cancellation distinct."""

from __future__ import annotations

import asyncio
import json
from pathlib import Path

import pytest

from wing.common.clock import Deadline, VirtualClock, wait_for_deadline
from wing.common.with_retry import with_retry
from wing.gateway.loop_watchdog import LoopWatchdog
from wing.gateway.remote_tools import RemoteToolManager
from wing.provider.factory import create_provider
from wing.provider.transport import parse_sse_stream
from wing.config import ProviderConfig
from wing.schema import ToolError
from wing.session import SessionManager
from wing.store import MemorySessionStore


@pytest.mark.asyncio
async def test_virtual_clock_requires_explicit_advance_and_yield() -> None:
    clock = VirtualClock()
    sleeper = asyncio.create_task(clock.sleep(60))

    await clock.run_until_idle()
    assert not sleeper.done()
    clock.advance(60)
    assert not sleeper.done()

    await clock.run_until_idle()
    assert sleeper.done()


@pytest.mark.asyncio
async def test_expired_deadline_closes_a_new_coroutine() -> None:
    clock = VirtualClock()

    async def operation() -> None:
        await asyncio.sleep(0)

    with pytest.raises(TimeoutError):
        await wait_for_deadline(operation(), Deadline.after(clock, -1))


@pytest.mark.asyncio
async def test_deadline_timeout_cancels_operation_and_keeps_cancel_distinct() -> None:
    clock = VirtualClock()
    operation = asyncio.create_task(
        wait_for_deadline(asyncio.Event().wait(), Deadline.after(clock, 5))
    )
    await clock.run_until_idle()
    clock.advance(5)
    await clock.run_until_idle()

    with pytest.raises(TimeoutError):
        await operation

    cancelled = asyncio.create_task(
        wait_for_deadline(asyncio.Event().wait(), Deadline.after(clock, 5))
    )
    await clock.run_until_idle()
    cancelled.cancel()
    with pytest.raises(asyncio.CancelledError):
        await cancelled


@pytest.mark.asyncio
async def test_provider_factory_preserves_the_injected_clock() -> None:
    clock = VirtualClock()
    provider = create_provider(
        ProviderConfig(
            name="clock-test",
            protocol="openai",
            base_url="https://api.example.com/v1",
            api_key="test-key",
        ),
        clock=clock,
    )
    try:
        assert provider.clock is clock
    finally:
        await provider.aclose()


@pytest.mark.asyncio
async def test_retry_uses_virtual_backoff_without_global_sleep_patch() -> None:
    clock = VirtualClock()
    attempts = 0

    @with_retry(max_retries=2, base_delay=1, clock=clock)
    async def flaky() -> str:
        nonlocal attempts
        attempts += 1
        if attempts < 3:
            raise RuntimeError("retry")
        return "ok"

    task = asyncio.create_task(flaky())
    await clock.run_until_idle()
    assert attempts == 1
    clock.advance(1)
    await clock.run_until_idle()
    assert attempts == 2
    clock.advance(2)
    await clock.run_until_idle()
    assert await task == "ok"


@pytest.mark.asyncio
async def test_sse_idle_uses_logical_deadline() -> None:
    clock = VirtualClock()

    async def chunks():
        yield "data: incomplete"
        await clock.sleep(100)
        yield " still incomplete"

    task = asyncio.create_task(
        anext(parse_sse_stream(chunks(), timeout=10, clock=clock))
    )
    await clock.run_until_idle()
    clock.advance(10)
    await clock.run_until_idle()

    with pytest.raises(TimeoutError, match="stalled"):
        await task


@pytest.mark.asyncio
async def test_scheduler_stop_uses_the_shared_deadline() -> None:
    from wing.background import BackgroundScheduler, PeriodicJob

    clock = VirtualClock()
    entered = asyncio.Event()
    scheduler = BackgroundScheduler(clock=clock)

    async def slow_job() -> None:
        entered.set()
        await clock.sleep(100)

    scheduler.add_job(PeriodicJob("slow", 10, slow_job, initial_delay_seconds=0))
    scheduler.start()
    await clock.run_until_idle()
    await entered.wait()

    stopping = asyncio.create_task(scheduler.stop(Deadline.after(clock, 1)))
    await clock.run_until_idle()
    clock.advance(1)
    await clock.run_until_idle()
    with pytest.raises(TimeoutError):
        await stopping
    assert scheduler._task is None


@pytest.mark.asyncio
async def test_scheduler_uses_virtual_periods() -> None:
    from wing.background import BackgroundScheduler, PeriodicJob

    clock = VirtualClock()
    runs: list[int] = []
    scheduler = BackgroundScheduler(clock=clock)
    scheduler.add_job(PeriodicJob("tick", 10, lambda: runs.append(1)))
    scheduler.start()

    await clock.run_until_idle()
    assert runs == []
    clock.advance(10)
    await clock.run_until_idle()
    assert runs == [1]
    await scheduler.stop()


@pytest.mark.asyncio
async def test_remote_tool_cancellation_releases_the_send_lock() -> None:
    class WaitingWS:
        async def send_text(self, payload: str) -> None:
            await asyncio.Event().wait()

    clock = VirtualClock()
    manager = RemoteToolManager(timeout=5, clock=clock)
    manager.attach("host", WaitingWS())
    task = asyncio.create_task(manager._dispatch("host", "Read", {}))
    await clock.run_until_idle()
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task
    assert not manager._send_locks["host"].locked()


@pytest.mark.asyncio
async def test_remote_tool_budget_covers_send_and_rejects_late_reply() -> None:
    class SlowWS:
        def __init__(self, clock: VirtualClock) -> None:
            self.clock = clock
            self.call_id: str | None = None

        async def send_text(self, payload: str) -> None:
            self.call_id = json.loads(payload)["call_id"]
            await self.clock.sleep(4)

    clock = VirtualClock()
    manager = RemoteToolManager(timeout=5, clock=clock)
    ws = SlowWS(clock)
    manager.attach("host", ws)
    task = asyncio.create_task(manager._dispatch("host", "Read", {}))
    await clock.run_until_idle()
    clock.advance(4)
    await clock.run_until_idle()
    assert ws.call_id is not None
    clock.advance(1)
    await clock.run_until_idle()

    with pytest.raises(ToolError, match="timed out"):
        await task
    assert not manager.resolve_result("host", ws.call_id, "late", False)


@pytest.mark.asyncio
async def test_teardown_deadline_reports_session_task() -> None:
    clock = VirtualClock()
    manager = SessionManager(
        {"memory": MemorySessionStore()}, default_backend="memory", clock=clock
    )
    session = manager.create_session()

    async def slow_close() -> None:
        await clock.sleep(100)

    session.aclose = slow_close  # type: ignore[method-assign]
    manager.evict(session.session_id, reason="test")
    teardown_task = next(iter(manager._teardowns))
    waiter = asyncio.create_task(manager.wait_teardowns(Deadline.after(clock, 1)))
    await clock.run_until_idle()
    clock.advance(1)
    await clock.run_until_idle()

    with pytest.raises(TimeoutError, match=f"teardown:{session.session_id}"):
        await waiter
    assert teardown_task.cancelled()


@pytest.mark.asyncio
async def test_watchdog_accepts_injected_clock() -> None:
    watchdog = LoopWatchdog(clock=VirtualClock(), beat_interval_s=1)
    await watchdog.start()
    await watchdog.stop()


def test_migrated_modules_have_no_direct_policy_clock_calls() -> None:
    root = Path(__file__).parents[1] / "wing"
    files = (
        "background/scheduler.py",
        "common/with_retry.py",
        "provider/transport.py",
        "gateway/remote_tools.py",
        "gateway/loop_watchdog.py",
    )
    forbidden = (
        "asyncio.sleep(",
        "asyncio.wait_for(",
        "asyncio.timeout(",
        "asyncio.timeout_at(",
        "time.monotonic(",
        "loop.time(",
    )
    for relative in files:
        source = (root / relative).read_text()
        assert not any(token in source for token in forbidden), relative
