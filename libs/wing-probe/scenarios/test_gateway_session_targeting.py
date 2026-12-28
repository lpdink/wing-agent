"""An attached client is never an implicit target for session mutations."""

import asyncio

import pytest

from wing_probe import DriverHttpError, Probe, Turn

MODEL = "probe/session-targeting"


@pytest.mark.asyncio
@pytest.mark.probe_env(models=[MODEL])
async def test_unaddressed_controls_cannot_change_an_attached_turn(
    probe: Probe,
) -> None:
    probe.register(MODEL, Turn.of(text="still running"))
    session = await probe.session(model=MODEL)
    sid = session.session_id
    driver = probe.driver_required
    http = driver.http
    headers = {"X-Client-Id": driver.client_id}
    with probe.provider.hold_first_content(MODEL) as started:
        await session.send("keep this turn")
        await asyncio.wait_for(started.wait(), timeout=10)
        info = await session.info()
        assert info["status"] == "working"
        for operation, body in (
            ("interrupt", {}),
            ("release", {}),
            ("compact", {"instruction": "discard this"}),
            ("update", {"title": "wrong target"}),
            ("tag", {"add": ["wrong"]}),
        ):
            with pytest.raises(DriverHttpError) as rejected:
                await http.request(
                    "POST", f"/api/session/{operation}", body=body, headers=headers
                )
            assert rejected.value.status == 422, rejected.value.call.render()
        status = await http.request(
            "GET", "/api/session/status", params={"session_id": sid}
        )
        assert status["status"] == "working"
        assert probe.requests.count(MODEL) == 1
    result = await session.watch.expect("turn_result")
    assert result.data["result"] == "still running"
    await session.watch.expect("done")
    after = await session.info()
    assert after["tags"] == info["tags"] == []
    assert after["session_name"] == info["session_name"]
    assert after["last_turn_subtype"] == "success"

    targets = (await session.branches())["targets"]
    anchor = targets[0]["uuid"]
    before = (await session.get())["messages"]
    # Even a connected, subscribed reader must explicitly select a session.
    for resource in ("status", "info", "get", "branches"):
        with pytest.raises(DriverHttpError) as unaddressed:
            await http.request("GET", f"/api/session/{resource}", headers=headers)
        assert unaddressed.value.status == 422
        assert "keep this turn" not in str(unaddressed.value.call.response)
    with pytest.raises(DriverHttpError) as missing_source:
        await http.request(
            "POST",
            "/api/session/fork",
            body={"session_id": sid, "target_uuid": anchor},
            headers=headers,
        )
    assert missing_source.value.status == 422
    with pytest.raises(DriverHttpError) as missing_target:
        await http.request(
            "POST", "/api/session/rewind", body={"session_id": sid}, headers=headers
        )
    assert missing_target.value.status == 422
    assert (await session.branches())["targets"] == targets
    assert (await session.get())["messages"] == before
    assert [row["id"] for row in (await http.list_sessions())["sessions"]] == [sid]
    fork = await http.fork_session(sid, anchor)
    assert fork["session_id"] != sid and fork["draft"] == "keep this turn"
