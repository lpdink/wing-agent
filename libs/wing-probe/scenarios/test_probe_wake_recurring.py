"""唤醒场景：周期型定时器的配额（`--times N` 让心跳有限）。

被守的语义（`WakeService.fire_timer` + `store.record_fire`）：

- `every:<interval>` + `times=N` 每到点投一次 timer 信封（`#<序号>` 逐次递增），
  预算归零那一刻整条终结（`state=done`，排期清空）——**不多投一次**；
- 终结是终局：再过一个间隔也不会有 `#N+1`（`fire_count` 停在 N）。

断言的锚：落盘 `history.jsonl` 里的信封正文（序号 + 正文原文）与 `/api/wake/list` 的
`state` / `fire_count` / `next_fire_at`。间隔取 1s：三次投递窗口足够宽，又不会把场景拖慢。
"""

from __future__ import annotations

import asyncio
import time
from typing import Any

import pytest

from wing_probe import Probe, Turn

PARENT_MODEL = "probe/wake-recurring-parent"

ACK = "ack"
TICK_PROMPT = "tick"
TICK_SPEC = "every:1s"


def _envelopes(probe: Probe, session_id: str) -> list[str]:
    return [
        message.get("content") or ""
        for message in probe.history(session_id).messages()
        if message["role"] == "user" and TICK_PROMPT in (message.get("content") or "")
    ]


async def _wake_row(probe: Probe, wake_id: int) -> dict[str, Any]:
    payload = await probe.driver_required.http.list_wakes(all=True)
    for wake in payload["wakes"]:
        if wake["id"] == wake_id:
            return wake
    raise AssertionError(f"wake #{wake_id} disappeared: {payload['wakes']}")


async def _wait_envelopes(
    probe: Probe, session_id: str, expected: list[str], *, within: float = 20.0
) -> list[str]:
    """等到落盘链里出现 ``expected`` 条投递（投递消息的提交晚于账本行）。"""
    deadline = time.monotonic() + within
    seen: list[str] = []
    while time.monotonic() < deadline:
        seen = _envelopes(probe, session_id)
        if len(seen) >= len(expected):
            return seen
        await asyncio.sleep(0.05)
    raise AssertionError(
        f"delivered {len(seen)} envelope(s), expected {len(expected)}: {seen}"
    )


async def _wait_done(
    probe: Probe, wake_id: int, *, within: float = 25.0
) -> dict[str, Any]:
    deadline = time.monotonic() + within
    row: dict[str, Any] = {}
    while time.monotonic() < deadline:
        row = await _wake_row(probe, wake_id)
        if row["state"] == "done":
            return row
        await asyncio.sleep(0.05)
    raise AssertionError(f"wake #{wake_id} never finished its quota: {row}")


@pytest.mark.probe_env(models=[PARENT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_recurring_timer_stops_after_its_quota(probe: Probe) -> None:
    """`every:1s --times 2` → `#1`、`#2`，然后终结且不再投第三次。"""
    probe.register(PARENT_MODEL, *[Turn.of(text=ACK) for _ in range(8)])
    parent = await probe.session(model=PARENT_MODEL)
    http = probe.driver_required.http

    created = (
        await http.create_wake(
            kind="timer",
            target_session_id=parent.session_id,
            spec=TICK_SPEC,
            prompt=TICK_PROMPT,
            times=2,
        )
    )["wake"]
    assert created["spec"] == TICK_SPEC, created
    assert created["next_fire_at"], created

    finished = await _wait_done(probe, created["id"])
    assert finished["fire_count"] == 2, finished
    assert finished["next_fire_at"] is None, finished  # 终结后没有"下一次"

    # 序号逐次递增，正文是 prompt 原文。
    # 先等落盘的投递（账本行写在前、user 消息的提交在后：只读一次会抢跑）。
    expected = [
        f"[wing] scheduled wake ({TICK_SPEC}, #1)\n\n{TICK_PROMPT}",
        f"[wing] scheduled wake ({TICK_SPEC}, #2)\n\n{TICK_PROMPT}",
    ]
    await _wait_envelopes(probe, parent.session_id, expected)
    assert _envelopes(probe, parent.session_id) == expected

    # 终局：再等两个间隔也不会冒出第三次
    await asyncio.sleep(2.5)
    assert (await _wake_row(probe, created["id"]))["fire_count"] == 2
    assert len(_envelopes(probe, parent.session_id)) == 2
