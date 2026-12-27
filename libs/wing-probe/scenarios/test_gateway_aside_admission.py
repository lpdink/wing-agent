"""Rejected side questions have no effects on model calls or main history."""

import pytest

from wing_probe import DriverHttpError, Probe, Turn, Usage

MODEL = "probe/aside-admission"


@pytest.mark.asyncio
@pytest.mark.probe_env(models=[MODEL])
async def test_rejected_questions_leave_the_next_aside_correlatable(
    probe: Probe,
) -> None:
    probe.register(
        MODEL,
        Turn.of(text="main", usage=Usage(50, 4)),
        Turn.of(text="side", usage=Usage(60, 2)),
    )
    session = await probe.session(model=MODEL)
    assert (await session.chat("main question")).data["result"] == "main"
    sid = session.session_id
    http = probe.driver_required.http
    before = (await session.get())["messages"]
    usage = (await session.info())["usage"]

    with pytest.raises(DriverHttpError) as missing:
        await http.request("POST", "/api/session/aside", body={"session_id": sid})
    assert missing.value.status == 422
    with pytest.raises(DriverHttpError) as unknown:
        await http.request(
            "POST",
            "/api/session/aside",
            body={"session_id": "absent", "content": "hello"},
        )
    assert unknown.value.status == 404
    with pytest.raises(DriverHttpError) as blank:
        await session.aside(" \t\n")
    assert blank.value.status == 400 and "empty" in blank.value.call.response["detail"]
    with pytest.raises(DriverHttpError) as invalid:
        await http.request(
            "POST",
            "/api/session/aside",
            content=rb'{"session_id":"%s","content":"\ud800"}' % sid.encode(),
            headers={"content-type": "application/json"},
        )
    assert invalid.value.status == 400
    assert "aside question must be UTF-8" in invalid.value.call.response["detail"]
    assert probe.requests.count(MODEL) == 1

    answer = await session.aside("side question")
    assert answer["ok"] and answer["request_id"]
    started = await session.watch.expect("aside_started")
    done = await session.watch.expect("aside_done")
    assert started.data["request_id"] == done.data["request_id"] == answer["request_id"]
    assert done.data["content"] == answer["content"] == "side"
    assert (await session.get())["messages"] == before
    assert (await session.info())["usage"] == usage
    with pytest.raises(DriverHttpError) as invalid_window:
        await http.request(
            "GET", "/api/session/cache", params={"session_id": sid, "limit": 0}
        )
    assert invalid_window.value.status == 422
    with pytest.raises(DriverHttpError) as missing_session:
        await http.request("GET", "/api/session/cache", params={"limit": 2})
    assert missing_session.value.status == 422
    ledger = await http.request(
        "GET", "/api/session/cache", params={"session_id": sid, "limit": 2}
    )
    assert [call["purpose"] for call in ledger["calls"]] == ["aside:btw", "main"]
