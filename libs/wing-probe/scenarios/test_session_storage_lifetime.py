"""File and memory storage after an upload conflict and gateway restart."""

from __future__ import annotations

from pathlib import Path

import pytest

from wing_probe import DriverHttpError, Probe, Turn

MODEL = "probe/storage-lifetime"


@pytest.mark.asyncio
@pytest.mark.probe_env(models=[MODEL])
async def test_conflicting_upload_preserves_session_files_and_binding(
    probe: Probe,
) -> None:
    probe.register(
        MODEL,
        Turn.of(text="volatile"),
        Turn.of(text="durable"),
        Turn.of(text="restored"),
    )
    # At 128 UTF-8 bytes a collision suffix no longer fits.
    name = "稿" * 41 + "1.txt"

    async def upload(sid: str, content: bytes) -> dict:
        response = await probe.driver_required.http.request(
            "POST",
            "/api/session/files",
            params={"session_id": sid, "name": name},
            content=content,
        )
        return response["file"]

    memory = await probe.session(model=MODEL, backend="memory", tools=["Read"])
    file = await probe.session(model=MODEL, backend="file", tools=["Read"])
    for session, data in ((memory, b"volatile"), (file, b"durable")):
        sid = session.session_id
        await session.chat(f"save {data.decode()}")
        await session.set_tools(["Read", "Write"])
        original = await upload(sid, data)
        assert original["name"] == name
        with pytest.raises(DriverHttpError) as conflict:
            await upload(sid, b"replacement")
        assert conflict.value.status == 400
        assert "too long to disambiguate" in conflict.value.call.response["detail"]
        assert await upload(sid, data) == original
        state = await session.get()
        assert state["agent"]["tools"] == ["Read", "Write"]
        assert "Added: Write" in state["messages"][-1]["content"]
        if session is memory:
            assert original["path"] is None and not session.session_dir.exists()
        else:
            assert Path(original["path"]).read_bytes() == data

    await probe.restart_gateway()
    with pytest.raises(DriverHttpError) as missing:
        await upload(memory.session_id, b"volatile")
    assert missing.value.status == 404
    assert not memory.session_dir.exists()
    retained = await upload(file.session_id, b"durable")
    assert Path(retained["path"]).read_bytes() == b"durable"
    restored = await probe.resume(file.session_id)
    assert (await restored.chat("continue")).data["result"] == "restored"
    context = probe.context(MODEL, 2)
    assert context.tool_names == ["Read", "Write"]
    assert [m.content for m in context.messages[:2]] == ["save durable", "durable"]
    assert sum("Added: Write" in (m.content or "") for m in context.messages) == 1
