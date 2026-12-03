"""唤醒场景：进程重启后的错过补偿（一次性补发一次 / 周期型只重新对齐）。

被守的语义（`WakeService.recover_missed`，恢复的唯一事实来源是 `wing.db` 的排期）：

- 停机窗口里**已经到点**的定时触发，新进程启动时按 kind 分岔：
  一次性（`in` / `at`）→ **补发一次**然后终结；周期型（`every` / `daily`）→ **一次都不投**，
  从启动时刻重新对齐下一次（推进一律从 now 起算，绝不追债式连发）；
- 周期型的「重新对齐」是可观测的：重启后 `next_fire_at` 落在**未来**（原始排期早已在
  过去），并且 `fire_count` 仍是 0，直到新排期真的到点；
- `at:` 给了一个过去的时刻 = 「现在就触发」（不是永远不触发）。

停机必须用 `kill -9`（`probe.env.kill_gateway()`）：优雅收尾会把到点的触发先发掉，
"错过"这个现场就造不出来。重启后旧句柄不再收事件，断言锚在 `/api/wake/list` 与落盘
`history.jsonl` 上。
"""

from __future__ import annotations

import asyncio
import time
from datetime import datetime, timedelta
from typing import Any, Callable

import pytest

from wing_probe import Probe, Turn

PARENT_MODEL = "probe/wake-recover-parent"

ACK = "ack"
ONCE_PROMPT = "compensate me"
TICK_PROMPT = "heartbeat"
LATE_PROMPT = "late at"

#: 停机时长：必须 > 一次性 trigger 的 1s 排期，也必须 > 周期型的 2s 排期（否则谈不上"错过"）。
DOWN_SECONDS = 2.6

#: 周期型间隔：不小于停机窗口，让「重启后立刻读」与「重新对齐后真的触发」两件事不重叠。
TICK_SPEC = "every:2s"


def _envelopes(probe: Probe, session_id: str) -> list[str]:
    """该会话收到的唤醒信封（内置信封都以 ``[wing]`` 开头）。"""
    return [
        message.get("content") or ""
        for message in probe.history(session_id).messages()
        if message["role"] == "user" and "[wing]" in (message.get("content") or "")
    ]


async def _wake_row(probe: Probe, wake_id: int) -> dict[str, Any]:
    payload = await probe.driver_required.http.list_wakes(all=True)
    for wake in payload["wakes"]:
        if wake["id"] == wake_id:
            return wake
    raise AssertionError(f"wake #{wake_id} disappeared: {payload['wakes']}")


async def _until(
    probe: Probe,
    wake_id: int,
    *,
    check: Callable[[dict[str, Any]], bool],
    what: str,
    within: float = 25.0,
) -> dict[str, Any]:
    deadline = time.monotonic() + within
    row: dict[str, Any] = {}
    while time.monotonic() < deadline:
        row = await _wake_row(probe, wake_id)
        if check(row):
            return row
        await asyncio.sleep(0.05)
    raise AssertionError(f"wake #{wake_id} never {what} (within {within:.0f}s): {row}")


@pytest.mark.probe_env(models=[PARENT_MODEL])
@pytest.mark.timeout(180)
@pytest.mark.asyncio
async def test_restart_compensates_one_shots_once_and_realigns_missed_recurring(
    probe: Probe,
) -> None:
    """错过的一次性补发一次；错过的周期型从重启时刻重新对齐、一次都不补。"""
    probe.register(PARENT_MODEL, *[Turn.of(text=ACK) for _ in range(12)])
    parent = await probe.session(model=PARENT_MODEL)
    http = probe.driver_required.http

    once = (
        await http.create_wake(
            kind="timer",
            target_session_id=parent.session_id,
            spec="in:1s",
            prompt=ONCE_PROMPT,
        )
    )["wake"]
    tick = (
        await http.create_wake(
            kind="timer",
            target_session_id=parent.session_id,
            spec=TICK_SPEC,
            prompt=TICK_PROMPT,
            times=2,
        )
    )["wake"]

    # 硬杀：两条都还没到点（1s / 2s），收尾一行都没跑
    await probe.env.kill_gateway()
    await asyncio.sleep(DOWN_SECONDS)
    await probe.restart_gateway()

    # ── 一次性：补发一次并终结（配额 1 用掉、排期清空）──
    compensated = await _until(
        probe,
        once["id"],
        check=lambda row: row["state"] == "done",
        what="finished after compensation",
    )
    assert compensated["fire_count"] == 1, compensated
    assert compensated["next_fire_at"] is None, compensated
    once_envelopes = [
        text for text in _envelopes(probe, parent.session_id) if ONCE_PROMPT in text
    ]
    assert once_envelopes == [f"[wing] scheduled wake (in:1s, #1)\n\n{ONCE_PROMPT}"], (
        once_envelopes
    )

    # ── 周期型：不补发，从重启时刻重新对齐（原始排期已在过去）──
    realigned = await _wake_row(probe, tick["id"])
    assert realigned["state"] == "active", realigned
    assert realigned["fire_count"] == 0, realigned
    next_fire = datetime.fromisoformat(realigned["next_fire_at"])
    assert next_fire > datetime.now() + timedelta(seconds=1), (
        f"周期型没有从重启时刻重新对齐：{realigned}"
    )
    assert next_fire < datetime.now() + timedelta(seconds=10), realigned
    # 窗口内一次都不投（错过的 tick 不追）
    await asyncio.sleep(1.0)
    assert (await _wake_row(probe, tick["id"]))["fire_count"] == 0
    assert not [t for t in _envelopes(probe, parent.session_id) if TICK_PROMPT in t]

    # ── 重新对齐的那一次到点后照常触发（#1，且只有一次）──
    fired = await _until(
        probe,
        tick["id"],
        check=lambda row: row["fire_count"] >= 1,
        what="fired on the realigned schedule",
    )
    assert fired["fire_count"] == 1, fired
    tick_envelopes = [
        text for text in _envelopes(probe, parent.session_id) if TICK_PROMPT in text
    ]
    assert tick_envelopes == [
        f"[wing] scheduled wake ({TICK_SPEC}, #1)\n\n{TICK_PROMPT}"
    ], tick_envelopes

    # 取消后不再触发（调度循环确实按库里的排期工作）
    assert (await probe.driver_required.http.cancel_wake(tick["id"]))[
        "canceled"
    ] is True
    await asyncio.sleep(1.0)
    assert (await _wake_row(probe, tick["id"]))["fire_count"] == 1


@pytest.mark.probe_env(models=[PARENT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_at_spec_in_the_past_fires_immediately(probe: Probe) -> None:
    """``at:`` 给过去的时刻 = 现在就触发一次（不是永远不触发、也不连发）。"""
    probe.register(PARENT_MODEL, *[Turn.of(text=ACK) for _ in range(4)])
    parent = await probe.session(model=PARENT_MODEL)
    http = probe.driver_required.http

    moment = (datetime.now() - timedelta(hours=1)).replace(microsecond=0)
    created = (
        await http.create_wake(
            kind="timer",
            target_session_id=parent.session_id,
            spec=f"at:{moment.isoformat()}",
            prompt=LATE_PROMPT,
        )
    )["wake"]
    assert created["spec"] == f"at:{moment.isoformat()}", created

    finished = await _until(
        probe,
        created["id"],
        check=lambda row: row["state"] == "done",
        what="fired for a past instant",
        within=20.0,
    )
    assert finished["fire_count"] == 1, finished

    await asyncio.sleep(1.0)
    envelopes = [
        text for text in _envelopes(probe, parent.session_id) if LATE_PROMPT in text
    ]
    assert envelopes == [
        f"[wing] scheduled wake (at:{moment.isoformat()}, #1)\n\n{LATE_PROMPT}"
    ], envelopes
