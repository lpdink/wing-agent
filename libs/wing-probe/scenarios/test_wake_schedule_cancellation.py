"""Cancellation across a lost timer settlement and a still-running child."""

from __future__ import annotations

import asyncio
import re
import sqlite3
from contextlib import closing
from datetime import datetime
from typing import Any

import pytest
from _log_helpers import wait_for_log
from _metrics_helpers import scrape_metrics

from wing_probe import DriverHttpError, Probe, ToolCall, Turn

TARGET = "probe/wake-schedule-target"
CHILD = "probe/wake-schedule-child"
ROOT = "probe/wake-schedule-root"
pytestmark = pytest.mark.asyncio


async def _finished(probe: Probe) -> dict[int, dict[str, Any]]:
    http = probe.driver_required.http
    async with asyncio.timeout(10):
        while (await http.list_wakes())["wakes"]:
            await asyncio.sleep(0.05)
    return {row["id"]: row for row in (await http.list_wakes(all=True))["wakes"]}


@pytest.mark.probe_env(models=[TARGET])
async def test_cancel_one_of_two_unconfirmed_timers_before_restart(
    probe: Probe,
) -> None:
    probe.register(TARGET, *(Turn.of(text=t) for t in ("first", "second", "recovered")))
    target = await probe.session(model=TARGET)
    sid = target.session_id
    http = probe.driver_required.http
    path = probe.env.wing_home / "core" / "wing.db"
    with closing(sqlite3.connect(path, autocommit=True)) as db:
        db.execute("""CREATE TRIGGER lose_fire BEFORE UPDATE OF fire_count ON wake_trigger
                      BEGIN SELECT RAISE(ABORT, 'failed to record delivery'); END""")
        timers = []
        for instant, reply in [
            ("2020-02-29", "first"),
            ("2020-03-01T00:00Z", "second"),
        ]:
            timer = (
                await http.create_wake(
                    kind="timer",
                    target_session_id=sid,
                    spec=f"at:{instant}",
                    prompt=reply,
                )
            )["wake"]
            timers.append(timer)
            local = datetime.fromisoformat(instant).astimezone().replace(tzinfo=None)
            assert timer["spec"] == f"at:{local.isoformat()}"
            notice = await target.watch.expect("user_message_accepted")
            assert (
                notice.data["content"]
                == f"[wing] scheduled wake ({timer['spec']}, #1)\n\n{reply}"
            )
            assert (await target.watch.expect("turn_result")).data["result"] == reply

        # The second scheduling pass must not replay the first unconfirmed post.
        await wait_for_log(
            probe,
            re.compile(
                r"stalled.*wing.db write lost[\s\S]*stalled.*wing.db write lost"
            ),
        )
        first, second = timers
        assert (await http.list_wakes())["wakes"] == [second, first]
        assert (await http.cancel_wake(first["id"]))["canceled"] is True
        await probe.env.kill_gateway()
        db.execute("DROP TRIGGER lose_fire")

    await probe.restart_gateway()
    # Register the history for teardown checks without hydrating the recovery target.
    await probe.driver_required.attach(sid, subscribe=False)
    rows = await _finished(probe)
    assert rows[first["id"]] == {**first, "state": "canceled", "next_fire_at": None}
    replay = rows[second["id"]]
    assert (replay["state"], replay["fire_count"]) == ("done", 1)
    assert replay["next_fire_at"] is None and replay["last_fire_at"] is not None
    async with asyncio.timeout(10):
        while True:
            messages = probe.history(sid).messages()
            if messages and messages[-1].get("content") == "recovered":
                break
            await asyncio.sleep(0.05)
    before, after = target.watch.events("user_message_accepted")
    # Known limitation (#497): lost fire accounting leaves the uncanceled timer due again on restart.
    expected = [before.data["content"], after.data["content"], after.data["content"]]
    assert [m["content"] for m in messages if m["role"] == "user"] == expected
    assert probe.requests.count(TARGET) == 3
    assert probe.last_request(TARGET).context().texts("user") == expected


@pytest.mark.probe_env(models=[TARGET, CHILD, ROOT])
async def test_cancel_waiting_child_and_damaged_timer_then_settle_parent(
    probe: Probe,
) -> None:
    question = {
        "id": "ship",
        "question": "Ship?",
        "options": [{"label": "yes"}, {"label": "no"}],
    }
    probe.register(
        CHILD,
        Turn.of(tool_calls=[ToolCall("AskUserQuestion", {"questions": [question]})]),
        Turn.of(text="approved"),
    )
    probe.register(
        TARGET, Turn.of(text="waiting"), Turn.of(text="closed independently")
    )
    probe.register(ROOT, Turn.of(text="recorded"), Turn.of(text="approval noted"))
    child = await probe.session(model=CHILD)
    parent = await probe.session(model=TARGET)
    root = await probe.session(model=ROOT)
    http = probe.driver_required.http
    sid = parent.session_id
    link = (
        await http.create_wake(
            kind="session", source_session_id=child.session_id, target_session_id=sid
        )
    )["wake"]["id"]
    upstream = (
        await http.create_wake(
            kind="session", source_session_id=sid, target_session_id=root.session_id
        )
    )["wake"]["id"]
    heartbeat = (
        await http.create_wake(
            kind="timer", target_session_id=sid, spec="every:𝟚h", prompt="check"
        )
    )["wake"]
    assert heartbeat["spec"] == "every:2h"
    # A fractional deadline is invalid in the integer millisecond ledger.
    path = probe.env.wing_home / "core" / "wing.db"
    with closing(sqlite3.connect(path, autocommit=True)) as db:
        db.execute(
            "UPDATE wake_trigger SET next_fire_at_ms = next_fire_at_ms + 0.5 WHERE id = ?",
            (heartbeat["id"],),
        )
    await child.send("request approval")
    ask = await child.watch.expect("ask")
    notice = await parent.watch.expect("user_message_accepted")
    assert f"tool_call_id={ask.data['tool_call_id']}" in notice.data["content"]
    assert (await parent.watch.expect("turn_result")).data["result"] == "waiting"
    async with asyncio.timeout(10):
        while True:
            metrics = await scrape_metrics(http)
            held = metrics.samples.get(("wing_wake_held_total", ()))
            if held and held.value:
                assert held.value == 1
                break
            await asyncio.sleep(0.05)

    assert (await http.cancel_wake(heartbeat["id"]))["canceled"] is True
    async with asyncio.timeout(10):
        while True:
            active = {r["id"]: r for r in (await http.list_wakes())["wakes"]}
            if active[link]["fire_count"] == 1:
                break
            await asyncio.sleep(0.05)
    assert active[upstream]["fire_count"] == 0
    assert (await http.cancel_wake(link))["canceled"] is True
    assert [row["id"] for row in (await http.list_wakes())["wakes"]] == [upstream]
    with pytest.raises(DriverHttpError) as invalid:
        await http.create_wake(
            kind="timer",
            target_session_id=sid,
            spec="at:2020-01-01T00:00+24:00",
            prompt="invalid",
        )
    assert (
        invalid.value.status == 400
        and "invalid at time" in invalid.value.call.response["detail"]
    )
    once = (
        await http.create_wake(
            kind="timer",
            target_session_id=sid,
            spec="at:2020-01-01T00:00+00:00",
            prompt="close",
        )
    )["wake"]
    close_notice = await parent.watch.expect("user_message_accepted")
    assert (
        close_notice.data["content"]
        == f"[wing] scheduled wake ({once['spec']}, #1)\n\nclose"
    )
    assert (await parent.watch.expect("turn_result")).data[
        "result"
    ] == "closed independently"
    final = await root.watch.expect("user_message_accepted")
    assert final.data["origin_session_id"] == sid
    assert "Last message:\nclosed independently" in final.data["content"]
    assert (await root.watch.expect("turn_result")).data["result"] == "recorded"
    settled = await _finished(probe)
    assert settled[upstream]["state"] == "done"

    # Both gateways dispatch one fact in subscription ID order. The later delivery
    # to root lets us observe the same child result past the canceled parent link.
    direct = (
        await http.create_wake(
            kind="session",
            source_session_id=child.session_id,
            target_session_id=root.session_id,
            on_events="done",
        )
    )["wake"]["id"]
    assert direct > link
    before = (await scrape_metrics(http)).value(
        "wing_wake_deliveries_total", kind="session", outcome="delivered"
    )
    await child.answer(ask, "yes")
    assert (await child.watch.expect("turn_result")).data["result"] == "approved"
    approval = await root.watch.expect("user_message_accepted")
    assert approval.data["origin_session_id"] == child.session_id
    assert "Last message:\napproved" in approval.data["content"]
    assert (await root.watch.expect("turn_result")).data["result"] == "approval noted"
    rows = await _finished(probe)
    assert {i: (r["state"], r["fire_count"]) for i, r in rows.items()} == {
        heartbeat["id"]: ("canceled", 0),
        link: ("canceled", 1),
        upstream: ("done", 1),
        once["id"]: ("done", 1),
        direct: ("done", 1),
    }
    after = (await scrape_metrics(http)).value(
        "wing_wake_deliveries_total", kind="session", outcome="delivered"
    )
    assert after == before + 1
    assert parent.watch.events("user_message_accepted") == [notice, close_notice]
