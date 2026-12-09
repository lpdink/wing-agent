"""唤醒场景：``spec`` 是公开语法（规范化回显 / 排期换算 / 非法即 400）。

被守的语义（`wing/wake/spec.py` + `POST /api/wake/create`）：

- spec 文本落库前被**规范化**：`in:90m` 与 `in:1h30m` 是同一条（用户不会在回执里看到
  自己没输入过的写法）；`at:` 回显成本地 ISO；`daily:` 回显成 `HH:MM`；
- 排期按 kind 换算：`in`/`every` = now + 时长；`at` = 该时刻；`daily` = **下一个本地
  ``hh:mm``**（当天的还没过就是今天，过了就是明天）——这是「每天 07:00 叫我」的唯一
  正确解释，也是最容易写错一天的地方；
- 非法 spec 一律 400 且**什么都不落库**（校验在物化之前）。

断言的锚：HTTP 响应体的 `spec` / `created_at` / `next_fire_at`（网关宿主的本地 naive ISO）
与 `/api/wake/list` 的回显一致性。相对排期以发出请求至登记创建的区间为锚，
每日排期以同一份回执的 `created_at` 为锚。
"""

from __future__ import annotations

from datetime import datetime, timedelta
from typing import Any

import pytest

from wing_probe import Probe
from wing_probe.driver import DriverHttpError

SPEC_MODEL = "probe/wake-spec"

#: 一次成功创建的回执（只取断言需要的字段）。
WakeRow = dict[str, Any]


def _parse(iso: str) -> datetime:
    """wire 上的本地 naive ISO → ``datetime``（``at`` / ``next_fire_at`` 同一口径）。"""
    return datetime.fromisoformat(iso)


def _local_iso(moment: datetime) -> str:
    return moment.replace(microsecond=0).isoformat()


def _next_daily(hour: int, minute: int, *, now: datetime) -> datetime:
    """``daily:HH:MM`` 的下一次触发（本地时区；已过则明天）——产品语义的独立复述。"""
    target = now.replace(hour=hour, minute=minute, second=0, microsecond=0)
    if target <= now:
        target += timedelta(days=1)
    return target


def _daily_candidates(hour: int, minute: int, wake: WakeRow) -> set[str]:
    """期望的 ``next_fire_at``：以回执自己的 ``created_at`` 为基准算下一次本地时刻。

    两个候选只差 1 秒：`create` 里首轮排期与 `created_at` 是两次时钟读取，
    若恰好跨过 ``hh:mm:00`` 这条分界，两者分别落在今天 / 明天——不再是墙钟依赖。
    """
    created = _parse(wake["created_at"])
    return {
        _local_iso(_next_daily(hour, minute, now=created)),
        _local_iso(_next_daily(hour, minute, now=created - timedelta(seconds=1))),
    }


def _since_created(wake: WakeRow) -> timedelta:
    """``next_fire_at`` 相对 ``created_at`` 的距离（两次时钟读取，差在毫秒级）。"""
    return _parse(wake["next_fire_at"]) - _parse(wake["created_at"])


def _assert_relative_schedule(
    wake: WakeRow, *, requested_at: datetime, seconds: int
) -> None:
    # 网关先计算排期，再物化草稿和落库；调度或磁盘等待可能发生在两次读钟之间。
    scheduled_at = _parse(wake["next_fire_at"]) - timedelta(seconds=seconds)
    earliest = requested_at - timedelta(milliseconds=1)  # wire 为毫秒精度
    created_at = _parse(wake["created_at"])
    assert earliest <= scheduled_at <= created_at, (earliest, scheduled_at, wake)


@pytest.mark.probe_env(models=[SPEC_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_spec_text_is_normalized_and_scheduled_per_kind(probe: Probe) -> None:
    """四种 spec 各自的回显与首轮排期（时长规范化 / at 原样 / daily 下一次本地时刻）。"""
    session = await probe.session(model=SPEC_MODEL)
    http = probe.driver_required.http
    target = session.session_id

    # ── in / every：时长被规范化成唯一写法，排期 = 网关处理请求的时刻 + 时长 ──
    requested_at = datetime.now()
    in_wake = (
        await http.create_wake(
            kind="timer", target_session_id=target, spec="in:90m", prompt="once"
        )
    )["wake"]
    assert in_wake["spec"] == "in:1h30m", in_wake
    _assert_relative_schedule(in_wake, requested_at=requested_at, seconds=90 * 60)

    requested_at = datetime.now()
    every_wake = (
        await http.create_wake(
            kind="timer",
            target_session_id=target,
            spec="every:5400s",
            prompt="tick",
            times=2,
        )
    )["wake"]
    assert every_wake["spec"] == "every:1h30m", every_wake
    _assert_relative_schedule(every_wake, requested_at=requested_at, seconds=90 * 60)

    # ── at：非规范 ISO（空格分隔、无秒）回显成规范形态，排期就是那个时刻 ──
    at_wake = (
        await http.create_wake(
            kind="timer",
            target_session_id=target,
            spec="at:2027-03-01 09:00",
            prompt="at once",
        )
    )["wake"]
    assert at_wake["spec"] == "at:2027-03-01T09:00:00", at_wake
    assert at_wake["next_fire_at"] == "2027-03-01T09:00:00", at_wake

    # ── daily：当天还没到 → 今天；已经过了 → 明天 ──
    ahead = (datetime.now() + timedelta(minutes=10)).replace(second=0, microsecond=0)
    ahead_wake = (
        await http.create_wake(
            kind="timer",
            target_session_id=target,
            spec=f"daily:{ahead.hour:02d}:{ahead.minute:02d}",
            prompt="daily ahead",
        )
    )["wake"]
    assert ahead_wake["spec"] == f"daily:{ahead.hour:02d}:{ahead.minute:02d}", (
        ahead_wake
    )
    assert ahead_wake["next_fire_at"] in _daily_candidates(
        ahead.hour, ahead.minute, ahead_wake
    ), ahead_wake

    past = (datetime.now() - timedelta(minutes=10)).replace(second=0, microsecond=0)
    past_wake = (
        await http.create_wake(
            kind="timer",
            target_session_id=target,
            spec=f"daily:{past.hour}:{past.minute:02d}",
            prompt="daily past",
        )
    )["wake"]
    # 已经过去的时刻 = 明天这个点（回显补零成两位小时）
    assert past_wake["spec"] == f"daily:{past.hour:02d}:{past.minute:02d}", past_wake
    assert past_wake["next_fire_at"] in _daily_candidates(
        past.hour, past.minute, past_wake
    ), past_wake
    assert _since_created(past_wake) > timedelta(hours=23), (
        f"daily 时刻已过却没有顺延到明天：{past_wake}"
    )

    # 列表回显与创建回执逐字一致（同一份 spec 只有一个写法）
    listed = {w["id"]: w for w in (await http.list_wakes())["wakes"]}
    for wake in (in_wake, every_wake, at_wake, ahead_wake, past_wake):
        assert listed[wake["id"]]["spec"] == wake["spec"], (listed[wake["id"]], wake)
        assert listed[wake["id"]]["next_fire_at"] == wake["next_fire_at"], listed[
            wake["id"]
        ]


@pytest.mark.probe_env(models=[SPEC_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_invalid_specs_are_400_and_persist_nothing(probe: Probe) -> None:
    """非法 spec 的错误面：400 + 点名 + 一条都不落库。"""
    session = await probe.session(model=SPEC_MODEL)
    http = probe.driver_required.http
    target = session.session_id

    cases: list[tuple[dict[str, Any], str]] = [
        # 没有前缀 / 空 body / 未知前缀
        ({"spec": "1h30m"}, "invalid wake spec"),
        ({"spec": "in:"}, "invalid wake spec"),
        ({"spec": "fortnight:5m"}, "unknown wake spec kind"),
        # 时长：尾随垃圾 / 前导垃圾 / 未知单位 / 非正值
        ({"spec": "in:10m!"}, "invalid duration"),
        ({"spec": "in:x10m"}, "invalid duration"),
        ({"spec": "in:1x"}, "invalid duration"),
        ({"spec": "in:0s"}, "duration must be > 0"),
        # at / daily 的时刻解析
        ({"spec": "at:next-tuesday"}, "invalid at time"),
        ({"spec": "daily:25:00"}, "invalid daily time"),
        ({"spec": "daily:7:5"}, "invalid daily time"),
        # timer 必须有 spec
        ({"spec": None}, "timer wake requires a spec"),
    ]
    for overrides, fragment in cases:
        body: dict[str, Any] = {"prompt": "x"}
        body.update(overrides)
        with pytest.raises(DriverHttpError) as failure:
            await http.create_wake(kind="timer", target_session_id=target, **body)
        assert failure.value.status == 400, (overrides, failure.value.call.render())
        detail = failure.value.call.response.get("detail", "")
        assert fragment in detail, (overrides, detail)

    # 非法请求不该在库里留下任何东西（校验发生在物化之前）
    assert (await http.list_wakes(all=True))["wakes"] == []
    # 会话没被物化（草稿仍是草稿：没有 metadata）
    assert not (probe.env.session_dir(target) / "metadata.json").exists()
