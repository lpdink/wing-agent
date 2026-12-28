"""Template replacement must account for inputs queued during execution."""

import asyncio

import pytest

from wing_probe import DriverHttpError, Probe, Session, Turn

MODEL = "probe/compact-replacement"
pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]


async def _queue_and_switch(session: Session, count: int) -> None:
    queued: list[str] = []
    for index in range(count):
        request_id = await session.send(f"queued input {index}")
        await session.watch.expect(
            "user_message_queued", where={"origin_request_id": request_id}
        )
        queued.append(request_id)

    response = await session.driver.http.update_session(
        session.session_id, agent="default"
    )
    assert response["ok"]
    changed = await session.watch.expect(
        "session_state_changed", where={"agent": "default"}
    )
    receipts = session.watch.events("interrupted")
    # One receipt lists all dropped IDs in queue order. An empty queue gets none.
    expected = [queued] if queued else []
    assert [event.data["dropped_request_ids"] for event in receipts] == expected
    assert all(event.index < changed.index for event in receipts)
    assert [
        event["dropped_request_ids"]
        for event in session.history.events()
        if event["type"] == "interrupted"
    ] == expected


@pytest.mark.timeout(60)
@pytest.mark.parametrize("queue_size", [0, 2], ids=["empty", "queued"])
async def test_switch_during_manual_compact(probe: Probe, queue_size: int) -> None:
    probe.register(
        MODEL,
        Turn.of(text="before"),
        Turn.of(text="<summary>discard</summary>", first_delay=20),
    )
    session = await probe.session(model=MODEL)
    await session.chat("seed")
    compact = asyncio.create_task(session.compact())
    try:
        async with asyncio.timeout(10):
            while not any(not req.stream for req in probe.requests_for(MODEL)):
                await asyncio.sleep(0.02)
        await _queue_and_switch(session, queue_size)
        with pytest.raises(DriverHttpError) as failure:
            await compact
        assert failure.value.status == 409
    finally:
        compact.cancel()
        await asyncio.gather(compact, return_exceptions=True)
    assert [m["content"] for m in session.history.messages()] == ["seed", "before"]


async def test_switch_during_active_turn_reports_only_queued_input(
    probe: Probe,
) -> None:
    probe.register(MODEL, Turn.of(text="unfinished"))
    session = await probe.session(model=MODEL)
    with probe.provider.hold_first_content(MODEL) as reached:
        await session.send("running")
        await asyncio.wait_for(reached.wait(), timeout=10)
        await _queue_and_switch(session, 1)
