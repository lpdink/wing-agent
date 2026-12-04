"""唤醒场景：``wing.db`` 不可用时唤醒**如实不可用**（503 / 空列表），且不拖垮会话。

被守的语义（`WakeService.install/create/cancel` + `routes/wake.py` 的错误映射）：

- 唤醒的持久性是 `wing.db` 给的：库打不开时服务**整体不武装**（不订阅事件、不起调度），
  启动期留一行 ``wake disabled``；
- 此时创建与取消都必须回 **503**（不是 500、也不是 404）——"库坏了"与"没这条触发器"
  是两种结论，前者不能让用户以为取消成功了、也不能让 `wing run` 以为登记成功；
  列表照常应答、内容为空（读不到 ≠ 报错）；
- 降级只影响唤醒这一条旁路：同一进程里普通会话照常跑完一轮（收口、事件、落盘都正常）。

库路径在网关**启动前**就被占成一个目录（`pre_start_dirs`）：唤醒服务在进程启动期就要
拿这个库判"要不要武装"，所以"打不开"这个现场只能在 spawn 之前摆好。
"""

from __future__ import annotations

import pytest

from wing_probe import Probe, Turn
from wing_probe.driver import DriverHttpError

DEGRADED_MODEL = "probe/wake-degraded"

ACK = "ack"


@pytest.mark.probe_env(models=[DEGRADED_MODEL], pre_start_dirs=["core/wing.db"])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_wake_endpoints_are_503_without_a_usable_db(probe: Probe) -> None:
    """创建 / 取消 → 503（区别对待"没这条"）；列表为空；会话照常跑。"""
    db_path = probe.env.wing_home / "core" / "wing.db"
    assert db_path.is_dir(), "库路径没有被提前占成目录"

    probe.register(DEGRADED_MODEL, Turn.of(text=ACK), Turn.of(text=ACK))
    session = await probe.session(model=DEGRADED_MODEL)
    http = probe.driver_required.http

    with pytest.raises(DriverHttpError) as create_failure:
        await http.create_wake(
            kind="timer",
            target_session_id=session.session_id,
            spec="in:30m",
            prompt="never registered",
        )
    assert create_failure.value.status == 503, create_failure.value.call.render()
    create_detail = create_failure.value.call.response.get("detail", "")
    assert "wake unavailable" in create_detail and "wing.db" in create_detail, (
        create_detail
    )

    # 取消不存在的 id 也要 503：降级时"查不到"与"库坏了"同形，不能报成 404
    with pytest.raises(DriverHttpError) as cancel_failure:
        await http.cancel_wake(4242)
    assert cancel_failure.value.status == 503, cancel_failure.value.call.render()
    assert "wake unavailable" in cancel_failure.value.call.response.get("detail", "")

    # 列表可读、内容为空（降级库里没有触发器，不是读失败）
    assert (await http.list_wakes(all=True))["wakes"] == []
    assert (await http.list_wakes())["wakes"] == []

    # 唤醒降级不拖垮会话：一轮照常成功收口
    result = await session.chat("does the gateway still work?")
    assert result.data["subtype"] == "success", result.data
    session.watch.assert_never("error")

    # 启动期如实留痕：唤醒整体不武装
    logs = sorted((probe.env.wing_home / "core" / "logs").glob("wing_*.log"))
    assert logs, "后端日志文件缺失"
    text = "\n".join(
        path.read_text(encoding="utf-8", errors="replace") for path in logs
    )
    assert "wake disabled" in text
    assert db_path.is_dir(), "库位置被改写成文件了"
