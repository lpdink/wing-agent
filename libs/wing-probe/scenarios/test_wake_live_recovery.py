"""Wake delivery across storage faults and session release."""

from __future__ import annotations

import asyncio
import sqlite3
from contextlib import closing

import pytest
from _metrics_helpers import scrape_metrics

from wing_probe import DriverHttpError, Probe, ToolCall, Turn
from wing_probe.driver.session import Session

PARENT = "probe/live-wake-parent"
CHILD = "probe/live-wake-child"
LEAF = "probe/live-wake-leaf"
pytestmark = pytest.mark.asyncio


async def _link(source: Session, target: Session, *, times: int = 1) -> dict:
    return await source.driver.http.create_wake(
        kind="session",
        source_session_id=source.session_id,
        target_session_id=target.session_id,
        times=times,
    )


async def _settled(probe: Probe, wake_id: int) -> dict[int, dict]:
    http = probe.driver_required.http
    async with asyncio.timeout(10):
        while True:
            rows = {w["id"]: w for w in (await http.list_wakes(all=True))["wakes"]}
            if rows[wake_id]["state"] != "active":
                assert rows[wake_id]["state"] == "done", rows
                return rows
            await asyncio.sleep(0.05)


@pytest.mark.probe_env(models=[PARENT])
async def test_due_timer_survives_unreadable_future_deadline(probe: Probe) -> None:
    probe.register(PARENT, Turn.of(text="checked"))
    target = await probe.session(model=PARENT)
    http = probe.driver_required.http
    sid = target.session_id
    later = (
        await http.create_wake(
            kind="timer", target_session_id=sid, spec="in:1h", prompt="later"
        )
    )["wake"]
    path = probe.env.wing_home / "core" / "wing.db"
    with closing(sqlite3.connect(path, autocommit=True)) as db:
        # Damage the next deadline atomically with registration of the due timer.
        db.execute("""CREATE TRIGGER fractional_deadline AFTER INSERT ON wake_trigger
                      BEGIN UPDATE wake_trigger SET next_fire_at_ms = next_fire_at_ms + 0.5
                      WHERE id != NEW.id AND kind = 'timer'; END""")
        due = (
            await http.create_wake(
                kind="timer",
                target_session_id=sid,
                spec="at:2020-01-01",
                prompt="check",
            )
        )["wake"]
        # A scan may read only the due row (Python) or reject the fractional sibling (Go).
        error = (
            "wing_errors_total",
            (("component", "wake"), ("kind", "dispatch_failed")),
        )
        async with asyncio.timeout(10):
            while not target.watch.events("user_message_accepted"):
                sample = (await scrape_metrics(http)).samples.get(error)
                if sample and sample.value > 0:
                    break
                await asyncio.sleep(0.05)
        # Repair on disk only. No wake mutation should be needed to restart scanning.
        db.execute("DROP TRIGGER fractional_deadline")
        repair = db.execute(
            """UPDATE wake_trigger SET next_fire_at_ms = CAST(next_fire_at_ms AS INTEGER)
               WHERE id = ? AND typeof(next_fire_at_ms) = 'real'""",
            (later["id"],),
        )
        assert repair.rowcount == 1

    notice = await target.watch.expect("user_message_accepted")
    assert (
        notice.data["content"] == f"[wing] scheduled wake ({due['spec']}, #1)\n\ncheck"
    )
    assert (await target.watch.expect("turn_result")).data["result"] == "checked"
    rows = await _settled(probe, due["id"])
    assert rows[due["id"]]["fire_count"] == 1
    assert rows[due["id"]]["next_fire_at"] is None
    assert rows[later["id"]] == later
    metrics = await scrape_metrics(http)
    assert (
        metrics.value("wing_wake_deliveries_total", kind="timer", outcome="delivered")
        == 1
    )


@pytest.mark.probe_env(models=[PARENT, CHILD])
async def test_refused_release_preserves_queued_child_completion(probe: Probe) -> None:
    question = {"id": "ship", "question": "Ship?", "options": [{"label": "yes"}]}
    probe.register(
        PARENT,
        Turn.of(tool_calls=[ToolCall("AskUserQuestion", {"questions": [question]})]),
        Turn.of(text="approved"),
        Turn.of(text="continued"),
    )
    probe.register(CHILD, Turn.of(text="build ready"))
    parent = await probe.session(model=PARENT)
    sid = parent.session_id
    driver = probe.driver_required
    http = driver.http
    created = await http.request(
        "POST",
        "/api/session/create",
        body={
            "agent": {"model_id": CHILD},
            "workspace": str(probe.workspace),
            "parent_session_id": sid,
        },
    )
    child = await driver.attach(created["session_id"])
    await parent.send("review")
    ask = await parent.watch.expect("ask")

    path = probe.env.wing_home / "core" / "wing.db"
    with closing(sqlite3.connect(path, autocommit=True)) as db:
        db.execute("""CREATE TRIGGER reject_link BEFORE INSERT ON wake_trigger
                      BEGIN SELECT RAISE(ABORT, 'cannot save subscription'); END""")
        with pytest.raises(DriverHttpError) as failure:
            await _link(child, parent)
        assert failure.value.status == 503
        assert "persist" in failure.value.call.response["detail"]
        assert (await http.list_wakes(all=True))["wakes"] == []
        db.execute("DROP TRIGGER reject_link")
    retried = await _link(child, parent)
    assert retried["created"] is True
    await child.chat("build")
    queued = await parent.watch.expect("user_message_queued", where={"sender": "wake"})
    assert queued.data["origin_session_id"] == child.session_id
    assert "Last message:\nbuild ready" in queued.data["content"]

    await http.unsubscribe(sid, driver.client_id)
    with pytest.raises(DriverHttpError) as busy:
        await parent.release()
    assert busy.value.status == 409 and "waiting" in busy.value.call.response["detail"]
    await http.subscribe(sid, driver.client_id)
    snapshot = await parent.watch.expect("sync_session")
    (pending,) = snapshot.data["pending_user_messages"]
    request_id = queued.data["origin_request_id"]
    assert pending["origin_request_id"] == request_id
    assert pending["sender"] == "wake"
    assert pending["origin_session_id"] == child.session_id
    assert pending["content"] == queued.data["content"]
    await parent.answer(ask, "yes")
    committed = await parent.watch.expect("user_message_committed")
    assert committed.data["origin_request_ids"] == [request_id]
    assert committed.data["sender"] == "wake"
    assert committed.data["origin_session_id"] == child.session_id
    assert committed.data["content"] == queued.data["content"]
    assert (await parent.watch.expect("turn_result")).data["result"] == "approved"
    await parent.watch.expect("done")

    await http.unsubscribe(sid, driver.client_id)
    # A directory spelling must not evict the real owner.
    with pytest.raises(DriverHttpError) as invalid:
        await http.release_session(f"{sid}/")
    assert invalid.value.status == 404
    assert (await parent.release())["released"] is True
    await http.subscribe(sid, driver.client_id)
    assert (await parent.chat("continue")).data["result"] == "continued"
    context = probe.last_request(PARENT).context()
    context.assert_tool_pairing()
    assert context.texts("user") == [
        "review",
        f"[wing] comes from wing session: {child.session_id}\n\n{queued.data['content']}",
        "continue",
    ]
    (row,) = (await _settled(probe, retried["wake"]["id"])).values()
    assert row["fire_count"] == 1
    metrics = await scrape_metrics(http)
    assert (
        metrics.value("wing_wake_deliveries_total", kind="session", outcome="delivered")
        == 1
    )


@pytest.mark.probe_env(models=[PARENT, CHILD, LEAF])
async def test_done_passes_a_damaged_cold_source_without_reloading_it(
    probe: Probe,
) -> None:
    probe.register(CHILD, Turn.of(text="first report"), Turn.of(text="second report"))
    probe.register(PARENT, Turn.of(text="received"), Turn.of(text="confirmed"))
    parent = await probe.session(model=PARENT)
    child = await probe.session(model=CHILD)
    leaf = await probe.session(model=LEAF, subscribe=False)
    upstream = (await _link(leaf, child))["wake"]
    reports = (await _link(child, parent, times=2))["wake"]
    assert (await leaf.release())["released"] is True

    # This leaf has no history. Without metadata, Python sees a missing session and ignores the marker.
    # Go reads the torn append witness during lookup and delivers despite the quiescence error.
    metadata = leaf.session_dir / "metadata.json"
    saved = metadata.rename(metadata.with_suffix(".saved"))
    marker = leaf.session_dir / ".wing-history-append"
    marker.write_bytes(b'{"previous_size":')
    try:
        await child.chat("report")
        assert (await parent.watch.expect("turn_result")).data["result"] == "received"
        assert not metadata.exists()
    finally:
        marker.unlink()
        saved.rename(metadata)

    assert (await leaf.release())["released"] is False
    await child.chat("report again")
    assert (await parent.watch.expect("turn_result")).data["result"] == "confirmed"
    rows = await _settled(probe, reports["id"])
    assert rows[reports["id"]]["fire_count"] == 2
    assert rows[upstream["id"]] == upstream
    assert (await leaf.release())["released"] is False
    first, second = parent.watch.events("user_message_accepted")
    assert "Last message:\nfirst report" in first.data["content"]
    assert "Last message:\nsecond report" in second.data["content"]
