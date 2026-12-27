"""A cyclic link has no writable target. A failed Write must leave both links intact."""

import errno
import os

import pytest

from wing_probe import Probe, ToolCall, Turn

MODEL = "probe/write-symlink-cycle"


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
async def test_write_preserves_cyclic_symlinks(probe: Probe) -> None:
    a, b = probe.workspace / "a", probe.workspace / "b"
    a.symlink_to("b")
    b.symlink_to("a")
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall("Write", {"path": "a", "content": "payload"})]),
        Turn.of(text="done"),
    )
    session = await probe.session(model=MODEL, tools=["Write"])
    assert (await session.chat("write the file")).data["subtype"] == "success"
    (event,) = session.watch.events("tool_call_result")
    assert event.data["tool_success"] is False, event.data
    assert os.strerror(errno.ELOOP).lower() in event.data["tool_result"].lower()
    session.watch.assert_never("diff_content")
    assert os.readlink(a) == "b"
    assert os.readlink(b) == "a"
