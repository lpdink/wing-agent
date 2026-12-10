"""唤醒场景：创建期的校验矩阵与「重复登记 = 刷新」（公开契约的错误面）。

被守的语义（`POST /api/wake/create` + `wing/wake/service.py` 的校验段）：

- wire 形状先过 pydantic（未知 kind / 非整数 times → 422），到了端点再按**语义**拒：
  `session` 必须有 source、不带 spec；`timer` 不带 source、必须给 prompt 与 spec；
  `times` 只对周期型 spec 合法且必须 ≥ 1；目标 / 来源都不得解析不到——
  不存在回 404「not found」，归档区回 404「archived」（可行动的结论，不是同一句话）；
- 拒掉的请求不写入触发器，也不改会话元数据；
- 重复登记同一条订阅 = 刷新（`created=false`，id 不变），且 `times` / `prompt` 是
  三态：**没给 = 保持不变**，不是「重置成缺省」。这是 `wing run -r` 隐式登记不覆盖
  用户显式 `--times` / `-p` 的地方，也是"每登记一次就多一条投递路径"的反面。
"""

from __future__ import annotations

import asyncio
import time
from typing import Any

import pytest

from wing_probe import Probe, Turn
from wing_probe.driver import DriverHttpError

GUARD_MODEL = "probe/wake-guards"
CHILD_MODEL = "probe/wake-guards-child"
PARENT_MODEL = "probe/wake-guards-parent"

ACK = "ack"
HANDOFF = "handoff please"


async def _archive(probe: Probe, session_id: str) -> None:
    """把一个（已退订的）会话移进归档区。"""
    await probe.driver_required.http.request(
        "POST",
        "/api/session/archive",
        body={"session_id": session_id, "archived": True},
    )


def _delivered(probe: Probe, session_id: str, needle: str) -> list[str]:
    """会话落盘链里内容含 ``needle`` 的 user 消息正文。"""
    return [
        message.get("content") or ""
        for message in probe.history(session_id).messages()
        if message["role"] == "user" and needle in (message.get("content") or "")
    ]


async def _wait_deliveries(
    probe: Probe, session_id: str, needle: str, expected: int, *, within: float = 20.0
) -> list[str]:
    deadline = time.monotonic() + within
    seen: list[str] = []
    while time.monotonic() < deadline:
        seen = _delivered(probe, session_id, needle)
        if len(seen) >= expected:
            return seen
        await asyncio.sleep(0.05)
    raise AssertionError(f"{needle!r} delivered {len(seen)}x to {session_id}: {seen}")


async def _wake_row(probe: Probe, wake_id: int) -> dict[str, Any]:
    payload = await probe.driver_required.http.list_wakes(all=True)
    for wake in payload["wakes"]:
        if wake["id"] == wake_id:
            return wake
    raise AssertionError(f"wake #{wake_id} disappeared: {payload['wakes']}")


@pytest.mark.probe_env(models=[GUARD_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_create_guards_reject_bad_combinations(probe: Probe) -> None:
    """语义非法的组合一律 400（点名到字段），且不留任何触发器。"""
    source = await probe.session(model=GUARD_MODEL)
    target = await probe.session(model=GUARD_MODEL)
    http = probe.driver_required.http
    src, dst = source.session_id, target.session_id

    metadata_paths = [
        probe.env.session_dir(sid) / "metadata.json" for sid in (src, dst)
    ]
    before = [path.read_bytes() for path in metadata_paths]

    cases: list[tuple[dict[str, Any], str]] = [
        # session：source 必填、不带 spec
        (
            {"kind": "session", "target_session_id": dst},
            "session wake requires source_session_id",
        ),
        (
            {
                "kind": "session",
                "target_session_id": dst,
                "source_session_id": src,
                "spec": "in:5m",
            },
            "spec only applies to timer wakes",
        ),
        # timer：不带 source、prompt 与 spec 必填、times 只对周期型合法
        (
            {
                "kind": "timer",
                "target_session_id": dst,
                "source_session_id": src,
                "spec": "in:5m",
                "prompt": "x",
            },
            "timer wake does not take source_session_id",
        ),
        (
            {"kind": "timer", "target_session_id": dst, "spec": "in:5m"},
            "timer wake requires a prompt",
        ),
        (
            {
                "kind": "timer",
                "target_session_id": dst,
                "spec": "in:5m",
                "prompt": "x",
                "times": 2,
            },
            "times only applies to recurring specs",
        ),
        (
            {
                "kind": "timer",
                "target_session_id": dst,
                "spec": "every:5m",
                "prompt": "x",
                "times": 0,
            },
            "times must be >= 1",
        ),
        (
            {
                "kind": "timer",
                "target_session_id": dst,
                "spec": "every:5m",
                "prompt": "x",
                "times": -3,
            },
            "times must be >= 1",
        ),
        # target 必填（空串不是"随便挑一个"）
        (
            {
                "kind": "timer",
                "target_session_id": "  ",
                "spec": "in:5m",
                "prompt": "x",
            },
            "target_session_id is required",
        ),
        # on_events 的取值域与"不许为空"
        (
            {
                "kind": "session",
                "target_session_id": dst,
                "source_session_id": src,
                "on_events": "",
            },
            "on_events must not be empty",
        ),
        (
            {
                "kind": "session",
                "target_session_id": dst,
                "source_session_id": src,
                "on_events": " , ",
            },
            "on_events must not be empty",
        ),
        (
            {
                "kind": "session",
                "target_session_id": dst,
                "source_session_id": src,
                "on_events": "done,error",
            },
            "unknown on_events value",
        ),
    ]
    for body, fragment in cases:
        with pytest.raises(DriverHttpError) as failure:
            await http.request("POST", "/api/wake/create", body=body)
        assert failure.value.status == 400, (body, failure.value.call.render())
        detail = failure.value.call.response.get("detail", "")
        assert fragment in detail, (body, detail)

    # wire 形状本身由 schema 挡：未知 kind / 非整数 times 是 422，不是 400
    for body in (
        {"kind": "bogus", "target_session_id": dst},
        {
            "kind": "timer",
            "target_session_id": dst,
            "spec": "every:5m",
            "prompt": "x",
            "times": "many",
        },
    ):
        with pytest.raises(DriverHttpError) as failure:
            await http.request("POST", "/api/wake/create", body=body)
        assert failure.value.status == 422, (body, failure.value.call.render())

    assert (await http.list_wakes(all=True))["wakes"] == []
    assert [path.read_bytes() for path in metadata_paths] == before


@pytest.mark.probe_env(models=[GUARD_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_unresolvable_and_archived_sessions_are_404(probe: Probe) -> None:
    """不存在 → 404 not found；归档区 → 404 且文案指向「恢复它」。"""
    probe.register(GUARD_MODEL, Turn.of(text=ACK), Turn.of(text=ACK))
    target = await probe.session(model=GUARD_MODEL)
    http = probe.driver_required.http
    dst = target.session_id

    # 不存在的 id：字段名进文案（用户能对上是哪一侧写错了）
    for body, field in (
        (
            {
                "kind": "timer",
                "target_session_id": "20000101-000000-deadbeef",
                "spec": "in:5m",
                "prompt": "x",
            },
            "target_session_id",
        ),
        (
            {
                "kind": "session",
                "target_session_id": dst,
                "source_session_id": "20000101-000000-deadbeef",
            },
            "source_session_id",
        ),
    ):
        with pytest.raises(DriverHttpError) as failure:
            await http.request("POST", "/api/wake/create", body=body)
        assert failure.value.status == 404, failure.value.call.render()
        detail = failure.value.call.response.get("detail", "")
        assert field in detail and "not found" in detail, detail

    # 归档区：同一侧的 404，但结论是「已归档」（可行动）而不是「不存在」
    archived = await probe.session(model=GUARD_MODEL)
    turn = await archived.chat("i will be archived")
    assert turn.data["subtype"] == "success", turn.data
    archived_id = archived.session_id
    driver = probe.driver_required
    await driver.http.unsubscribe(archived_id, driver.client_id)
    await _archive(probe, archived_id)

    for body, field in (
        (
            {
                "kind": "timer",
                "target_session_id": archived_id,
                "spec": "in:5m",
                "prompt": "x",
            },
            "target_session_id",
        ),
        (
            {
                "kind": "session",
                "target_session_id": dst,
                "source_session_id": archived_id,
            },
            "source_session_id",
        ),
    ):
        with pytest.raises(DriverHttpError) as failure:
            await http.request("POST", "/api/wake/create", body=body)
        assert failure.value.status == 404, failure.value.call.render()
        detail = failure.value.call.response.get("detail", "")
        assert field in detail and "archived" in detail, detail

    assert (await http.list_wakes(all=True))["wakes"] == []


@pytest.mark.probe_env(models=[CHILD_MODEL, PARENT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_reregister_refreshes_quota_and_prompt_intent(probe: Probe) -> None:
    """重复登记只刷新：id 不变、`times` 与 `prompt` 保持调用方的最新意图。

    `on_events` 先规范化（`ask,done` 与 `done,ask` 是同一条订阅的身份）——所以第二次
    用缺省值登记仍然命中第一行。刷新**不重置**配额与正文：这里是 `--times 2` +
    自定义正文 `handoff please`，两次收口各投一次之后才终结，且第三次收口什么都不投。
    """
    probe.register(
        CHILD_MODEL,
        Turn.of(text="first"),
        Turn.of(text="second"),
        Turn.of(text="third"),
    )
    probe.register(PARENT_MODEL, *[Turn.of(text=ACK) for _ in range(8)])

    child = await probe.session(model=CHILD_MODEL)
    parent = await probe.session(model=PARENT_MODEL)
    http = probe.driver_required.http

    first_call = await http.create_wake(
        kind="session",
        target_session_id=parent.session_id,
        source_session_id=child.session_id,
        on_events="ask,done",
        prompt=HANDOFF,
        times=2,
    )
    assert first_call["created"] is True, first_call
    created = first_call["wake"]
    assert created["on_events"] == "done,ask", created  # 规范顺序，不跟输入走
    assert created["prompt"] == HANDOFF, created

    # 隐式登记（缺省 on_events / 无 prompt / 无 times）→ 命中同一行，只刷新。
    # `created=false` 是调用契约的一部分：调用方**不得**把它当成自己的东西去撤销
    # （`wing run -r` 的补偿取消只允许撤掉本次新建的那一行）。
    second_call = await http.create_wake(
        kind="session",
        target_session_id=parent.session_id,
        source_session_id=child.session_id,
    )
    assert second_call["created"] is False, second_call
    again = second_call["wake"]
    assert again["id"] == created["id"], (again, created)
    assert again["prompt"] == HANDOFF, again  # 正文没被刷新清回内置信封
    active = (await http.list_wakes())["wakes"]
    assert [w["id"] for w in active] == [created["id"]], active

    # 第一次收口：投自定义正文（不是内置信封），配额 2 → 1，仍武装
    await child.chat("one")
    await _wait_deliveries(probe, parent.session_id, HANDOFF, expected=1)
    first = await _wake_row(probe, created["id"])
    assert (first["state"], first["fire_count"]) == ("active", 1), first

    # 第二次收口：配额归零 → done
    await child.chat("two")
    delivered = await _wait_deliveries(probe, parent.session_id, HANDOFF, expected=2)
    assert delivered == [HANDOFF, HANDOFF], delivered
    finished = await _wait_state(probe, created["id"], "done")
    assert finished["fire_count"] == 2, finished

    # 第三次收口：终态不再投递（不是"配额没到"而是整条终结）
    await child.chat("three")
    await asyncio.sleep(1.0)
    assert len(_delivered(probe, parent.session_id, HANDOFF)) == 2
    assert (await _wake_row(probe, created["id"]))["fire_count"] == 2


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
