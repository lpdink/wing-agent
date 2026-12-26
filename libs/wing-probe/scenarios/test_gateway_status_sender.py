"""Sender and tool success facts survive a fresh gateway and subscription."""

from __future__ import annotations

import pytest

from wing_probe import Probe, ToolCall, Turn
from wing_probe.driver import DriverHttpError

MODEL = "probe/status-sender"


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_sender_and_tool_failure_replay_after_restart(probe: Probe) -> None:
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[ToolCall("Read", {"path": "absent.txt"}, id="failed-read")]
        ),
        Turn.of(text="the file is absent"),
    )
    session = await probe.session(model=MODEL, tools=["Read"], yolo=True)
    sid = session.session_id
    http = probe.driver_required.http
    sent = await http.request(
        "POST",
        "/api/session/send",
        body={
            "session_id": sid,
            "content": "open the file",
            "origin_session_id": "caller",
            "sender": "wake",
        },
    )
    queued = await session.watch.expect("user_message_queued")
    committed = await session.watch.expect("user_message_committed")
    accepted = await session.watch.expect("user_message_accepted")
    for event in (queued, committed, accepted):
        assert event.data["sender"] == "agent", event.data
        assert event.data["origin_session_id"] == "caller", event.data
    assert queued.data["origin_request_id"] == sent["request_id"]
    assert committed.data["origin_request_ids"] == [sent["request_id"]]
    assert accepted.data["origin_request_id"] == sent["request_id"]
    tool = await session.watch.expect("tool_call_result")
    assert tool.data["tool_success"] is False
    result = await session.watch.expect("turn_result")
    assert result.data["subtype"] == "success"
    await session.watch.expect("done")

    path = "/api/session/status"
    before = await http.request("GET", path, params={"session_id": sid})
    assert before["status"] == "idle"
    assert before["last_turn_subtype"] == "success"

    await probe.restart_gateway()
    http = probe.driver_required.http
    with pytest.raises(DriverHttpError) as inactive:
        await http.request("GET", path, params={"session_id": sid})
    assert inactive.value.status == 404
    assert inactive.value.call.response["error"] == "not_found"
    resumed = await probe.resume(sid)
    snapshot = (await resumed.watch.expect("sync_session")).data
    history = (await resumed.get())["messages"]
    assert snapshot["messages"] == history
    assert history[0]["sender"] == "agent"
    assert history[0]["origin_session_id"] == "caller"
    assert history[0]["uuid"] == committed.data["message_uuid"]
    (failed,) = [message for message in history if message["role"] == "tool"]
    assert failed["tool_call_id"] == "failed-read"
    assert failed["tool_success"] is False
    assert "sender" not in failed
    assert await http.request("GET", path, params={"session_id": sid}) == before
    request = probe.requests_for(MODEL)[0]
    (user,) = request.context().messages_of("user")
    assert user.content == "[wing] comes from wing session: caller\n\nopen the file"
