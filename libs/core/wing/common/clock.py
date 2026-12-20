"""Injectable monotonic time for gateway policies and deterministic tests."""

from __future__ import annotations

import asyncio
import inspect
import time
from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from typing import Protocol, TypeVar, cast


class Clock(Protocol):
    """Monotonic policy time, wall time for telemetry, and cooperative waits."""

    def monotonic(self) -> float:
        """Return the monotonic time used by deadlines and schedules."""

    def wall_time(self) -> float:
        """Return Unix time for logs and metrics only."""

    async def sleep(self, delay: float) -> None:
        """Wait for logical time, or yield once when ``delay`` is zero."""

    async def yield_once(self) -> None:
        """Give the event loop one scheduling opportunity without advancing time."""


class RealClock:
    """Production clock backed by the running event loop and the system clock."""

    def __init__(self) -> None:
        self._loop: asyncio.AbstractEventLoop | None = None

    def monotonic(self) -> float:
        if self._loop is None:
            try:
                self._loop = asyncio.get_running_loop()
            except RuntimeError:
                return time.monotonic()
        return self._loop.time()

    def wall_time(self) -> float:
        return time.time()

    async def sleep(self, delay: float) -> None:
        if delay <= 0:
            await self.yield_once()
            return
        await asyncio.sleep(delay)

    async def yield_once(self) -> None:
        await asyncio.sleep(0)


@dataclass(frozen=True, slots=True)
class Deadline:
    """An absolute monotonic cutoff shared by all phases of one operation."""

    clock: Clock
    at: float

    @classmethod
    def after(cls, clock: Clock, timeout: float) -> Deadline:
        return cls(clock, clock.monotonic() + timeout)

    def remaining(self) -> float:
        return max(0.0, self.at - self.clock.monotonic())

    def expired(self) -> bool:
        return self.clock.monotonic() >= self.at

    def overdue(self) -> float:
        return max(0.0, self.clock.monotonic() - self.at)

    async def sleep_until(self) -> None:
        remaining = self.remaining()
        if remaining > 0:
            await self.clock.sleep(remaining)


_T = TypeVar("_T")


class DeadlineTimeoutError(TimeoutError):
    """The shared application deadline expired before an operation completed."""


async def wait_for_deadline(awaitable: Awaitable[_T], deadline: Deadline) -> _T:
    """Await an operation until a shared deadline while preserving cancellation."""
    if deadline.expired():
        if inspect.iscoroutine(awaitable):
            awaitable.close()
        raise DeadlineTimeoutError
    if isinstance(deadline.clock, RealClock):
        try:
            async with asyncio.timeout_at(deadline.at):
                return await awaitable
        except TimeoutError:
            if deadline.expired():
                raise DeadlineTimeoutError from None
            raise

    operation = asyncio.ensure_future(awaitable)
    timer = asyncio.create_task(deadline.sleep_until())
    try:
        done, _ = await asyncio.wait(
            {operation, timer}, return_when=asyncio.FIRST_COMPLETED
        )
        if operation in done:
            timer.cancel()
            await asyncio.gather(timer, return_exceptions=True)
            return operation.result()
        operation.cancel()
        await asyncio.gather(operation, return_exceptions=True)
        raise DeadlineTimeoutError
    except BaseException:
        if not operation.done():
            operation.cancel()
        if not timer.done():
            timer.cancel()
        await asyncio.gather(operation, timer, return_exceptions=True)
        raise


class VirtualClock:
    """A manually advanced clock that does not replace global asyncio scheduling."""

    def __init__(self, *, start: float = 0.0, wall_start: float | None = None) -> None:
        self._now = start
        self._wall_start = time.time() if wall_start is None else wall_start
        self._waiters: list[tuple[float, asyncio.Future[None]]] = []

    def monotonic(self) -> float:
        return self._now

    def wall_time(self) -> float:
        return self._wall_start + self._now

    async def sleep(self, delay: float) -> None:
        if delay <= 0:
            await self.yield_once()
            return
        loop = asyncio.get_running_loop()
        waiter = loop.create_future()
        entry = (self._now + delay, waiter)
        self._waiters.append(entry)
        self._waiters.sort(key=lambda item: item[0])
        try:
            await waiter
        finally:
            if entry in self._waiters:
                self._waiters.remove(entry)

    async def yield_once(self) -> None:
        await asyncio.sleep(0)

    def advance(self, seconds: float) -> None:
        """Advance logical time and wake waits whose absolute deadline has passed."""
        if seconds < 0:
            raise ValueError(f"cannot move virtual time backwards: {seconds}")
        self._now += seconds
        ready = [entry for entry in self._waiters if entry[0] <= self._now]
        self._waiters = [entry for entry in self._waiters if entry[0] > self._now]
        for _, waiter in ready:
            if not waiter.done():
                waiter.set_result(None)

    async def run_until_idle(self) -> None:
        """Run ready tasks without advancing virtual time or waiting for I/O."""
        loop = asyncio.get_running_loop()
        ready = getattr(loop, "_ready", None)
        if ready is None:
            raise RuntimeError(
                "virtual clock requires an event loop with a ready queue"
            )
        for _ in range(1000):
            await asyncio.sleep(0)
            if not ready:
                return
        raise RuntimeError("virtual clock did not become idle")


def coerce_clock(clock: Clock | Callable[[], float] | None) -> Clock:
    """Adapt the repository's existing callable clock parameters to the port."""
    if clock is None:
        return RealClock()
    if callable(clock):
        callback = cast(Callable[[], float], clock)
        real = RealClock()

        class CallableClock:
            def monotonic(self) -> float:
                return callback()

            def wall_time(self) -> float:
                return real.wall_time()

            async def sleep(self, delay: float) -> None:
                await real.sleep(delay)

            async def yield_once(self) -> None:
                await real.yield_once()

        return CallableClock()
    return clock
