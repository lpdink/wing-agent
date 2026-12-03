"""唤醒场景：归档 = 冻结（唤醒联动的唯一 L4 入口）与后台扫描的两条守卫。

被守的语义：

- **归档联动**：会话一旦进归档区就不可 resume / send，再唤醒它只会落到 `failed`。
  所以归档时把 source **或** target 命中该会话的 active 触发器全部取消（显式归档与
  自动归档共用同一条联动）：`state=canceled`、`next_fire_at` 清空、`fire_count` 不动，
  之后 source 再收口也不会投递；
- **自动归档的联动**：`sessions.archive.idle_days` 到点的磁盘会话被后台扫描收走时，
  挂在它身上的触发器同样被取消（不是"归档了但触发器还在武装"）；
- **逐出总开关**：`sessions.eviction.enabled=false` 时 reaper 不扫描——空闲超过 TTL
  的会话仍在内存里（`/api/session/list` 的 status 仍是 `idle`，不是 `inactive`）。

三个用例都用真网关（sweep 由 `BackgroundScheduler` 驱动，秒级间隔），素材是"纯磁盘
会话"（与 `test_session_archive.py` 同一手法：直接写一份很久以前的 metadata）。
"""

from __future__ import annotations

import asyncio
import json
import time
from pathlib import Path
from typing import Any

import pytest

from wing_probe import Probe, Turn

ARCHIVE_MODEL = "probe/wake-archive-link"
SWEEP_MODEL = "probe/wake-archive-sweep"
EVICT_MODEL = "probe/wake-archive-evict"

ACK = "ack"

#: 自动归档：0.00002 天 ≈ 1.7s（阈值够小才在场景寿命内到点，又远大于一次 HTTP 往返）。
FAST_SWEEP: dict = {
    "archive": {
        "idle_days": 0.00002,
        "sweep_interval_seconds": 0.5,
        "startup_delay_seconds": 0,
    }
}

#: 逐出：TTL 与扫描都压到亚秒，但总开关关掉。
EVICTION_OFF: dict = {
    "eviction": {
        "enabled": False,
        "idle_ttl_seconds": 0.3,
        "sweep_interval_seconds": 0.3,
    }
}

OLD_TIMESTAMP = "2020-01-01T00:00:00"

POLL_DEADLINE = 30.0
POLL_INTERVAL = 0.1


def _seed_stale_session(probe: Probe, session_id: str) -> Path:
    """直接落盘一份"很久以前"的会话（不经网关）——自动 sweep 的输入素材。"""
    session_dir = probe.env.session_dir(session_id)
    session_dir.mkdir(parents=True, exist_ok=True)
    metadata = {
        "session_name": f"old-{session_id}",
        "last_interaction": OLD_TIMESTAMP,
    }
    (session_dir / "metadata.json").write_text(json.dumps(metadata), encoding="utf-8")
    (session_dir / "history.jsonl").write_text(
        json.dumps({"role": "user", "content": "old", "uuid": f"u-{session_id}"})
        + "\n",
        encoding="utf-8",
    )
    return session_dir


async def _archive(probe: Probe, session_id: str) -> dict[str, Any]:
    return await probe.driver_required.http.request(
        "POST",
        "/api/session/archive",
        body={"session_id": session_id, "archived": True},
    )


async def _archived_ids(probe: Probe) -> set[str]:
    payload = await probe.driver_required.http.request("GET", "/api/session/archive")
    return {entry["id"] for entry in payload.get("sessions", [])}


async def _live_ids(probe: Probe) -> set[str]:
    payload = await probe.driver_required.http.request("GET", "/api/session/list")
    return {entry["id"] for entry in payload.get("sessions", [])}


async def _wait_archived(probe: Probe, session_id: str) -> None:
    deadline = time.monotonic() + POLL_DEADLINE
    while time.monotonic() < deadline:
        if session_id in await _archived_ids(probe):
            return
        await asyncio.sleep(POLL_INTERVAL)
    raise AssertionError(
        f"session {session_id} was never archived by the sweep"
        f"（archived={sorted(await _archived_ids(probe))}）"
    )


async def _wake_row(probe: Probe, wake_id: int) -> dict[str, Any]:
    payload = await probe.driver_required.http.list_wakes(all=True)
    for wake in payload["wakes"]:
        if wake["id"] == wake_id:
            return wake
    raise AssertionError(f"wake #{wake_id} disappeared: {payload['wakes']}")


async def _status(probe: Probe, session_id: str) -> str | None:
    payload = await probe.driver_required.http.request("GET", "/api/session/list")
    for entry in payload.get("sessions", []):
        if entry.get("id") == session_id:
            return entry.get("status")
    return None


@pytest.mark.probe_env(models=[ARCHIVE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_explicit_archive_cancels_triggers_on_both_sides(probe: Probe) -> None:
    """归档一个会话：以它为 source 或 target 的触发器全部取消，之后不再投递。"""
    probe.register(ARCHIVE_MODEL, *[Turn.of(text=ACK) for _ in range(6)])
    keeper = await probe.session(model=ARCHIVE_MODEL)  # 被订阅的一侧
    doomed = await probe.session(model=ARCHIVE_MODEL)  # 会被归档的一侧
    await doomed.chat("i will be archived")
    http = probe.driver_required.http
    driver = probe.driver_required
    await driver.http.unsubscribe(doomed.session_id, driver.client_id)

    into_doomed = (
        await http.create_wake(
            kind="session",
            target_session_id=doomed.session_id,
            source_session_id=keeper.session_id,
        )
    )["wake"]
    out_of_doomed = (
        await http.create_wake(
            kind="session",
            target_session_id=keeper.session_id,
            source_session_id=doomed.session_id,
        )
    )["wake"]
    timer = (
        await http.create_wake(
            kind="timer",
            target_session_id=doomed.session_id,
            spec="in:30m",
            prompt="never arrives",
        )
    )["wake"]
    assert len((await http.list_wakes())["wakes"]) == 3

    archived = await _archive(probe, doomed.session_id)
    assert archived["archived"] is True and archived["changed"] is True, archived
    assert doomed.session_id in await _archived_ids(probe)
    assert doomed.session_id not in await _live_ids(probe)

    # 三个方向（target / source / timer-target）都被联动取消，且排期被清空
    assert (await http.list_wakes())["wakes"] == []
    for wake in (into_doomed, out_of_doomed, timer):
        row = await _wake_row(probe, wake["id"])
        assert row["state"] == "canceled", row
        assert row["fire_count"] == 0, row
        assert row["next_fire_at"] is None, row

    # 归档之后 source 再收口：那一支不再投递（归档冻结，不留到 failed）
    await keeper.chat("still around")
    await asyncio.sleep(1.0)
    assert (await _wake_row(probe, out_of_doomed["id"]))["fire_count"] == 0


@pytest.mark.probe_env(models=[SWEEP_MODEL], sessions=FAST_SWEEP)
@pytest.mark.timeout(180)
@pytest.mark.asyncio
async def test_auto_sweep_archives_stale_session_and_cancels_its_triggers(
    probe: Probe,
) -> None:
    """后台扫描收走过期会话时，同一轮把挂在它身上的触发器取消。"""
    stale = "20200101-000000-ccccccc1"
    _seed_stale_session(probe, stale)
    http = probe.driver_required.http

    timer = (
        await http.create_wake(
            kind="timer",
            target_session_id=stale,
            spec="in:1h",
            prompt="wake the stale one",
        )
    )["wake"]
    assert timer["state"] == "active", timer

    await _wait_archived(probe, stale)
    row = await _wake_row(probe, timer["id"])
    assert row["state"] == "canceled", row
    assert row["fire_count"] == 0, row
    assert row["next_fire_at"] is None, row
    assert not probe.env.session_dir(stale).exists(), "被归档会话的 live 目录复活了"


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


#: 逐出：TTL 与扫描压到亚秒并**打开**开关——用来断言"逐出只收可收回的"。
EVICTION_ON: dict = {
    "eviction": {
        "enabled": True,
        "idle_ttl_seconds": 0.3,
        "sweep_interval_seconds": 0.3,
    }
}


@pytest.mark.probe_env(models=[EVICT_MODEL], sessions=EVICTION_ON)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_eviction_sweep_skips_busy_and_non_durable_sessions(probe: Probe) -> None:
    """扫描只收可收回的会话：在跑的轮次与非持久后端都不动（拆解 = 打断 / 毁数据）。"""
    probe.register(
        EVICT_MODEL,
        # ≈1.8s 的长回合：跨越数个扫描周期（interval 0.3s）
        Turn.of(text="slow reply " * 8, chunk=8, delay=0.15),
        Turn.of(text=ACK),
        Turn.of(text=ACK),
        Turn.of(text=ACK),
    )
    busy = await probe.session(model=EVICT_MODEL)
    running = asyncio.create_task(busy.chat("long turn please"))
    http = probe.driver_required.http
    driver = probe.driver_required

    # 非持久后端（memory）的空闲会话：逐出即数据销毁，扫描必须跳过它
    created = await http.request(
        "POST",
        "/api/session/create",
        body={"backend": "memory", "agent": {"model_id": EVICT_MODEL}},
    )
    memory_id = created["session_id"]
    memory = await driver.attach(memory_id)
    await memory.chat("memory session")
    await driver.http.unsubscribe(memory_id, driver.client_id)

    await asyncio.sleep(0.8)  # 数个扫描周期：busy 的回合还在跑
    assert await _status(probe, busy.session_id) == "working"
    assert await _status(probe, memory_id) == "idle"  # 空闲但不可逐出（非持久）

    await running  # busy 的回合跑完；它仍被订阅（工作集），扫描也不收
    await asyncio.sleep(1.0)
    assert await _status(probe, busy.session_id) == "idle"
    assert await _status(probe, memory_id) == "idle"
    # 被钉住的记忆会话一直在：重新订阅后照常跑下一轮（没有被逐出 = 数据还在）
    await driver.http.subscribe(memory_id, driver.client_id)
    still = await memory.chat("still mine")
    assert still.data["subtype"] == "success", still.data
    assert still.data["result"] == ACK, still.data


@pytest.mark.probe_env(models=[SWEEP_MODEL], sessions=FAST_SWEEP)
@pytest.mark.timeout(180)
@pytest.mark.asyncio
async def test_auto_sweep_isolates_a_broken_candidate(probe: Probe) -> None:
    """一个候选归档不了（live + 归档区双存在的异常态）不该中断整轮扫描。"""
    healthy = "20200101-000000-ddddddd1"
    broken = "20200101-000000-ddddddd2"
    _seed_stale_session(probe, healthy)
    broken_dir = _seed_stale_session(probe, broken)
    # 手工拷贝留下的异常态：同一个 id 同时存在于 live 区与归档区
    archived_copy = probe.env.sessions_path / ".archive" / broken
    archived_copy.mkdir(parents=True, exist_ok=True)
    (archived_copy / "metadata.json").write_text(
        (broken_dir / "metadata.json").read_text(encoding="utf-8"), encoding="utf-8"
    )

    await _wait_archived(probe, healthy)
    # 坏候选被跳过：两个区都还在，且没有进归档索引
    assert broken_dir.exists(), "坏候选的 live 目录被动了"
    assert broken not in await _archived_ids(probe)

    # 后端如实留一行"跳过"（不是静默）
    logs = sorted((probe.env.wing_home / "core" / "logs").glob("wing_*.log"))
    assert logs, "后端日志文件缺失"
    text = "\n".join(
        path.read_text(encoding="utf-8", errors="replace") for path in logs
    )
    assert "Archive sweep: skipping" in text, text[-2000:]
