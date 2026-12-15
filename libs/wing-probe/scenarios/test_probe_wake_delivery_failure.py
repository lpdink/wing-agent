"""唤醒场景：投递失败 = 终态 `failed`（不重试、不影响 source、原因可读）。

被守的语义（`WakeService._deliver` / `_describe_failure` + `store.set_state`）：到点的
投递如果目标**已经不可解析**，唤醒以 `state=failed`
收场，并把原因写进 `last_error`；它不重试、不排队、也不让 source 付出任何代价。

现场怎么造（全走公开契约，不碰内部存储）：

1. `POST /api/session/create {"backend": "memory"}` —— 一个只存在于进程内的目标；
2. 给它登记一条一次性 timer（`in:1s`）——创建期的可解析性校验与持久性承诺都通过；
3. `kill -9` + 重启：新进程里 memory 会话不存在了，而触发器还在 `wing.db` 里；
4. 启动恢复补发这条错过的一次性触发 → 投递抛 `LookupError` → 终态 `failed`。

断言锚在 `/api/wake/list?all=true`（`state` / `last_error` / `fire_count` / `next_fire_at`）
与 `/metrics`（`wing_wake_deliveries_total{outcome="failed"}`）——后者是失败的公共计数面。
"""

from __future__ import annotations

import asyncio
import time
from typing import Any

import pytest
from _metrics_helpers import scrape_metrics

from wing_probe import Probe, Turn

MODEL = "probe/wake-vanished-target"

ACK = "ack"

#: 停机时长：必须 > 一次性 trigger 的 1s 排期（让它变成"错过的那一条"）。
DOWN_SECONDS = 2.5


async def _wake_row(probe: Probe, wake_id: int) -> dict[str, Any]:
    payload = await probe.driver_required.http.list_wakes(all=True)
    for wake in payload["wakes"]:
        if wake["id"] == wake_id:
            return wake
    raise AssertionError(f"wake #{wake_id} disappeared: {payload['wakes']}")


async def _wait_state(
    probe: Probe, wake_id: int, state: str, *, within: float = 25.0
) -> dict[str, Any]:
    deadline = time.monotonic() + within
    row: dict[str, Any] = {}
    while time.monotonic() < deadline:
        row = await _wake_row(probe, wake_id)
        if row["state"] == state:
            return row
        await asyncio.sleep(0.05)
    raise AssertionError(f"wake #{wake_id} stayed {row.get('state')!r}: {row}")


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.timeout(180)
@pytest.mark.asyncio
async def test_delivery_to_a_vanished_target_ends_as_failed(probe: Probe) -> None:
    """目标随重启蒸发 → 恢复补发时投递失败 → `failed` + `last_error`，不重试。"""
    probe.register(MODEL, Turn.of(text=ACK))
    http = probe.driver_required.http
    created = await http.request(
        "POST",
        "/api/session/create",
        body={"backend": "memory", "agent": {"model_id": MODEL}},
    )
    target = created["session_id"]

    wake = (
        await http.create_wake(
            kind="timer",
            target_session_id=target,
            spec="in:1s",
            prompt="deliver to a ghost",
        )
    )["wake"]
    assert wake["state"] == "active", wake

    # 硬杀 + 停机超过排期：这条一次性触发重启后必须补发，而目标已经不在了
    await probe.env.kill_gateway()
    await asyncio.sleep(DOWN_SECONDS)
    await probe.restart_gateway()

    failed = await _wait_state(probe, wake["id"], "failed")
    assert failed["fire_count"] == 0, failed  # 一次都没成功投递
    assert failed["next_fire_at"] is None, failed  # 终态没有"下一次"
    # 不钉异常类名：`SessionNotFound`（`LookupError` 的子类）与基类都表达同一件事。
    assert "Session not found" in (failed["last_error"] or ""), failed

    # 终局：不重试（失败不是"待会儿再试一次"）
    await asyncio.sleep(1.5)
    after = await _wake_row(probe, wake["id"])
    assert after["state"] == "failed", after
    assert after["fire_count"] == 0, after

    # 失败投递在公共指标面被计数
    metrics = await scrape_metrics(probe.driver_required.http)
    assert (
        metrics.value("wing_wake_deliveries_total", kind="timer", outcome="failed") >= 1
    )
