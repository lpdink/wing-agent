"""唤醒场景：归档 = 冻结（唤醒联动的唯一 L4 入口）。

被守的语义（`runtime.archive_session` / `archive_stale_sessions` + `WakeService.cancel_for_session`）：

- **归档联动**：会话一旦进归档区就不可 resume / send，再唤醒它只会落到 `failed`。
  所以归档时把 source **或** target 命中该会话的 active 触发器全部取消（显式归档与
  自动归档共用同一条联动）：`state=canceled`、`next_fire_at` 清空、`fire_count` 不动，
  之后 source 再收口也不会投递；
- **自动归档的联动**：`sessions.archive.idle_days` 到点的磁盘会话被后台扫描收走时，
  挂在它身上的触发器同样被取消（不是"归档了但触发器还在武装"）；
- **一轮扫描的隔离**：一个候选归档不了（live 区与归档区同时存在的手工拷贝异常态）
  不该中断整轮——排在它后面的候选照常被收走。

素材是"纯磁盘会话"（与 `test_session_archive.py` 同一手法：直接写一份很久以前的
metadata），阈值与扫描间隔取该文件验证过的一对值（0.002 天 ≈ 2.9 分钟 + 0.5s 周期）：
种子在 2020 年，远在阈值之外；场景里现建的会话远在阈值之内，断言因此有区分度。

逐出（reaper）的判定不在这里，见 `test_session_eviction.py`。
"""

from __future__ import annotations

import asyncio
import json
import time
from datetime import datetime
from pathlib import Path
from typing import Any

import pytest

from wing_probe import Probe, Turn

ARCHIVE_MODEL = "probe/wake-archive-link"
SWEEP_MODEL = "probe/wake-archive-sweep"

ACK = "ack"

#: 自动归档：秒级扫描 + 分钟级阈值（与 test_session_archive.py 同一个取舍）。
FAST_SWEEP: dict = {
    "archive": {
        "idle_days": 0.002,
        "sweep_interval_seconds": 0.5,
        "startup_delay_seconds": 0,
    }
}

OLD_TIMESTAMP = "2020-01-01T00:00:00"

POLL_DEADLINE = 30.0
POLL_INTERVAL = 0.1


def _seed_archive_candidate(probe: Probe, session_id: str) -> Path:
    """Write a recent session so the sweep can run while the fixture is assembled."""
    session_dir = probe.env.session_dir(session_id)
    session_dir.mkdir(parents=True, exist_ok=True)
    metadata = {
        "session_name": f"old-{session_id}",
        "last_interaction": datetime.now().isoformat(),
    }
    (session_dir / "metadata.json").write_text(json.dumps(metadata), encoding="utf-8")
    (session_dir / "history.jsonl").write_text(
        json.dumps({"role": "user", "content": "old", "uuid": f"u-{session_id}"})
        + "\n",
        encoding="utf-8",
    )
    return session_dir


def _age_for_archive(session_dir: Path) -> None:
    path = session_dir / "metadata.json"
    metadata = json.loads(path.read_text(encoding="utf-8"))
    metadata["last_interaction"] = OLD_TIMESTAMP
    replacement = path.with_suffix(".staged")
    replacement.write_text(json.dumps(metadata), encoding="utf-8")
    replacement.replace(path)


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


async def _wait_log_line(probe: Probe, needle: str, *, within: float = 20.0) -> str:
    """等到后端日志里出现 ``needle``（日志按行缓冲，投递与写入之间没有顺序保证）。"""
    deadline = time.monotonic() + within
    text = ""
    while time.monotonic() < deadline:
        logs = sorted((probe.env.wing_home / "core" / "logs").glob("wing_*.log"))
        text = "\n".join(
            path.read_text(encoding="utf-8", errors="replace") for path in logs
        )
        if needle in text:
            return text
        await asyncio.sleep(POLL_INTERVAL)
    raise AssertionError(
        f"{needle!r} never appeared in the gateway log:\n{text[-2000:]}"
    )


async def _wake_row(probe: Probe, wake_id: int) -> dict[str, Any]:
    payload = await probe.driver_required.http.list_wakes(all=True)
    for wake in payload["wakes"]:
        if wake["id"] == wake_id:
            return wake
    raise AssertionError(f"wake #{wake_id} disappeared: {payload['wakes']}")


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
    stale_dir = _seed_archive_candidate(probe, stale)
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

    _age_for_archive(stale_dir)
    await _wait_archived(probe, stale)
    row = await _wake_row(probe, timer["id"])
    assert row["state"] == "canceled", row
    assert row["fire_count"] == 0, row
    assert row["next_fire_at"] is None, row
    assert not probe.env.session_dir(stale).exists(), "被归档会话的 live 目录复活了"


@pytest.mark.probe_env(models=[SWEEP_MODEL], sessions=FAST_SWEEP)
@pytest.mark.timeout(180)
@pytest.mark.asyncio
async def test_auto_sweep_isolates_a_broken_candidate(probe: Probe) -> None:
    """一个候选归档不了（live + 归档区双存在）不该中断整轮扫描。"""
    broken = "20200101-000000-ddddddd2"
    survivor = "20200101-000000-ddddddd3"  # id 更大 = 同一轮里排在坏候选之后
    broken_dir = _seed_archive_candidate(probe, broken)
    survivor_dir = _seed_archive_candidate(probe, survivor)
    # 手工拷贝留下的异常态：同一个 id 同时存在于 live 区与归档区
    archived_copy = probe.env.sessions_path / ".archive" / broken
    archived_copy.mkdir(parents=True, exist_ok=True)
    (archived_copy / "metadata.json").write_text(
        (broken_dir / "metadata.json").read_text(encoding="utf-8"), encoding="utf-8"
    )

    _age_for_archive(broken_dir)
    _age_for_archive(survivor_dir)

    # 排在其后的候选照常收走 ⇒ 坏候选抛出的 RuntimeError 被逐条隔离（不是整轮中止）
    await _wait_archived(probe, survivor)
    # 坏候选被跳过：live 与归档区原样保留（预检先于任何副作用）
    assert broken_dir.exists(), "坏候选的 live 目录被动了"
    assert (archived_copy / "metadata.json").exists(), "坏候选的归档副本被动了"

    # 后端如实留一行"跳过"（不是静默）
    await _wait_log_line(probe, "Archive sweep: skipping")
