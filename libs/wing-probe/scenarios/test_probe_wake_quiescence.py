"""唤醒场景：``done`` 的静息判据（`wing/wake/quiescence.py`）的两条边。

被守的语义：

- ``done`` 断言的是「这一层**不会再自己动**」。一个会话收口时 inbox 里已经排上了下一轮
  输入（它马上会再跑一轮），那一次 ``done`` 就**押住**：不投递、不扣配额、保持武装。
  证据是投递内容——押住的是第一轮，最终送达的是**最后一轮**的收口（正文来自第二轮的
  结果，而不是第一轮）；
- 唤醒图里的**环**（A 订阅 B、B 订阅 A）由 visited 收敛：判据有界返回「静息」并正常
  投递，不会把唤醒永久挂住。环上的另一支被取消之后，那条线也不再投递。

两条都用真会话跑：判据的输入是 `session_will_run_again`（在跑的轮次 / 排队的输入），
假 ports 覆盖不到它。剧本把「第一轮还在跑」这段时间撑到亚秒级，留足排队输入的窗口。
"""

from __future__ import annotations

import asyncio
import time
from typing import Any

import pytest

from wing_probe import Probe, Turn

CHILD_MODEL = "probe/wake-quiescence-child"
PARENT_MODEL = "probe/wake-quiescence-parent"
MUTUAL_A_MODEL = "probe/wake-quiescence-mutual-a"
MUTUAL_B_MODEL = "probe/wake-quiescence-mutual-b"

ACK = "ack"

#: 第一轮的长正文：36 字符 / 每片 2 字符 × 120ms ≈ 2.2s。
#: 窗口要宽：排队输入若落在这一轮的 drain 之前就会并进同一轮，断言随之失去区分度。
SLOW_TEXT = "slow turn streaming its way through"
SLOW_CHUNK = 2
SLOW_DELAY = 0.12
QUEUE_AFTER_SECONDS = 0.5

SECOND_RESULT = "second result"


def _envelopes(probe: Probe, session_id: str) -> list[str]:
    return [
        message.get("content") or ""
        for message in probe.history(session_id).messages()
        if message["role"] == "user"
        and "[wing] session" in (message.get("content") or "")
    ]


async def _wake_row(probe: Probe, wake_id: int) -> dict[str, Any]:
    payload = await probe.driver_required.http.list_wakes(all=True)
    for wake in payload["wakes"]:
        if wake["id"] == wake_id:
            return wake
    raise AssertionError(f"wake #{wake_id} disappeared: {payload['wakes']}")


async def _wait_envelopes(
    probe: Probe, session_id: str, *, expected: int, within: float = 20.0
) -> list[str]:
    """等到落盘链里有 ``expected`` 条唤醒信封（投递消息的提交晚于账本行）。"""
    deadline = time.monotonic() + within
    seen: list[str] = []
    while time.monotonic() < deadline:
        seen = _envelopes(probe, session_id)
        if len(seen) >= expected:
            return seen
        await asyncio.sleep(0.05)
    raise AssertionError(
        f"delivered {len(seen)} envelope(s), expected {expected}: {seen}"
    )


async def _wait_state(
    probe: Probe, wake_id: int, state: str, *, within: float = 20.0
) -> dict[str, Any]:
    deadline = time.monotonic() + within
    row: dict[str, Any] = {}
    while time.monotonic() < deadline:
        row = await _wake_row(probe, wake_id)
        if row["state"] == state:
            return row
        await asyncio.sleep(0.05)
    raise AssertionError(f"wake #{wake_id} stayed {row.get('state')!r}: {row}")


@pytest.mark.probe_env(models=[CHILD_MODEL, PARENT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_done_is_held_while_the_session_still_has_queued_input(
    probe: Probe,
) -> None:
    """收口时还有排队的输入 → 这一次 done 押住；最后一轮收口才投递。"""
    probe.register(
        CHILD_MODEL,
        Turn.of(text=SLOW_TEXT, chunk=SLOW_CHUNK, delay=SLOW_DELAY),
        Turn.of(text=SECOND_RESULT),
    )
    probe.register(PARENT_MODEL, *[Turn.of(text=ACK) for _ in range(6)])

    child = await probe.session(model=CHILD_MODEL)
    parent = await probe.session(model=PARENT_MODEL)
    wake = (
        await probe.driver_required.http.create_wake(
            kind="session",
            target_session_id=parent.session_id,
            source_session_id=child.session_id,
        )
    )["wake"]

    # 第一轮还在跑的时候排上第二条输入：收口那一刻 inbox 非空（"还会再跑一轮"）
    first = asyncio.create_task(child.chat("slow one"))
    await asyncio.sleep(QUEUE_AFTER_SECONDS)
    await child.send("queued one")
    await first

    # 先等落盘的投递，再读账本行：投递消息的提交晚于账本行，只读一次会抢跑
    envelopes = await _wait_envelopes(probe, parent.session_id, expected=1)
    finished = await _wait_state(probe, wake["id"], "done")
    assert finished["fire_count"] == 1, finished
    assert len(envelopes) == 1, envelopes  # 押住的那次没有投递，最终只有一条
    assert f"Last message:\n{SECOND_RESULT}" in envelopes[0], envelopes[0]
    assert SLOW_TEXT not in envelopes[0], (
        f"投递的是第一轮（应当被押住）而不是最后一轮：{envelopes[0]}"
    )

    # 押住不是丢弃：第二轮的收口真的驱动了父会话
    assert (await _wake_row(probe, wake["id"]))["fire_count"] == 1


@pytest.mark.probe_env(models=[MUTUAL_A_MODEL, MUTUAL_B_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_mutual_subscriptions_converge_and_cancel_stops_the_other_side(
    probe: Probe,
) -> None:
    """A↔B 互订阅：判据绕环有界收敛（照常投递），取消另一支后那条线不再投。"""
    probe.register(MUTUAL_A_MODEL, *[Turn.of(text=f"a reply {i}") for i in range(6)])
    probe.register(
        MUTUAL_B_MODEL,
        Turn.of(text=SLOW_TEXT, chunk=SLOW_CHUNK, delay=SLOW_DELAY),
        Turn.of(text=SECOND_RESULT),
        Turn.of(text=SECOND_RESULT),
    )

    a = await probe.session(model=MUTUAL_A_MODEL)
    b = await probe.session(model=MUTUAL_B_MODEL)
    http = probe.driver_required.http
    to_b = (
        await http.create_wake(
            kind="session",
            target_session_id=b.session_id,
            source_session_id=a.session_id,
        )
    )["wake"]
    to_a = (
        await http.create_wake(
            kind="session",
            target_session_id=a.session_id,
            source_session_id=b.session_id,
        )
    )["wake"]

    # A 收口：图里 A→B→A 是个环，判据必须收敛（不挂住）并照常投递
    await a.chat("hello from a")
    delivered = await b.watch.expect(
        "user_message_accepted",
        where=lambda event: "finished" in (event.data.get("content") or ""),
        within=20,
    )
    assert f"[wing] session {a.session_id} finished" in (
        delivered.data.get("content") or ""
    ), delivered.data
    assert (await _wait_state(probe, to_b["id"], "done"))["fire_count"] == 1

    # B 的这一轮还在跑：立刻取消反向订阅 → B 收口时那一支不再投递
    assert (await http.cancel_wake(to_a["id"]))["canceled"] is True
    await b.watch.expect("turn_result", within=20)
    await asyncio.sleep(1.0)
    assert _envelopes(probe, a.session_id) == []
    assert (await _wake_row(probe, to_a["id"]))["fire_count"] == 0
    assert _envelopes(probe, b.session_id) and len(_envelopes(probe, b.session_id)) == 1
