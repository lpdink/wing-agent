from __future__ import annotations

import pytest

from wing_probe import Driver, Probe, Turn


@pytest.mark.probe_env(models=["probe/session-event-recovery-valid"])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_valid_cursor_replays_gap_and_closes_recovery_batch(probe: Probe) -> None:
    """A covered cursor receives only the gap and an explicit completion frame."""
    model = "probe/session-event-recovery-valid"
    probe.register(model, Turn.of(text="first"), Turn.of(text="second"))
    session = await probe.session(model=model)
    await session.chat("seed")
    baseline = session.watch.events("sync_session")[0].data["baseline_cursor"]

    old = await Driver.connect(probe.env)
    await old.close()
    await session.chat("during disconnect")

    resumed = await Driver.connect(probe.env)
    try:
        joined = await resumed.attach(session.session_id, subscribe=False)
        await resumed.http.request(
            "POST",
            "/api/session/subscribe",
            body={
                "session_id": session.session_id,
                "replay": False,
                "after": baseline,
            },
            headers={"X-Client-Id": resumed.client_id},
        )
        assert joined.watch.events("sync_session") == []
        completion = await joined.watch.expect("session_init")
        assert completion.data["recovery_complete"] is True
        assert joined.watch.events("turn_result")
    finally:
        await resumed.close()


@pytest.mark.probe_env(models=["probe/session-event-recovery"])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_invalid_cursor_explicitly_falls_back_to_snapshot(probe: Probe) -> None:
    """A cursor from another gateway epoch produces a visible snapshot fallback."""
    model = "probe/session-event-recovery"
    probe.register(model, Turn.of(text="first"), Turn.of(text="second"))
    session = await probe.session(model=model)
    await session.chat("seed")

    other = await Driver.connect(probe.env)
    try:
        joined = await other.attach(session.session_id, subscribe=False)
        await other.http.request(
            "POST",
            "/api/session/subscribe",
            body={
                "session_id": session.session_id,
                "replay": False,
                "after": {
                    "epoch": "old-gateway",
                    "session_id": session.session_id,
                    "generation": 0,
                    "seq": 0,
                },
            },
            headers={"X-Client-Id": other.client_id},
        )
        snapshot = await joined.watch.expect("sync_session")
        assert snapshot.data["fallback_reason"] == "epoch"
        assert joined.watch.events("session_init")
        assert joined.watch.events("context_stats")
    finally:
        await other.close()
