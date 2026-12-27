"""A damaged timer must not prevent schedule recovery for its siblings."""

from __future__ import annotations

import asyncio
import sqlite3
from contextlib import closing
from datetime import datetime
from time import time

import pytest

from wing_probe import Probe, Turn

MODEL = "probe/wake-timer-recovery"


@pytest.mark.asyncio
@pytest.mark.probe_env(models=[MODEL])
async def test_restart_realigns_recurring_timer_beside_corrupt_schedule(
    probe: Probe,
) -> None:
    probe.register(MODEL, Turn.of(text="ready"), Turn.of(text="received"))
    target = await probe.session(model=MODEL)
    await target.chat("start")
    sid = target.session_id
    http = probe.driver_required.http
    broken = (
        await http.create_wake(
            kind="timer", target_session_id=sid, spec="in:1h", prompt="corrupt"
        )
    )["wake"]["id"]
    tick = (
        await http.create_wake(
            kind="timer",
            target_session_id=sid,
            spec="every:６０m",
            prompt="hourly",
            times=2,
        )
    )["wake"]
    assert tick["spec"] == "every:1h"

    # Simulate a stale backup with both deadlines overdue and one invalid ISO week.
    await probe.env.kill_gateway()
    path = probe.env.wing_home / "core" / "wing.db"
    with closing(sqlite3.connect(path, autocommit=True)) as db:
        db.execute(
            "UPDATE wake_trigger SET spec = 'at:2025-W53-1' WHERE id = ?", (broken,)
        )
        db.execute(
            "UPDATE wake_trigger SET next_fire_at_ms = 0 WHERE id IN (?, ?)",
            (broken, tick["id"]),
        )
    started = time()
    await probe.restart_gateway()
    http = probe.driver_required.http
    async with asyncio.timeout(15):
        while True:
            rows = {r["id"]: r for r in (await http.list_wakes(all=True))["wakes"]}
            failed, aligned = rows[broken], rows[tick["id"]]
            if (
                failed["state"] == "failed"
                and aligned["next_fire_at"] != datetime.fromtimestamp(0).isoformat()
            ):
                break
            await asyncio.sleep(0.05)
    assert failed["fire_count"] == 0 and failed["next_fire_at"] is None
    assert "2025-W53-1" in failed["last_error"]
    assert aligned["state"] == "active" and aligned["fire_count"] == 0
    # The public time is local and has no UTC offset, including during a DST fold.
    next_fire = datetime.fromisoformat(aligned["next_fire_at"])
    assert any(
        started - 0.001 <= next_fire.replace(fold=fold).timestamp() - 3600 <= time()
        for fold in (0, 1)
    ), aligned
    assert (await http.cancel_wake(tick["id"]))["canceled"] is True

    # A past one-shot with an explicit offset must still fire, with local time in the envelope.
    target = await probe.resume(sid)
    instant = "2020-W01-1T23:45-03:00"
    local = (
        datetime.fromisoformat(instant).astimezone().replace(tzinfo=None).isoformat()
    )
    once = (
        await http.create_wake(
            kind="timer", target_session_id=sid, spec=f"at:{instant}", prompt="once"
        )
    )["wake"]
    assert once["spec"] == f"at:{local}"
    notice = await target.watch.expect("user_message_accepted")
    assert notice.data["content"] == f"[wing] scheduled wake (at:{local}, #1)\n\nonce"
    assert (await target.watch.expect("turn_result")).data["result"] == "received"
    async with asyncio.timeout(15):
        while (await http.list_wakes())["wakes"]:
            await asyncio.sleep(0.05)
    rows = {r["id"]: r for r in (await http.list_wakes(all=True))["wakes"]}
    assert rows[broken] == failed
    assert (
        rows[tick["id"]]["state"] == "canceled"
        and rows[tick["id"]]["next_fire_at"] is None
    )
    assert rows[once["id"]]["state"] == "done" and rows[once["id"]]["fire_count"] == 1
