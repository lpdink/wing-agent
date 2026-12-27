"""A failed tool reminder must leave the live session on its saved tools."""

import json

import pytest

from wing_probe import DriverHttp, DriverHttpError, Probe, ToolCall, Turn

MODEL = "probe/tool-switch-failure"
REMINDER = "[System Reminder] Your available tools have changed."


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
async def test_failed_tool_reminder_preserves_permissions_until_retry(
    probe: Probe,
) -> None:
    (probe.workspace / "sample.txt").write_text("sample contents", encoding="utf-8")
    probe.register(
        MODEL,
        Turn.of(text="ready"),
        Turn.of(
            tool_calls=[
                ToolCall("Read", {"path": "sample.txt"}),
                ToolCall("Glob", {"pattern": "*.txt"}),
            ]
        ),
        Turn.of(text="checked"),
        Turn.of(tool_calls=[ToolCall("Glob", {"pattern": "*.txt"})]),
        Turn.of(text="found"),
    )
    session = await probe.session(model=MODEL, tools=["Read"])
    await session.chat("start")
    await session.watch.expect("done")
    before = await session.get()
    metadata = session.session_dir / "metadata.json"
    history_path = session.session_dir / "history.jsonl"
    saved = history_path.rename(history_path.with_suffix(".saved"))
    history_path.mkdir()
    try:
        # Reusing the Python gateway connection after this 500 can make session.get() raise httpx.ReadError.
        http = DriverHttp(probe.env.gateway_url)
        async with http:
            with pytest.raises(DriverHttpError) as failure:
                await http.set_session_tools(session.session_id, ["Glob"])
            assert failure.value.status == 500, failure.value.call.render()
    finally:
        history_path.rmdir()
        saved.rename(history_path)

    state = await session.get()
    assert state["agent"]["tools"] == ["Read"]
    assert state["messages"] == before["messages"]
    assert json.loads(metadata.read_bytes())["tools"] == ["Read"]

    await session.chat("check both tools")
    await session.watch.expect("done")
    checked = probe.context(MODEL, 1)
    assert checked.tool_names == ["Read"]
    assert checked.texts("user") == ["start", "check both tools"]
    read, glob = probe.context(MODEL, 2).texts("tool")
    assert "unknown tool: Glob" in glob
    assert "sample contents" in read

    assert await session.set_tools(["Glob"]) == {"ok": True}
    assert (await session.get())["agent"]["tools"] == ["Glob"]
    assert json.loads(metadata.read_bytes())["tools"] == ["Glob"]
    (reminder,) = [
        m["content"]
        for m in session.history.messages()
        if REMINDER in (m.get("content") or "")
    ]
    assert "Removed: Read" in reminder
    assert "Added: Glob" in reminder

    await session.chat("find the sample")
    retried = probe.context(MODEL, 3)
    assert retried.tool_names == ["Read"]
    assert retried.texts("user") == [
        "start",
        "check both tools",
        reminder,
        "find the sample",
    ]
    result = probe.context(MODEL, 4)
    result.assert_tool_pairing()
    assert result.texts("tool")[-1] == "sample.txt"
