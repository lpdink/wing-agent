"""Tool bindings and conversation history through failed writes and compaction."""

from __future__ import annotations

import asyncio
import json

import pytest
from _compact_metrics import compaction_metrics, register_compaction_script
from _probe_media_images import png
from _session_helpers import evict, midjoin_snapshot, require_session_row

from wing_probe import (
    DriverHttp,
    DriverHttpError,
    Probe,
    Turn,
    Usage,
    compact_node_text,
)

MODEL = "probe/journal-recovery"
pytestmark = pytest.mark.asyncio


@pytest.mark.probe_env(models=[MODEL])
async def test_failed_tool_reminder_does_not_survive_restart(probe: Probe) -> None:
    probe.register(
        MODEL, Turn.of(text="saved"), Turn.of(text="other"), Turn.of(text="ready")
    )
    session = await probe.session(model=MODEL, tools=["Read"])
    await session.chat("original")
    await session.watch.expect("done")
    original = (await session.get())["messages"]
    other = await probe.session(model=MODEL)
    history = session.session_dir / "history.jsonl"
    metadata = session.session_dir / "metadata.json"
    saved = history.rename(history.with_suffix(".saved"))
    history.mkdir()
    try:
        with pytest.raises(DriverHttpError) as failed:
            await session.set_tools(["Write"])
        assert failed.value.status == 500
        assert json.loads(metadata.read_bytes())["tools"] == ["Read"]
        assert (await other.chat("unaffected")).data["result"] == "other"
        assert probe.context(MODEL, 1).texts("user") == ["unaffected"]
        await probe.env.kill_gateway()
        await probe.restart_gateway()
        # A failed cold load must not install an empty session over the original.
        async with DriverHttp(probe.env.gateway_url) as cold:
            with pytest.raises(DriverHttpError) as unreadable:
                await cold.resume_session(session.session_id)
            assert unreadable.value.status == 500
    finally:
        history.rmdir()
        saved.rename(history)

    # A damaged auxiliary entry must not block recovery of the main log.
    probe.history(session).aux_path("pending_compact").mkdir()
    resumed = await probe.resume(session.session_id)
    sync = await resumed.watch.expect("sync_session")
    assert sync.data["messages"] == original
    assert (await resumed.get())["agent"]["tools"] == ["Read"]
    assert (await resumed.set_tools(["Write"]))["ok"]
    await evict(probe, session.session_id)
    driver = probe.driver_required
    await driver.http.subscribe(session.session_id, driver.client_id)
    state = (await resumed.watch.expect("sync_session")).data
    assert state["agent"]["tools"] == ["Write"]
    assert state["messages"][:-1] == original
    reminder = state["messages"][-1]["content"]
    assert "Removed: Read" in reminder and "Added: Write" in reminder
    assert (await resumed.chat("continue")).data["result"] == "ready"
    context = probe.context(MODEL, 2)
    assert context.tool_names == ["Read"]
    assert [m.content for m in context.messages] == [
        "original",
        "saved",
        reminder,
        "continue",
    ]


@pytest.mark.probe_env(
    models=[MODEL], context_window_tokens=1000, keep_recent_tokens=400
)
async def test_memory_compaction_keeps_binding_and_first_text_title(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> None:
    rounds = range(3, 9)
    register_compaction_script(
        probe,
        monkeypatch,
        MODEL,
        [
            Turn.of(text="first", usage=Usage(700, 5)),
            Turn.of(text="second", usage=Usage(700, 5)),
            *(Turn.of(text=f"reply {n}", usage=Usage(1200, 5)) for n in rounds),
        ],
        Turn.of(text="<summary>stored in memory</summary>", usage=Usage(700, 5)),
    )
    session = await probe.session(model=MODEL, backend="memory", tools=["Read"])
    http = probe.driver_required.http
    upload = await http.upload_media(session.session_id, png(), name="entry.png")
    await session.send("", media=[upload["media"]])
    assert (await session.watch.expect("turn_result")).data["result"] == "first"
    row = require_session_row(await http.list_sessions(), session.session_id)
    assert row["name"] == "[image message]"
    original = probe.context(MODEL, 0).messages[0].content
    assert (await session.chat("start compaction")).data["result"] == "second"
    await session.watch.expect("done")
    # Switch tools after generation. Delivery to the session can still be pending.
    generated = (
        "wing_compaction_generation_total",
        (("mode", "auto"), ("outcome", "generated")),
    )
    async with asyncio.timeout(10):
        while True:
            sample = (await compaction_metrics(probe)).samples.get(generated)
            if sample is not None and sample.value > 0:
                break
            await asyncio.sleep(0.05)
    assert (await session.set_tools(["Write"]))["ok"]
    reminder = (await session.get())["messages"][-1]["content"]
    assert "Added: Write" in reminder
    retained = ["first", "start compaction", "second", reminder]
    async with asyncio.timeout(15):
        for n in rounds:
            prompt, reply = f"input {n}", f"reply {n}"
            result = await session.chat(prompt)
            assert result.data["result"] == reply
            await session.watch.expect("done")
            streams = [r for r in probe.requests_for(MODEL) if r.stream]
            assert len(streams) == n
            context = streams[-1].context()
            contents = [m.content for m in context.messages]
            refreshes = session.watch.events("session_history_refreshed")
            if refreshes:
                # The third request still uses the second reply's below-threshold usage.
                assert n > 3
                (refresh,) = refreshes
                expected = [
                    compact_node_text("stored in memory"),
                    *[m for m in retained if m != reminder],
                    prompt,
                ]
                assert refresh.index < result.index
                assert [m["content"] for m in refresh.data["messages"]] == expected
                assert context.tool_names == ["Write"]
                assert contents == expected
                break
            assert context.tool_names == ["Read"]
            assert contents == [original, *retained, prompt]
            retained.extend([prompt, reply])
        else:
            pytest.fail("memory compaction never refreshed the session history")
    async with midjoin_snapshot(probe, session.session_id) as sync:
        assert [m["content"] for m in sync["messages"]] == [*expected, reply]
    row = require_session_row(await http.list_sessions(), session.session_id)
    assert row["name"] == "start compaction"
    assert not session.session_dir.exists()


@pytest.mark.probe_env(models=[MODEL])
async def test_reply_write_failure_preserves_committed_input(probe: Probe) -> None:
    probe.register(MODEL, Turn.of(text="lost reply"), Turn.of(text="recovered"))
    session = await probe.session(model=MODEL)
    history = session.session_dir / "history.jsonl"
    with probe.provider.hold_first_content(MODEL) as reached:
        await session.send("keep this")
        await asyncio.wait_for(reached.wait(), timeout=10)
        committed = await session.watch.expect("user_message_committed")
        saved = history.rename(history.with_suffix(".saved"))
        history.mkdir()
    try:
        result = await session.watch.expect("turn_result", within=10)
        assert result.data["subtype"] == "error_during_execution"
        await session.watch.expect("error")
        await session.watch.expect("done")
    finally:
        history.rmdir()
        saved.rename(history)
    await probe.env.kill_gateway()
    with history.open("ab") as stream:
        stream.write(b'{"role":"assistant","content":"lost')
    await probe.restart_gateway()
    resumed = await probe.resume(session.session_id)
    sync = await resumed.watch.expect("sync_session")
    (user,) = sync.data["messages"]
    assert user["uuid"] == committed.data["message_uuid"]
    assert (await resumed.chat("retry")).data["result"] == "recovered"
    assert [m.content for m in probe.context(MODEL, 1).messages] == [
        "keep this",
        "retry",
    ]
    await resumed.watch.expect("done")
    await evict(probe, session.session_id)
    async with midjoin_snapshot(probe, session.session_id) as state:
        assert [m["content"] for m in state["messages"]] == [
            "keep this",
            "retry",
            "recovered",
        ]
