"""唤醒场景：隐式登记的防环（``cycle_guard``），投递能力不受影响。

被守的语义（`POST /api/wake/create` + `wing/wake/cycles.py`）：

- 派发形状的订阅（子收口 → 叫醒父）在武装时，**隐式**反向登记（`cycle_guard=true`，
  `wing run -r <父>` 缺省 notify 的形状）被 409 ``wake_cycle`` 拒绝——结构化错误码，
  不落库、不物化草稿；
- **显式**创建（不带 guard）不做防环：同一条反向边照建（明确意图照单全收）；
- 防环只拦登记，不拦消息：子会话给父会话的汇报照常送达、父照常跑一轮；子的收口
  沿派发订阅叫醒父**恰好一次**，父的收口不会反过来叫醒子（没有那条被拒的边）——
  两者不再成环。
"""

from __future__ import annotations

import asyncio
import time

import pytest

from wing_probe import DriverHttpError, Probe, Turn

CHILD_MODEL = "probe/wake-cycle-child"
PARENT_MODEL = "probe/wake-cycle-parent"

REPORT = "progress report: parser patched"
ACK = "ack"


async def _wait_user_message(
    probe: Probe, session_id: str, needle: str, *, within: float = 20.0
) -> str:
    """等到落盘链里出现一条含 ``needle`` 的 user 消息，返回正文。"""
    deadline = time.monotonic() + within
    while time.monotonic() < deadline:
        for message in probe.history(session_id).messages():
            content = message.get("content") or ""
            if message["role"] == "user" and needle in content:
                return content
        await asyncio.sleep(0.05)
    raise AssertionError(f"{needle!r} never landed in {session_id}")


@pytest.mark.probe_env(models=[CHILD_MODEL, PARENT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_guarded_reverse_registration_is_409_and_leaves_nothing(
    probe: Probe,
) -> None:
    """隐式反向登记被拒（409 wake_cycle，不落库）；显式反向登记照建。"""
    parent = await probe.session(model=PARENT_MODEL)
    child = await probe.session(model=CHILD_MODEL)
    http = probe.driver_required.http

    # 派发形状：子收口叫醒父（wing run 的隐式 notify 在空图上登记，guard 放行）。
    dispatch = await http.create_wake(
        kind="session",
        target_session_id=parent.session_id,
        source_session_id=child.session_id,
        cycle_guard=True,
    )
    assert dispatch["created"] is True

    # 子给父传消息时的隐式反向登记：闭环 → 409 + 结构化码。
    with pytest.raises(DriverHttpError) as failure:
        await http.create_wake(
            kind="session",
            target_session_id=child.session_id,
            source_session_id=parent.session_id,
            cycle_guard=True,
        )
    assert failure.value.status == 409, failure.value.call.render()
    assert failure.value.call.response.get("error") == "wake_cycle"
    assert "would loop them" in failure.value.call.response.get("detail", "")

    # 拒绝不落库：库里只有派发那一条。
    assert len((await http.list_wakes(all=True))["wakes"]) == 1

    # 显式创建（不带 guard）不做防环：同一条反向边照建。
    explicit = await http.create_wake(
        kind="session",
        target_session_id=child.session_id,
        source_session_id=parent.session_id,
    )
    assert explicit["created"] is True
    assert len((await http.list_wakes(all=True))["wakes"]) == 2


@pytest.mark.probe_env(models=[CHILD_MODEL, PARENT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_report_is_delivered_and_the_pair_does_not_loop(probe: Probe) -> None:
    """防环只拦登记不拦消息：汇报照常送达，子的收口只叫醒父一次，父不反叫子。"""
    probe.register(CHILD_MODEL, Turn.of(text="patched the parser"))
    probe.register(PARENT_MODEL, *[Turn.of(text=ACK) for _ in range(4)])
    parent = await probe.session(model=PARENT_MODEL)
    child = await probe.session(model=CHILD_MODEL)
    http = probe.driver_required.http

    dispatch = await http.create_wake(
        kind="session",
        target_session_id=parent.session_id,
        source_session_id=child.session_id,
        cycle_guard=True,
    )

    # 子会话给父汇报（`wing run -r <父> -p "汇报"` 的 HTTP 面）：隐式反向登记
    # 被拒，但消息照发——父收到汇报并真跑一轮。
    with pytest.raises(DriverHttpError) as failure:
        await http.create_wake(
            kind="session",
            target_session_id=child.session_id,
            source_session_id=parent.session_id,
            cycle_guard=True,
        )
    assert failure.value.status == 409
    await parent.send(REPORT, origin_session_id=child.session_id)
    assert await _wait_user_message(probe, parent.session_id, REPORT) == REPORT
    await parent.watch.expect("turn_result", within=20)

    # 子收口 → 派发订阅叫醒父恰好一次（done 配额 1，送达即终结）。
    result = await child.chat("do the thing")
    assert result.data["subtype"] == "success", result.data
    envelope = await _wait_user_message(
        probe, parent.session_id, f"[wing] session {child.session_id} finished"
    )
    assert "Last message:\npatched the parser" in envelope, envelope
    await parent.watch.expect("turn_result", within=20)

    # 父的收口不反叫子：库里没有反向边，派发触发器已终结，子从未收到唤醒消息。
    assert (await http.list_wakes())["wakes"] == []
    finished = (await http.list_wakes(all=True))["wakes"]
    assert [wake["id"] for wake in finished] == [dispatch["wake"]["id"]]
    assert finished[0]["state"] == "done" and finished[0]["fire_count"] == 1
    child_user_messages = [
        message
        for message in probe.history(child).messages()
        if message["role"] == "user"
    ]
    assert [m["content"] for m in child_user_messages] == ["do the thing"]
