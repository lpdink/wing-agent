"""Session routing and bus subscriber counts over the public protocol."""

from __future__ import annotations

import pytest
from _metrics_helpers import scrape_metrics

from wing_probe import Driver, DriverHttpError, Probe, Turn

MODEL = "probe/eventbus-fanout"


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_fanout_and_subscriber_count_with_live_sessions(probe: Probe) -> None:
    probe.register(
        MODEL, Turn.of(text="one subscriber"), Turn.of(text="two subscribers")
    )
    driver = probe.driver_required
    before = await scrape_metrics(driver.http)
    subscribers = before.value("wing_event_bus_subscribers")
    assert subscribers > 0

    session = await probe.session(model=MODEL)
    await session.watch.expect("sync_session")
    idle_sessions = [await probe.session(subscribe=False) for _ in range(16)]
    after = await scrape_metrics(driver.http)
    assert after.value("wing_sessions_live", status="idle") == (
        before.value("wing_sessions_live", status="idle") + len(idle_sessions) + 1
    )

    sid = session.session_id
    other = await Driver.connect(probe.env)
    try:
        joined = await other.attach(sid, subscribe=False)
        unrelated = await other.attach(idle_sessions[0].session_id)
        await unrelated.watch.expect("sync_session")

        assert (await session.chat("first round")).data["subtype"] == "success"
        await other.http.subscribe(unrelated.session_id, other.client_id)
        # 定向快照与此前的流式事件共用这条连接的发送队列。
        await unrelated.watch.expect("sync_session")
        assert joined.watch.events() == []

        await other.http.subscribe(sid, other.client_id)
        await joined.watch.expect("sync_session")
        result = await session.chat("second round")
        assert (await joined.watch.expect("turn_result")).data == result.data
        assert len(session.watch.events("sync_session")) == 1
        assert [event.data["content"] for event in joined.watch.events("text")] == [
            "two subscribers"
        ]

        await driver.http.unsubscribe(sid, driver.client_id)
        with pytest.raises(DriverHttpError) as pinned:
            await driver.http.release_session(sid)
        assert pinned.value.status == 409
        assert "subscribed" in pinned.value.call.response["detail"]
        await other.http.unsubscribe(sid, other.client_id)
        assert (await driver.http.release_session(sid))["released"] is True
    finally:
        await other.close()

    assert after.value("wing_event_bus_subscribers") == subscribers
