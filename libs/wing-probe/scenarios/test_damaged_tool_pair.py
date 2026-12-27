"""Discarding an unreadable assistant must not expose its tool output."""

import json

import pytest

from wing_probe import Probe, ToolCall, Turn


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
