"""Cold recovery must agree with live replay and the confirmed history on disk."""

import asyncio
import json
import os

import pytest
from _session_helpers import require_session_row

from wing_probe import (
    Driver,
    DriverHttpError,
    Probe,
    ScriptedHTTPError,
    ToolCall,
    Turn,
    Usage,
    compact_node_text,
)

MODEL = "probe/cold-hydration"
# Multibyte text grows the log across compactions while each request stays below
# the provider's 1 MiB limit and the model's automatic compaction threshold.
LONG_TEXT = '{"uuid":"decoy","parent_uuid":"old"}\n正文 ' + "文" * (240 * 1024)
pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]


async def test_tool_call_id_reuse_between_batches_survives_restart(
    probe: Probe,
) -> None:
    def read(path: str) -> Turn:
        return Turn.of(tool_calls=[ToolCall("Read", {"path": path}, id="lookup")])

    (probe.workspace / "first").write_text("first result", encoding="utf-8")
    (probe.workspace / "second").write_text("second result", encoding="utf-8")
    probe.register(
        MODEL,
        read("missing"),
        read("first"),
        Turn.of(text="found"),
        read("second"),
        Turn.of(text="continued"),
    )
    session = await probe.session(model=MODEL, tools=["Read"], yolo=True)
    assert (await session.chat("look up first")).data["result"] == "found"
    await session.watch.expect("done")
    hot = (await session.get())["messages"]
    hot_tools = [m for m in hot if m["role"] == "tool"]
    assert [m["tool_success"] for m in hot_tools] == [False, True]

    await probe.restart_gateway()
    resumed = await probe.resume(session.session_id)
    assert (await resumed.watch.expect("sync_session")).data["messages"] == hot
    assert (await resumed.chat("look up second")).data["result"] == "continued"
    await resumed.watch.expect("done")
    context = probe.last_request(MODEL).context()
    assert [m.call_ids for m in context.messages if m.tool_calls] == [("lookup",)] * 3
    failed, first, second = context.messages_of("tool")
    assert failed.tool_call_id == first.tool_call_id == second.tool_call_id == "lookup"
    assert [failed.content, first.content] == [m["content"] for m in hot_tools]
    assert "first result" in first.content and "second result" in second.content
    assert probe.check_invariants() == []
    context.assert_tool_pairing()


async def test_concurrent_resume_and_subscribe_share_the_compacted_window(
    probe: Probe,
) -> None:
    ask = ToolCall(
        "AskUserQuestion", {"questions": [{"question": "Proceed?"}]}, id="check"
    )
    probe.register(
        MODEL,
        Turn.of(text="old reply"),
        Turn.of(text="acknowledged"),
        Turn.of(text="<summary>earlier facts</summary>"),
        Turn.of(text="next reply"),
        Turn.of(text="acknowledged"),
        Turn.of(text="<summary>saved facts</summary>"),
        Turn.of(text="visible reply", usage=Usage(137, 5)),
        Turn.of(tool_calls=[ask]),
        Turn.of(text="continued"),
    )
    session = await probe.session(model=MODEL, tools=["AskUserQuestion"], yolo=False)
    sid = session.session_id
    for label in ("old", "next"):
        reply = await session.chat(f"{label} {LONG_TEXT}")
        assert reply.data["result"] == f"{label} reply"
        assert (await session.chat("close section")).data["result"] == "acknowledged"
        await session.watch.expect("done")
        assert (await session.compact())["ok"]
    old = session.history
    prefix = old.path.read_bytes()
    assert [
        m["content"] for m in old.message_records() if m.get("sender") == "user"
    ] == [f"old {LONG_TEXT}", "close section", f"next {LONG_TEXT}", "close section"]
    assert (await session.chat("in window")).data["result"] == "visible reply"
    await session.watch.expect("done")
    window = (await session.get())["messages"]
    summary = compact_node_text("saved facts", last_user="close section")
    assert [m["content"] for m in window] == [summary, "in window", "visible reply"]
    hot = await session.info()
    assert hot["context_stats"] == {"message_count": len(window), "total_tokens": 137}
    assert hot["last_turn_subtype"] == "success" and hot["last_turn_end"]

    await probe.restart_gateway()
    other = await Driver.connect(probe.env)
    try:
        writer, reader = await asyncio.gather(probe.resume(sid), other.attach(sid))
        for client in (writer, reader):
            sync = (await client.watch.expect("sync_session")).data
            assert sync["messages"] == window and sync["status"] == "idle"
            assert sync["usage"] == hot["usage"]
        assert (await writer.get())["messages"] == window
        assert (await writer.info())["context_stats"] == hot["context_stats"]
        await writer.send("ask before continuing")
        await reader.watch.expect("ask", where={"tool_call_id": "check"})
        assert (await reader.interrupt())["ok"]
        for client in (writer, reader):
            await client.watch.expect("interrupted")
            client.watch.assert_never(["turn_result", "error"])
        cancelled = (await writer.get())["messages"]
        assert cancelled[:-3] == window
        prompt, call, result = cancelled[-3:]
        assert prompt["content"] == "ask before continuing"
        assert call["tool_calls"][0]["id"] == result["tool_call_id"] == "check"
        assert result["tool_success"] is False
    finally:
        await other.close()

    await probe.restart_gateway()
    resumed = await probe.resume(sid)
    replay = (await resumed.watch.expect("sync_session")).data
    assert replay["status"] == "idle" and replay["messages"] == cancelled
    compact, settled, interrupted = replay["events"]
    assert compact["type"] == "compact_done" and interrupted["type"] == "interrupted"
    assert (settled["type"], settled["tool_call_id"], settled["state"]) == (
        "ask_settled",
        "check",
        "interrupted",
    )
    info = await resumed.info()
    assert info["last_turn_subtype"] == hot["last_turn_subtype"]
    assert info["last_turn_end"] == hot["last_turn_end"]
    assert info["usage"]["turns"] == hot["usage"]["turns"]
    assert (await resumed.chat("continue")).data["result"] == "continued"
    await resumed.watch.expect("done")
    request = probe.last_request(MODEL).context()
    request.assert_tool_pairing()
    assert [(m.role, m.content) for m in request.messages] == [
        (m["role"], m["content"]) for m in cancelled
    ] + [("user", "continue")]
    (tool,) = request.messages_of("tool")
    assert (
        tool.tool_call_id == "check"
        and tool.content == "Tool call interrupted by user."
    )
    after = resumed.history
    assert after.path.read_bytes().startswith(prefix)
    assert [m["content"] for m in after.messages()[-2:]] == ["continue", "continued"]
    assert [r["uuid"] for r in after.full_chain() if r["role"] != "event"] == [
        m["uuid"] for m in after.message_records()
    ]


async def test_missing_turn_metadata_follows_both_summary_links(probe: Probe) -> None:
    probe.register(
        MODEL,
        Turn.of(text="earliest reply"),
        Turn.of(http_error=ScriptedHTTPError(400, "rejected")),
        Turn.of(text="first reply"),
        Turn.of(text="<summary>first</summary>"),
        Turn.of(text="second reply"),
        Turn.of(text="<summary>second</summary>"),
    )
    session = await probe.session(model=MODEL)
    assert (await session.chat("start")).data["subtype"] == "success"
    await session.watch.expect("done")
    failed = await session.chat("rejected input")
    assert failed.data["subtype"] == "error_during_execution"
    await session.watch.expect("done")
    failure = await session.info()
    for prompt in (LONG_TEXT, "second"):
        assert (await session.chat(prompt)).data["subtype"] == "success"
        await session.watch.expect("done")
        assert (await session.compact())["ok"]

    # A manual summary links to the last message, before its trailing turn_result.
    # The two later successes are on disk, but the failure ends the full chain of results.
    before = session.history
    assert [
        r["subtype"] for r in before.full_chain() if r.get("type") == "turn_result"
    ] == ["success", "error_during_execution"]
    await probe.env.kill_gateway()
    path = session.session_dir / "metadata.json"
    stale = json.loads(path.read_bytes())
    assert stale["last_turn_subtype"] == "success"
    del stale["last_turn_subtype"], stale["last_turn_end"]
    path.write_text(json.dumps(stale), encoding="utf-8")
    await probe.restart_gateway()
    resumed = await probe.resume(session.session_id)
    (summary,) = (await resumed.watch.expect("sync_session")).data["messages"]
    assert summary["uuid"] == before.messages()[0]["uuid"]
    row = require_session_row(
        await resumed.driver.http.list_sessions(), resumed.session_id
    )
    for state in (await resumed.info(), row, json.loads(path.read_bytes())):
        assert state["last_turn_subtype"] == "error_during_execution"
        assert state["last_turn_end"] == failure["last_turn_end"]


async def test_compacted_log_rejects_bad_recovery_boundary_and_excludes_valid_tail(
    probe: Probe,
) -> None:
    probe.register(
        MODEL,
        Turn.of(text="old reply"),
        Turn.of(text="<summary>confirmed</summary>"),
        Turn.of(text="unpublished reply"),
        Turn.of(text="recovered"),
    )
    session = await probe.session(model=MODEL, tools=["Read"], yolo=False)
    sid = session.session_id
    assert (await session.chat("old input")).data["result"] == "old reply"
    await session.watch.expect("done")
    assert (await session.compact())["ok"]
    window = (await session.get())["messages"]
    history = session.history.path
    metadata = session.session_dir / "metadata.json"
    prefix, saved = history.read_bytes(), metadata.read_bytes()
    # Keep a real, fully decodable suffix behind an unconfirmed append witness.
    tail = await session.chat("unpublished input")
    assert tail.data["result"] == "unpublished reply"
    await session.watch.expect("done")
    await probe.env.kill_gateway()
    original = history.read_bytes()
    assert b"unpublished input" in original[len(prefix) :]
    intent = session.session_dir / ".wing-history-append"
    intent.write_text(json.dumps({"previous_size": len(original) + 1}))
    metadata.write_bytes(saved)
    await probe.restart_gateway()
    http = probe.driver_required.http
    with pytest.raises(DriverHttpError) as broken:
        await http.resume_session(sid)
    assert broken.value.status == 500
    assert history.read_bytes() == original and metadata.read_bytes() == saved

    intent.write_text(json.dumps({"previous_size": len(prefix)}))
    mode = metadata.stat().st_mode
    expected = saved
    try:
        metadata.chmod(0)
        if os.access(metadata, os.R_OK):  # Privileged runners can still read mode 000.
            metadata.chmod(mode)
            expected = b"{"
            metadata.write_bytes(expected)
        with pytest.raises(DriverHttpError) as denied:
            await http.send_message(sid, "blocked")
        assert denied.value.status == 500 and "metadata.json" in str(denied.value)
    finally:
        metadata.chmod(mode)
    assert metadata.read_bytes() == expected
    if expected != saved:
        metadata.write_bytes(saved)
    assert history.read_bytes() == original and probe.requests.count(MODEL) == 3
    resumed = await probe.resume(sid)
    assert (await resumed.watch.expect("sync_session")).data["messages"] == window
    info = await resumed.info()
    assert info["tools"] == ["Read"] and info["yolo"] is False
    assert info["last_turn_end"] == json.loads(saved)["last_turn_end"]
    assert (await resumed.chat("retry")).data["result"] == "recovered"
    await resumed.watch.expect("done")
    assert [m.content for m in probe.last_request(MODEL).context().messages] == [
        window[0]["content"],
        "retry",
    ]
    written = history.read_bytes()
    assert written.startswith(prefix) and b"unpublished" not in written
    committed = (await resumed.get())["messages"]
    assert committed[:-2] == window
    assert [m["content"] for m in committed[-2:]] == ["retry", "recovered"]
    await probe.restart_gateway()
    recovered = await probe.resume(sid)
    assert (await recovered.get())["messages"] == committed
