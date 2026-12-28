"""Check the counters emitted by public Wake and archive failure paths."""

import pytest
from _metrics_helpers import scrape_metrics

from wing_probe import DriverHttpError, Probe, Turn

MODEL = "probe/data-metrics"
pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]


async def test_wake_cycle_rejection_increments_counter(probe: Probe) -> None:
    parent = await probe.session(model=MODEL)
    child = await probe.session(model=MODEL)
    http = probe.driver_required.http
    await http.create_wake(
        kind="session",
        source_session_id=child.session_id,
        target_session_id=parent.session_id,
        cycle_guard=True,
    )
    before = await scrape_metrics(http)
    source, target = parent.session_id, child.session_id
    with pytest.raises(DriverHttpError) as caught:
        await http.create_wake(
            kind="session",
            source_session_id=source,
            target_session_id=target,
            cycle_guard=True,
        )
    assert caught.value.status == 409
    assert caught.value.call.response["error"] == "wake_cycle"
    assert (
        await http.create_wake(
            kind="session", source_session_id=source, target_session_id=target
        )
    )["created"] is True
    after = await scrape_metrics(http)
    sample = ("wing_wake_cycles_rejected_total", ())
    assert (
        after.samples[sample].value
        == (before.samples[sample].value if sample in before.samples else 0) + 1
    )


async def test_corrupt_archive_restore_increments_counter(probe: Probe) -> None:
    probe.register(MODEL, Turn.of(text="archived"))
    session = await probe.session(model=MODEL)
    assert (await session.chat("history for archive")).data["subtype"] == "success"
    driver = probe.driver_required
    sid = session.session_id
    await driver.http.unsubscribe(sid, driver.client_id)
    assert (
        await driver.http.request(
            "POST", "/api/session/archive", body={"session_id": sid}
        )
    )["changed"] is True
    archive = probe.env.sessions_path / ".archive" / sid
    (archive / "history.jsonl").unlink()
    damaged = archive / "history.jsonl.gz"
    damaged.write_bytes(b"bad gzip fixture")
    before = await scrape_metrics(driver.http)
    with pytest.raises(DriverHttpError) as caught:
        await driver.http.request(
            "POST", "/api/session/archive", body={"session_id": sid, "archived": False}
        )
    assert caught.value.status == 409
    assert damaged.read_bytes() == b"bad gzip fixture"
    assert not probe.env.session_dir(sid).exists()
    after = await scrape_metrics(driver.http)
    sample = (
        "wing_errors_total",
        (("component", "store"), ("kind", "archive_corrupt")),
    )
    assert (
        after.samples[sample].value
        == (before.samples[sample].value if sample in before.samples else 0) + 1
    )
