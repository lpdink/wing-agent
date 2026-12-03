"""唤醒场景：后台逐出的两道守卫（自动 reaper 的判定面）。

唤醒与逐出共用同一套"这个会话能不能被动"的事实（订阅 / 在跑的轮次 / 排队输入），
所以这里的断言放在同一族里：逐出收走的是**内存缓存**，收不走"正在用"和"收走即毁"的会话。

被守的语义（`SessionReaper.sweep` + `SessionManager._blocked_reason`）：

- **总开关**：`sessions.eviction.enabled=false` 时 reaper 不扫描——空闲超过 TTL 的会话
  仍在内存里（`/api/session/list` 的 status 仍是 `idle`，不是 `inactive`）；
- **在跑的轮次**：一个**没有订阅**的会话（不会被"订阅中"这条钉住）在轮次进行时不被逐出，
  轮次结束、空闲超过 TTL 之后才被收走——同一个会话的两次观测把"status 钉住"与
  "订阅钉住"分开（订阅方向由 `test_session_eviction.py` 覆盖）；
- **非持久后端**：memory 后端逐出即数据销毁，扫描必须跳过它（空闲再久也不动）。

逐出只看内存态：磁盘不动，被收走的会话下一次被需要时按需水合。
"""

from __future__ import annotations

import asyncio
import time
from typing import Any

import pytest

from wing_probe import Probe, Turn

EVICT_MODEL = "probe/wake-reaper"
MEMORY_MODEL = "probe/wake-reaper-memory"

ACK = "ack"

#: 逐出：TTL 与扫描都压到亚秒，总开关关掉。
EVICTION_OFF: dict = {
    "eviction": {
        "enabled": False,
        "idle_ttl_seconds": 0.3,
        "sweep_interval_seconds": 0.3,
    }
}

#: 逐出：同一对数值，但总开关打开。
EVICTION_ON: dict = {
    "eviction": {
        "enabled": True,
        "idle_ttl_seconds": 0.3,
        "sweep_interval_seconds": 0.3,
    }
}


async def _status(probe: Probe, session_id: str) -> str | None:
    """``/api/session/list`` 里的运行时状态（未加载 = ``inactive``）。"""
    payload = await probe.driver_required.http.request("GET", "/api/session/list")
    for entry in payload.get("sessions", []):
        if entry.get("id") == session_id:
            return entry.get("status")
    return None


async def _wait_status(
    probe: Probe, session_id: str, expected: str, *, within: float = 20.0
) -> None:
    deadline = time.monotonic() + within
    observed: str | None = None
    while time.monotonic() < deadline:
        observed = await _status(probe, session_id)
        if observed == expected:
            return
        await asyncio.sleep(0.05)
    raise AssertionError(
        f"session {session_id} stayed {observed!r}, expected {expected!r}"
    )


async def _create_memory_session(probe: Probe) -> str:
    created = await probe.driver_required.http.request(
        "POST",
        "/api/session/create",
        body={"backend": "memory", "agent": {"model_id": MEMORY_MODEL}},
    )
    session_id: Any = created["session_id"]
    return str(session_id)


@pytest.mark.probe_env(models=[EVICT_MODEL], sessions=EVICTION_OFF)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_eviction_disabled_keeps_idle_sessions_in_memory(probe: Probe) -> None:
    """`sessions.eviction.enabled=false`：reaper 不扫描，空闲会话不被逐出。"""
    probe.register(EVICT_MODEL, Turn.of(text=ACK), Turn.of(text=ACK))
    session = await probe.session(model=EVICT_MODEL)
    await session.chat("stay loaded")
    driver = probe.driver_required
    await driver.http.unsubscribe(session.session_id, driver.client_id)

    # TTL 0.3s、扫描 0.3s：开关打开的话这段时间早就逐出了（逐出后 status 是 inactive）
    await asyncio.sleep(1.5)
    assert await _status(probe, session.session_id) == "idle"
    # 仍在内存：重新订阅后照常跑下一轮（被逐出的会话要重新水合，事件流是新的）
    await driver.http.subscribe(session.session_id, driver.client_id)
    await session.chat("still here")
    assert len(probe.history(session).messages()) >= 4


@pytest.mark.probe_env(models=[EVICT_MODEL], sessions=EVICTION_ON)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_eviction_sweep_pins_a_running_turn_then_collects_it(
    probe: Probe,
) -> None:
    """同一个**未订阅**会话：轮次在飞时不被收走，静息超过 TTL 之后被收走。"""
    probe.register(
        EVICT_MODEL,
        # ≈1.8s 的长回合：跨越数个扫描周期（interval 0.3s）
        Turn.of(text="slow reply " * 8, chunk=8, delay=0.15),
        Turn.of(text=ACK),
    )
    driver = probe.driver_required
    session = await driver.session(model=EVICT_MODEL, subscribe=False)

    await session.send("long turn please")
    await _wait_status(probe, session.session_id, "working")
    await asyncio.sleep(0.8)  # 数个扫描周期：轮次还在跑
    assert await _status(probe, session.session_id) == "working"

    # 轮次结束、没有任何订阅 → 空闲超过 TTL 后被后台扫描收走（内存态回收）
    await _wait_status(probe, session.session_id, "inactive")
    # 磁盘不动：重新订阅按需水合，历史仍然完整
    await driver.http.subscribe(session.session_id, driver.client_id)
    assert [m["role"] for m in probe.history(session).messages()] == [
        "user",
        "assistant",
    ]


@pytest.mark.probe_env(models=[MEMORY_MODEL], sessions=EVICTION_ON)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_eviction_sweep_skips_a_non_durable_session(probe: Probe) -> None:
    """memory 后端的空闲会话不被逐出（逐出即数据销毁）。"""
    probe.register(MEMORY_MODEL, Turn.of(text=ACK), Turn.of(text=ACK))
    driver = probe.driver_required
    session_id = await _create_memory_session(probe)
    session = await driver.attach(session_id)
    await session.chat("memory session")
    await driver.http.unsubscribe(session_id, driver.client_id)

    # TTL 0.3s + 扫描 0.3s：这段时间足够收走一个可收回的会话
    await asyncio.sleep(1.5)
    assert await _status(probe, session_id) == "idle"
    # 没有被逐出 = 数据还在：重新订阅后照常跑下一轮
    await driver.http.subscribe(session_id, driver.client_id)
    still = await session.chat("still mine")
    assert still.data["subtype"] == "success", still.data
    assert still.data["result"] == ACK, still.data
