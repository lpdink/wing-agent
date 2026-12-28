"""Interrupting a stalled Provider must free the session before the late reply."""

import asyncio

import pytest

from wing_probe import Probe, Turn

MODEL = "probe/worker-interrupt-recovery"


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
async def test_interrupt_allows_retry_while_first_response_is_held(
    probe: Probe,
) -> None:
    probe.register(MODEL, Turn.of(text="late answer"), Turn.of(text="recovered"))
    session = await probe.session(model=MODEL)
    with probe.provider.hold_first_content(MODEL) as reached:
        await session.send("original")
        await asyncio.wait_for(reached.wait(), timeout=5)
        assert (await session.interrupt())["ok"]
        await session.watch.expect("interrupted")
        assert (await session.info())["status"] == "idle"
        assert (await session.chat("retry")).data["result"] == "recovered"
        await session.watch.expect("done")
    session.watch.assert_never(["error", "notice"])
    assert len(session.watch.events("turn_result")) == 1
    assert len(probe.requests_for(MODEL)) == 2
    assert probe.context(MODEL, 1).texts("user") == ["original", "retry"]
    assert [m["content"] for m in probe.history(session).messages()] == [
        "original",
        "retry",
        "recovered",
    ]
