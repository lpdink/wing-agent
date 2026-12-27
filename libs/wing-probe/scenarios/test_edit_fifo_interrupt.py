"""A pending FIFO Edit must leave the gateway responsive to interrupts."""

import asyncio
import errno
import os
from pathlib import Path

import pytest

from wing_probe import Probe, ToolCall, Turn

MODEL = "probe/edit-fifo-interrupt"


async def _connect_writer(pipe: Path) -> int:
    async with asyncio.timeout(10):
        while True:
            try:
                return os.open(pipe, os.O_WRONLY | os.O_NONBLOCK)
            except OSError as exc:
                if exc.errno != errno.ENXIO:
                    raise
                await asyncio.sleep(0.01)


@pytest.mark.asyncio
@pytest.mark.probe_env(models=[MODEL])
async def test_interrupt_edit_waiting_for_fifo_input(probe: Probe) -> None:
    pipe = probe.workspace / "changes"
    os.mkfifo(pipe)
    edit = ToolCall(
        "Edit", {"path": pipe.name, "old_string": "old", "new_string": "new"}, id="edit"
    )
    probe.register(MODEL, Turn.of(tool_calls=[edit]), Turn.of(text="resumed"))
    session = await probe.session(model=MODEL, tools=["Edit"])
    http = probe.driver_required.http
    await session.send("edit")
    # Opening the writer proves Edit is reading, even if the WS stream is stalled.
    writer = await _connect_writer(pipe)
    try:
        async with asyncio.timeout(3):
            assert (await http.request("GET", "/api/health"))["status"] == "ok"
        started = await session.watch.expect("tool_call", within=3)
        assert started.data["tool_call_id"] == "edit"
        async with asyncio.timeout(5):
            assert (await session.interrupt())["ok"] is True
            await session.watch.expect("interrupted", within=5)
        with pytest.raises(BrokenPipeError):
            os.write(writer, b"late input")
    finally:
        os.close(writer)

    # Give a stray writer a consumer while the session completes another turn.
    reader = os.open(pipe, os.O_RDONLY | os.O_NONBLOCK)
    try:
        assert (await session.chat("continue", within=10)).data["result"] == "resumed"
        assert os.read(reader, 1) == b""
    finally:
        os.close(reader)
    session.watch.assert_ordered(
        ["tool_call", "tool_call_result", "interrupted"], since=0
    )
    (result,) = session.watch.events("tool_call_result")
    assert result.data["tool_call_id"] == "edit"
    assert result.data["tool_success"] is False
    assert result.data["tool_result"] == "Tool call interrupted by user."
    session.watch.assert_never(["diff_content", "error"])
    assert pipe.is_fifo()
