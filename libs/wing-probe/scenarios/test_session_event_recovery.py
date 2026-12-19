from __future__ import annotations

import pytest

from wing_probe import Driver, Probe, Turn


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
