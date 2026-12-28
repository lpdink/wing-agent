"""Check cancellation and successful FIFO Edit round trips through the gateway."""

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


async def _exchange(pipe: Path, data: bytes) -> bytes:
    writer = await _connect_writer(pipe)
    try:
        pending = memoryview(data)
        while pending:
            try:
                pending = pending[os.write(writer, pending) :]
            except BlockingIOError:
                await asyncio.sleep(0.01)
    finally:
        os.close(writer)

    # Wait for Edit to close its input before opening a reader that could steal it.
    while True:
        try:
            writer = os.open(pipe, os.O_WRONLY | os.O_NONBLOCK)
        except OSError as exc:
            if exc.errno == errno.ENXIO:
                break
            raise
        os.close(writer)
        await asyncio.sleep(0.01)

    reader = os.open(pipe, os.O_RDONLY | os.O_NONBLOCK)
    try:
        received = bytearray()
        while True:
            try:
                chunk = os.read(reader, 64 * 1024)
            except BlockingIOError:
                await asyncio.sleep(0.01)
                continue
            if chunk:
                received.extend(chunk)
            elif received:
                return bytes(received)
            else:
                # No writer yet. Only an empty read after data proves output EOF.
                await asyncio.sleep(0.01)
    finally:
        os.close(reader)


@pytest.mark.asyncio
@pytest.mark.probe_env(models=[MODEL])
async def test_edit_fifo_round_trip(probe: Probe) -> None:
    pipe = probe.workspace / "changes"
    os.mkfifo(pipe)
    original = pipe.stat()
    edit = ToolCall(
        "Edit", {"path": pipe.name, "old_string": "old", "new_string": "新"}, id="edit"
    )
    probe.register(MODEL, Turn.of(tool_calls=[edit]), Turn.of(text="edited"))
    session = await probe.session(model=MODEL, tools=["Edit"])
    await session.send("edit")
    # Keep the large unchanged line outside the diff window.
    prefix = b"x" * (128 * 1024) + b"\na\nb\nc\n"
    async with asyncio.timeout(15):
        received = await _exchange(pipe, prefix + b"old\r\n")
    assert received == prefix + "新\n".encode()
    assert pipe.is_fifo() and os.path.samestat(original, pipe.stat())
    turn = await session.watch.expect("turn_result", within=10)
    assert turn.data["result"] == "edited"
    (result,) = session.watch.events("tool_call_result")
    assert result.data["tool_call_id"] == "edit"
    assert result.data["tool_success"] is True
    assert result.data["tool_result"].startswith("edit: ok @ line 5\n")
    (diff,) = session.watch.events("diff_content")
    assert diff.data["tool_call_id"] == "edit"
    assert diff.data["old_text"] == "a\nb\nc\nold"
    assert diff.data["new_text"] == "a\nb\nc\n新"
    session.watch.assert_never(["interrupted", "error"])
