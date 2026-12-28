"""Subscription fanout through a lost write, a vanished target and a waiting child."""

from __future__ import annotations

import asyncio
import sqlite3
from contextlib import closing
from typing import Any

import pytest
from _metrics_helpers import scrape_metrics

from wing_probe import DriverHttpError, Probe, ToolCall, Turn
from wing_probe.driver.session import Session

CHILD = "probe/wake-recovery-child"
PARENT = "probe/wake-recovery-parent"
OBSERVER = "probe/wake-recovery-observer"
pytestmark = [
    pytest.mark.asyncio,
    pytest.mark.probe_env(models=[CHILD, PARENT, OBSERVER]),
]


async def _subscribe(
    source: Session,
    target: Session,
    *,
    times: int | None = None,
    prompt: str | None = None,
) -> dict[str, Any]:
    return await source.driver.http.create_wake(
        kind="session",
        source_session_id=source.session_id,
        target_session_id=target.session_id,
        times=times,
        prompt=prompt,
    )


async def _settled(
    probe: Probe, expected: dict[int, tuple[str, int]]
) -> dict[int, dict[str, Any]]:
    """Post acceptance can precede the corresponding wake ledger update."""
    http = probe.driver_required.http
    deadline = asyncio.get_running_loop().time() + 15
    while True:
        rows = {r["id"]: r for r in (await http.list_wakes(all=True))["wakes"]}
        assert rows.keys() == expected.keys(), rows
        if all(
            (rows[i]["state"], rows[i]["fire_count"]) == pair
            for i, pair in expected.items()
        ):
            return rows
        assert asyncio.get_running_loop().time() < deadline, (expected, rows)
        await asyncio.sleep(0.05)


async def _wait_for_counter(probe: Probe, name: str, **labels: str) -> float:
    key = (name, tuple(sorted(labels.items())))
    deadline = asyncio.get_running_loop().time() + 15
    while True:
        sample = (await scrape_metrics(probe.driver_required.http)).samples.get(key)
        if sample and sample.value:
            return sample.value
        assert asyncio.get_running_loop().time() < deadline, (key, sample)
        await asyncio.sleep(0.05)


async def test_lost_fire_write_stalls_only_one_subscriber_until_refresh(
    probe: Probe,
) -> None:
    probe.register(CHILD, *(Turn.of(text=t) for t in ("first", "second", "third")))
    probe.register(PARENT, Turn.of(text="received"), Turn.of(text="recovered"))
    probe.register(OBSERVER, Turn.of(text="noted"), Turn.of(text="noted again"))
    child = await probe.session(model=CHILD)
    parent = await probe.session(model=PARENT)
    observer = await probe.session(model=OBSERVER)
    http = probe.driver_required.http
    stalled = (await _subscribe(child, parent))["wake"]["id"]
    sibling = (await _subscribe(child, observer, times=2))["wake"]["id"]

    path = probe.env.wing_home / "core" / "wing.db"
    with closing(sqlite3.connect(path, autocommit=True)) as db:
        db.execute(f"""CREATE TRIGGER lose_update BEFORE UPDATE ON wake_trigger
                       WHEN OLD.id = {int(stalled)}
                       BEGIN SELECT RAISE(ABORT, 'wake write failed'); END""")
        assert (await child.chat("start")).data["result"] == "first"
        await parent.watch.expect("turn_result")
        await observer.watch.expect("turn_result")
        await _settled(probe, {stalled: ("active", 0), sibling: ("active", 1)})
        key = ("wing_errors_total", (("component", "wake"), ("kind", "write_lost")))
        before = (await scrape_metrics(http)).samples.get(key)
        with pytest.raises(DriverHttpError) as failure:
            await http.cancel_wake(stalled)
        assert failure.value.status == 503
        assert "write lost" in failure.value.call.response["detail"]
        after = (await scrape_metrics(http)).samples[key]
        assert after.value - (before.value if before else 0) == 1
        with pytest.raises(DriverHttpError) as failure:
            await _subscribe(child, parent, prompt="uncommitted")
        assert failure.value.status == 503
        db.execute("DROP TRIGGER lose_update")

    # The next fact reaches the other subscriber even though the first row looks active.
    assert (await child.chat("continue")).data["result"] == "second"
    await observer.watch.expect("turn_result")
    rows = await _settled(probe, {stalled: ("active", 0), sibling: ("done", 2)})
    assert rows[stalled]["prompt"] is None
    refreshed = await _subscribe(child, parent, prompt="back online")
    assert refreshed["created"] is False and refreshed["wake"]["id"] == stalled
    assert (await child.chat("finish")).data["result"] == "third"
    assert (await parent.watch.expect("turn_result")).data["result"] == "recovered"
    await _settled(probe, {stalled: ("done", 1), sibling: ("done", 2)})
    first, last = parent.watch.events("user_message_accepted")
    assert "Last message:\nfirst" in first.data["content"]
    assert last.data["content"] == "back online"
    assert (await http.list_wakes())["wakes"] == []


async def test_restart_failed_ask_target_does_not_break_recursive_done(
    probe: Probe,
) -> None:
    question = {
        "id": "ship",
        "header": "Ship",
        "question": "Ship it?",
        "options": [{"label": "yes"}, {"label": "no"}],
    }
    probe.register(
        CHILD,
        Turn.of(tool_calls=[ToolCall("AskUserQuestion", {"questions": [question]})]),
        Turn.of(text="approved"),
    )
    probe.register(PARENT, Turn.of(text="waiting"), Turn.of(text="shipped"))
    probe.register(OBSERVER, Turn.of(text="recorded"))
    child = await probe.session(model=CHILD)
    parent = await probe.session(model=PARENT)
    root = await probe.session(model=OBSERVER)
    ghost = await probe.session(model=PARENT, backend="memory")
    lost = (await _subscribe(child, ghost))["wake"]["id"]
    live = (await _subscribe(child, parent))["wake"]["id"]
    upstream = (await _subscribe(parent, root))["wake"]["id"]
    await probe.restart_gateway()
    http = probe.driver_required.http
    child = await probe.resume(child.session_id)
    parent = await probe.resume(parent.session_id)
    root = await probe.resume(root.session_id)
    refreshes = await asyncio.gather(
        _subscribe(child, parent), _subscribe(child, parent)
    )
    assert all(not r["created"] and r["wake"]["id"] == live for r in refreshes)

    await child.send("request approval")
    ask = await child.watch.expect("ask")
    notice = await parent.watch.expect("user_message_accepted")
    assert f"tool_call_id={ask.data['tool_call_id']}" in notice.data["content"]
    assert (await parent.watch.expect("turn_result")).data["result"] == "waiting"
    assert await _wait_for_counter(probe, "wing_wake_held_total") == 1
    rows = await _settled(
        probe, {lost: ("failed", 0), live: ("active", 1), upstream: ("active", 0)}
    )
    assert rows[lost]["last_error"] == f'target session "{ghost.session_id}" not found'
    assert (await http.cancel_wake(lost))["canceled"] is False

    await child.answer(ask, "yes")
    assert (await child.watch.expect("turn_result")).data["result"] == "approved"
    assert (await parent.watch.expect("turn_result")).data["result"] == "shipped"
    assert (await root.watch.expect("turn_result")).data["result"] == "recorded"
    await _settled(
        probe, {lost: ("failed", 0), live: ("done", 2), upstream: ("done", 1)}
    )
    _, done = parent.watch.events("user_message_accepted")
    assert "Last message:\napproved" in done.data["content"]
    (final,) = root.watch.events("user_message_accepted")
    assert "Last message:\nshipped" in final.data["content"]
    metrics = await scrape_metrics(http)
    assert (
        metrics.value("wing_wake_deliveries_total", kind="session", outcome="failed")
        == 1
    )
    assert (
        metrics.value("wing_wake_deliveries_total", kind="session", outcome="delivered")
        == 3
    )


async def test_guarded_refresh_leaves_original_quota_until_reverse_edge_canceled(
    probe: Probe,
) -> None:
    probe.register(CHILD, Turn.of(text="one"), Turn.of(text="two"))
    probe.register(PARENT, Turn.of(text="noted"), Turn.of(text="done"))
    child = await probe.session(model=CHILD)
    parent = await probe.session(model=PARENT)
    http = probe.driver_required.http
    body = {
        "kind": "session",
        "source_session_id": child.session_id,
        "target_session_id": parent.session_id,
        "prompt": "keep me",
        "times": "2",
    }
    route = "/api/wake/create"
    live = (await http.request("POST", route, body=body))["wake"]["id"]
    reverse = (await _subscribe(parent, child))["wake"]["id"]
    refresh = {**body, "times": 1, "prompt": "discard me"}
    # A malformed guard must not silently disable cycle detection on refresh.
    with pytest.raises(DriverHttpError) as invalid:
        await http.request("POST", route, body={**refresh, "cycle_guard": "sometimes"})
    assert invalid.value.status == 422
    with pytest.raises(DriverHttpError) as conflict:
        await http.request("POST", route, body={**refresh, "cycle_guard": "on"})
    assert conflict.value.status == 409
    assert conflict.value.call.response["error"] == "wake_cycle"
    assert "stays armed" in conflict.value.call.response["detail"]
    with pytest.raises(DriverHttpError) as fractional:
        await http.request("POST", "/api/wake/cancel", body={"id": reverse + 0.5})
    assert fractional.value.status == 422
    assert (await http.cancel_wake(reverse))["canceled"] is True
    await child.chat("start")
    await parent.watch.expect("turn_result")
    rows = await _settled(probe, {live: ("active", 1), reverse: ("canceled", 0)})
    assert rows[live]["prompt"] == "keep me"
    rearmed = await http.request(
        "POST",
        route,
        body={
            "kind": "session",
            "source_session_id": child.session_id,
            "target_session_id": parent.session_id,
            "cycle_guard": 1,
        },
    )
    assert rearmed["created"] is False and rearmed["wake"]["id"] == live
    await child.chat("finish")
    await parent.watch.expect("turn_result")
    await _settled(probe, {live: ("done", 2), reverse: ("canceled", 0)})
    assert [
        e.data["content"] for e in parent.watch.events("user_message_accepted")
    ] == ["keep me", "keep me"]


async def test_lost_archive_cancellation_reports_restore_and_allows_new_subscription(
    probe: Probe,
) -> None:
    probe.register(CHILD, Turn.of(text="before restore"), Turn.of(text="after restore"))
    probe.register(PARENT, Turn.of(text="ready"), Turn.of(text="back"))
    child = await probe.session(model=CHILD)
    parent = await probe.session(model=PARENT)
    await parent.chat("materialize")
    sid = parent.session_id
    driver = probe.driver_required
    http = driver.http
    await http.unsubscribe(sid, driver.client_id)
    old = (await _subscribe(child, parent))["wake"]["id"]
    path = probe.env.wing_home / "core" / "wing.db"
    with closing(sqlite3.connect(path, autocommit=True)) as db:
        db.execute("""CREATE TRIGGER lose_archive BEFORE UPDATE ON wake_trigger
                      WHEN NEW.state = 'canceled'
                      BEGIN SELECT RAISE(ABORT, 'archive write failed'); END""")
        archive = await http.request(
            "POST", "/api/session/archive", body={"session_id": sid}
        )
        assert archive["changed"] and archive["archived"]
        db.execute("DROP TRIGGER lose_archive")
    await _settled(probe, {old: ("active", 0)})
    assert (await child.chat("first")).data["result"] == "before restore"
    rows = await _settled(probe, {old: ("failed", 0)})
    reason = rows[old]["last_error"]
    assert sid in reason and "archived" in reason and "restore" in reason
    restored = await http.request(
        "POST", "/api/session/archive", body={"session_id": sid, "archived": False}
    )
    assert restored["changed"] and not restored["archived"]
    await http.subscribe(sid, driver.client_id)
    new = await _subscribe(child, parent)
    assert new["created"] and new["wake"]["id"] != old
    await child.chat("next")
    notice = await parent.watch.expect("user_message_accepted")
    assert "Last message:\nafter restore" in notice.data["content"]
    assert (await parent.watch.expect("turn_result")).data["result"] == "back"
    await _settled(probe, {old: ("failed", 0), new["wake"]["id"]: ("done", 1)})


async def test_unreadable_subscription_does_not_block_another_child(
    probe: Probe,
) -> None:
    probe.register(CHILD, Turn.of(text="stale"), Turn.of(text="fresh"))
    probe.register(OBSERVER, Turn.of(text="independent"))
    probe.register(
        PARENT, Turn.of(text="first receipt"), Turn.of(text="second receipt")
    )
    child = await probe.session(model=CHILD)
    sibling = await probe.session(model=OBSERVER)
    parent = await probe.session(model=PARENT)
    broken = (await _subscribe(child, parent))["wake"]["id"]
    healthy = (await _subscribe(sibling, parent))["wake"]["id"]
    path = probe.env.wing_home / "core" / "wing.db"
    with closing(sqlite3.connect(path, autocommit=True)) as db:
        db.execute(
            "UPDATE wake_trigger SET fire_count = 'corrupt' WHERE id = ?", (broken,)
        )
        results = await asyncio.gather(child.chat("start"), sibling.chat("other"))
        assert [event.data["result"] for event in results] == ["stale", "independent"]
        receipt = await parent.watch.expect("turn_result")
        assert receipt.data["result"] == "first receipt"
        failures = await _wait_for_counter(
            probe, "wing_errors_total", component="wake", kind="dispatch_failed"
        )
        assert failures == 1
        db.execute("UPDATE wake_trigger SET fire_count = 0 WHERE id = ?", (broken,))

    await _settled(probe, {broken: ("active", 0), healthy: ("done", 1)})
    await child.chat("retry")
    assert (await parent.watch.expect("turn_result")).data["result"] == "second receipt"
    await _settled(probe, {broken: ("done", 1), healthy: ("done", 1)})
    first, second = parent.watch.events("user_message_accepted")
    assert f"session {sibling.session_id} finished" in first.data["content"]
    assert "Last message:\nindependent" in first.data["content"]
    assert f"session {child.session_id} finished" in second.data["content"]
    assert "Last message:\nfresh" in second.data["content"]
