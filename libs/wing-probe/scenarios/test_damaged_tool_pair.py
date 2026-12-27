"""Discarding an unreadable assistant must not expose its tool output."""

import json

import pytest

from wing_probe import Driver, Probe, ToolCall, Turn


@pytest.mark.asyncio
@pytest.mark.parametrize("fork", [False, True], ids=["resume", "fork"])
async def test_damaged_tool_pair(probe: Probe, fork: bool) -> None:
    model = "probe/default"
    probe.register(
        model,
        Turn.of(tool_calls=[ToolCall("Read", {"path": "note.md"}, id="lookup")]),
        Turn.of(text="found"),
        Turn.of(text="continued"),
    )
    (probe.workspace / "note.md").write_text("unique old result", encoding="utf-8")
    seed = await probe.session(model=model, tools=["Read"], yolo=True)
    await seed.chat("look up note")
    await seed.watch.expect("done")
    original = probe.context(model, 1)
    original.assert_tool_pairing()
    assert "unique old result" in original.messages[-1].content

    source = "damaged-pair"
    directory = probe.env.session_dir(source)
    directory.mkdir()
    (directory / "metadata.json").write_bytes(
        (seed.session_dir / "metadata.json").read_bytes()
    )
    rows = seed.history.records
    call = next(row for row in rows if row["role"] == "assistant")
    assert call["content_blocks"][0]["id"] == "lookup"
    call["usage"] = {"model": []}
    log = directory / "history.jsonl"
    damaged = "".join(json.dumps(row) + "\n" for row in rows).encode()
    log.write_bytes(damaged)

    resumed = await seed.driver.resume(source)
    session = await resumed.fork("current") if fork else resumed
    replay = (await session.watch.expect("sync_session")).data["messages"]
    await session.chat("continue")
    await session.watch.expect("done")
    request = probe.context(model, 2)
    request.assert_tool_pairing()
    assert request.role_sequence() == ["assistant", "user"]
    assert request.messages[0].content == "found"
    assert [(m["role"], m["content"]) for m in replay] == [("assistant", "found")]
    assert log.read_bytes().startswith(damaged)
    if fork:
        assert log.read_bytes() == damaged
        assert not any(row["role"] == "tool" for row in session.history.records)


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "via_event", [False, True], ids=["after-result", "after-event"]
)
async def test_late_readable_assistant(probe: Probe, via_event: bool) -> None:
    model = "probe/default"
    probe.register(model, Turn.of(text="continued"))
    source = "late-assistant"
    directory = probe.env.session_dir(source)
    directory.mkdir()
    (directory / "metadata.json").write_text(
        json.dumps({"session_name": source}), encoding="utf-8"
    )
    user = {"role": "user", "uuid": "u", "content": "question"}
    good = {
        "role": "assistant",
        "uuid": "a",
        "parent_uuid": "u",
        "content_blocks": [
            {
                "type": "tool_use",
                "name": "Read",
                "id": "lookup",
                "input": {"path": "note.md"},
            }
        ],
    }
    bad = dict(good, usage={"model": []})
    event = {"role": "event", "uuid": "e", "parent_uuid": "a", "type": "done"}
    tool = {
        "role": "tool",
        "uuid": "t",
        "parent_uuid": "e" if via_event else "a",
        "tool_call_id": "lookup",
        "content": "confirmed result",
    }
    final = {
        "role": "assistant",
        "uuid": "f",
        "parent_uuid": "t",
        "content_blocks": [{"type": "text", "text": "found"}],
    }
    rows = (
        [user, bad, event, good, tool, final]
        if via_event
        else [user, bad, tool, final, good]
    )
    log = directory / "history.jsonl"
    original = "".join(json.dumps(row) + "\n" for row in rows).encode()
    log.write_bytes(original)

    driver = probe.driver_required
    # 输入故意重复 UUID。独立订阅读取恢复态，子会话照常检查落盘不变量。
    observer = await Driver.connect(probe.env)
    try:
        resumed = await observer.resume(source)
        restored = (await resumed.watch.expect("sync_session")).data["messages"]
    finally:
        await observer.close()
    fork = await driver.http.fork_session(source, "current")
    child = await driver.attach(fork["session_id"])
    replay = (await child.watch.expect("sync_session")).data["messages"]
    await child.chat("continue")
    await child.watch.expect("done")
    request = probe.context(model, 0)
    request.assert_tool_pairing()
    assert request.role_sequence() == ["user", "assistant", "tool", "assistant", "user"]
    assert request.messages[2].content == "confirmed result"
    assert request.messages[3].content == "found"
    assert [m["role"] for m in replay] == request.role_sequence()[:-1]
    assert [m["uuid"] for m in restored] == ["u", "a", "t", "f"]
    assert restored[2]["content"] == replay[2]["content"] == "confirmed result"
    assert probe.history(source).duplicate_uuids.keys() == {"a"}
    assert log.read_bytes() == original
