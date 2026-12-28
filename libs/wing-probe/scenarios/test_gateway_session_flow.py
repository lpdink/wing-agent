"""Exercise creation, provider calls and settlement through public HTTP and WS."""

from __future__ import annotations

import asyncio
from contextlib import closing

import pytest

from wing_probe import (
    Driver,
    DriverHttpError,
    Probe,
    ToolCall,
    Turn,
    Usage,
    read_only_connect,
)

MODEL = "probe/gateway-session-flow"
SID = "flow-external-id"


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
async def test_restart_through_tool_aside_interrupt_and_replay(probe: Probe) -> None:
    prompt_usage = Usage(prompt_tokens=1000, completion_tokens=5)
    cached_usage = Usage(prompt_tokens=1200, completion_tokens=6, cached_tokens=1000)
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall("Read", {"path": "sample.txt"})]),
        Turn.of(text="Main tool answer", usage=prompt_usage),
        Turn.of(text="Main request to interrupt"),
        Turn.of(text="Aside answer", thinking="Aside reasoning", usage=cached_usage),
        Turn.of(text="First cancelled answer"),
        Turn.of(text="Second cancelled answer"),
        Turn.of(text="Continued after reconnect"),
    )
    (probe.workspace / "sample.txt").write_text("tool fixture", encoding="utf-8")
    creation = {
        "session_id": SID,
        "title": "Flow 标题",
        "workspace": str(probe.workspace),
        "thinking": False,
        "agent": {
            "model_id": MODEL,
            "tools": ["Read"],
            "append_system_prompt": "Persist this creation instruction.",
            "yolo": True,
        },
    }
    http = probe.driver_required.http
    created = await http.request("POST", "/api/session/create", body=creation)
    assert created["session_id"] == SID and created["title"] == creation["title"]
    meta = probe.history(SID).metadata()
    assert meta is not None and meta["thinking"] is False
    assert meta["append_system_prompt"] == creation["agent"]["append_system_prompt"]
    assert "last_interaction" not in meta
    assert not probe.history(SID).path.exists()
    assert len(probe.requests_for(MODEL)) == 0

    await probe.env.kill_gateway()
    await probe.restart_gateway()
    session = await probe.resume(SID)
    http = session.driver.http
    assert (await session.watch.expect("sync_session")).data["messages"] == []
    assert probe.history(SID).metadata() == meta
    assert not probe.history(SID).path.exists()
    adopted = await http.request(
        "POST",
        "/api/session/create",
        body=creation | {"title": "Ignored", "thinking": True},
    )
    assert adopted == created
    assert (await session.info())["thinking"] is False

    observer = await Driver.connect(probe.env)
    try:
        joined = await observer.attach(SID, subscribe=False)
        headers = {"X-Client-Id": observer.client_id}
        await observer.http.request(
            "POST",
            "/api/session/subscribe",
            headers=headers,
            body={"session_id": SID, "replay": True, "kinds": []},
        )
        assert (await joined.watch.expect("sync_session")).data["messages"] == []
        await joined.watch.expect("context_stats")
        await observer.http.request(
            "POST",
            "/api/session/subscribe",
            headers=headers,
            body={"session_id": SID, "replay": False, "kinds": ["turn_result"]},
        )
        await joined.watch.expect("context_stats")
        cursor = joined.watch.cursor

        async def send_first() -> dict:
            return await http.request(
                "POST",
                "/api/session/send",
                body={
                    "session_id": SID,
                    "content": "Read the fixture",
                    "request_id": "flow-input",
                },
            )

        replies = await asyncio.gather(
            send_first(), send_first(), return_exceptions=True
        )
        assert [reply for reply in replies if isinstance(reply, dict)] == [
            {"ok": True, "request_id": "flow-input"}
        ]
        (duplicate,) = [
            reply for reply in replies if isinstance(reply, DriverHttpError)
        ]
        assert duplicate.status == 400
        ack = await session.watch.expect(
            "delivered", where={"request_id": "flow-input"}
        )
        commit = await session.watch.expect("user_message_committed")
        assert ack.index < commit.index
        assert commit.data["origin_request_ids"] == ["flow-input"]
        tool = await session.watch.expect("tool_result_turn")
        assert tool.data["is_error"] is False and "tool fixture" in tool.data["content"]
        result = await session.watch.expect("turn_result")
        assert result.data["result"] == "Main tool answer"
        assert (await joined.watch.expect("turn_result")).data == result.data
        assert [event.type for event in joined.timeline.events(since=cursor)] == [
            "turn_result"
        ]
        assert (
            len(session.watch.events("delivered", where={"request_id": "flow-input"}))
            == 1
        )
        assert len(probe.requests_for(MODEL)) == 2

        confirmed = (await session.get())["messages"]
        assert confirmed[-1]["turn_result"]["duration_ms"] == result.data["duration_ms"]
        confirmed_metadata = probe.history(SID).metadata()
        assert confirmed_metadata is not None
        assert confirmed_metadata["session_name"] == creation["title"]
    finally:
        await observer.close()

    with probe.provider.hold_first_content(MODEL) as main:
        await session.send("Hold the main turn")
        await asyncio.wait_for(main.wait(), timeout=15)
        assert (await session.info())["status"] == "working"
        disk_before = (probe.history(SID).records, probe.history(SID).metadata())
        side = await session.aside("What did Read return?", request_id="flow-aside")
        done = await session.watch.expect(
            "aside_done", where={"request_id": "flow-aside"}
        )
        assert done.data["content"] == side["content"] == "Aside answer"
        assert done.data["reasoning_content"] == "Aside reasoning"
        assert side["cache_expected_tokens"] == 1000 and side["cache_verdict"] == "hit"
        assert (
            probe.history(SID).records,
            probe.history(SID).metadata(),
        ) == disk_before
        assert (await session.info())["status"] == "working"

        with probe.provider.hold_first_content(MODEL) as first:
            a = asyncio.create_task(session.aside("First", request_id="flow-a"))
            await asyncio.wait_for(first.wait(), timeout=15)
            with probe.provider.hold_first_content(MODEL) as second:
                b = asyncio.create_task(session.aside("Second", request_id="flow-b"))
                await asyncio.wait_for(second.wait(), timeout=15)
                with pytest.raises(DriverHttpError) as duplicate_aside:
                    await session.aside("Same identity", request_id="flow-a")
                assert duplicate_aside.value.status == 400
                assert (await session.interrupt())["ok"] is True
                answers = await asyncio.gather(a, b, return_exceptions=True)
            assert all(
                isinstance(answer, DriverHttpError) and answer.status == 409
                for answer in answers
            )

    for request_id in ("flow-a", "flow-b"):
        failed = await session.timeline.wait_for(
            lambda event: event.matches(("aside_failed",), {"request_id": request_id}),
            within=15,
            from_cursor=False,
        )
        assert failed is not None and failed.data["message"] == "interrupted"
        events = session.watch.events(
            ("aside_done", "aside_failed"), where={"request_id": request_id}
        )
        assert [event.type for event in events] == ["aside_failed"]
    assert await session.timeline.wait_for(
        lambda event: event.type == "interrupted", within=15, from_cursor=False
    )
    assert len(probe.requests_for(MODEL)) == 6
    persisted = probe.history(SID)
    persisted.assert_chain_invariants()
    persisted.assert_tool_pairing()
    assert not any(
        str(record.get("type", "")).startswith("aside_") for record in persisted.records
    )

    reconnected = await Driver.connect(probe.env)
    try:
        joined = await reconnected.attach(SID)
        replay = await joined.watch.expect("sync_session")
        assert replay.data["status"] == "idle"
        assert replay.data["messages"][: len(confirmed)] == confirmed
        assert replay.data["messages"] == (await session.get())["messages"]
        assert any(event["type"] == "interrupted" for event in replay.data["events"])
        assert (await joined.chat("Continue")).data[
            "result"
        ] == "Continued after reconnect"
    finally:
        await reconnected.close()


@pytest.mark.parametrize(
    ("protocol", "thinking"),
    [
        pytest.param("openai", False, marks=pytest.mark.probe_env(models=[MODEL])),
        pytest.param(
            "anthropic",
            True,
            marks=pytest.mark.probe_env(
                models=[MODEL], provider_extra={"protocol": "anthropic"}
            ),
        ),
    ],
)
@pytest.mark.asyncio
async def test_creation_payload_survives_restart_after_invalid_prompt(
    probe: Probe, protocol: str, thinking: bool
) -> None:
    http = probe.driver_required.http
    raw = (
        b'{"session_id":"flow-external-id","agent":{"append_system_prompt":"\\ud800"}}'
    )
    with pytest.raises(DriverHttpError) as failure:
        await http.request(
            "POST",
            "/api/session/create",
            content=raw,
            headers={"content-type": "application/json"},
        )
    assert failure.value.status == 400
    assert probe.history(SID).metadata() is None
    assert not probe.env.session_dir(SID).exists()
    with pytest.raises(DriverHttpError) as absent:
        await probe.resume(SID)
    assert absent.value.status == 404
    assert (await http.list_sessions())["sessions"] == []
    database = probe.env.wing_home / "core" / "wing.db"
    with closing(read_only_connect(database)) as conn:
        assert conn.execute("SELECT session_id FROM session_catalog").fetchall() == []
    assert probe.requests.count() == 0

    probe.register(MODEL, Turn.of(text="First answer"))
    await http.request(
        "POST",
        "/api/session/create",
        body={
            "session_id": SID,
            "thinking": thinking,
            "agent": {
                "model_id": MODEL,
                "append_system_prompt": "Creation-time instruction",
            },
        },
    )
    metadata = probe.history(SID).metadata()
    assert metadata is not None and metadata["thinking"] is thinking
    assert metadata["append_system_prompt"] == "Creation-time instruction"
    await probe.env.kill_gateway()
    await probe.restart_gateway()
    restored = await probe.resume(SID)
    assert (await restored.watch.expect("sync_session")).data["messages"] == []
    assert probe.history(SID).metadata() == metadata
    assert (await restored.info())["thinking"] is thinking
    assert (await restored.chat("First prompt")).data["result"] == "First answer"
    call = probe.request(MODEL).body
    if protocol == "anthropic":
        assert call["thinking"]["type"] == "enabled"
        assert "Creation-time instruction" in str(call["system"])
    else:
        assert call["enable_thinking"] is False
        assert "Creation-time instruction" in call["messages"][0]["content"]
