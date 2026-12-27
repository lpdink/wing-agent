"""Cold reads and tool changes after a torn history write."""

from __future__ import annotations

import json

import pytest
from _session_helpers import evict

from wing_probe import Probe, Turn, Usage

MODEL = "probe/history-write-recovery"
pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]


@pytest.mark.parametrize("interrupted", ["append", "binding"])
async def test_tool_change_after_interrupted_history_write(
    probe: Probe, interrupted: str
) -> None:
    probe.register(MODEL, Turn.of(text="first answer"), Turn.of(text="after recovery"))
    session = await probe.session(model=MODEL, tools=["Read"])
    await session.chat("original request")
    sid = session.session_id
    directory = session.session_dir
    await evict(probe, sid)
    await probe.env.kill_gateway()

    path = directory / "history.jsonl"
    prefix = path.read_bytes()
    committed_ids = [m["uuid"] for m in probe.history(session).messages()]
    assert len(committed_ids) == 2 and all(committed_ids)
    metadata = json.loads((directory / "metadata.json").read_bytes())
    usage = metadata["usage"]
    assert usage["turns"] == 1
    # Only Go consumes these witnesses (TestColdBindingRollsBackTornHistory).
    # Python skips the torn line: incomplete JSON for append, split UTF-8 for binding.
    intent = json.dumps({"previous_size": len(prefix)})
    if interrupted == "binding":
        (directory / ".wing-binding-intent").write_text(intent)
        (directory / ".wing-binding-metadata").write_text(
            json.dumps({**metadata, "tools": ["Bash"]})
        )
        torn = b'{"role":"user","sender":"system","content":"Added: Bash \xe2\x80'
    else:
        (directory / ".wing-history-append").write_text(intent)
        torn = b'{"role":"user","content":"abandoned'
    path.write_bytes(prefix + torn)
    await probe.restart_gateway()
    (row,) = (await probe.driver_required.http.list_sessions())["sessions"]
    assert row["id"] == sid and row["name"] == "original request"
    resumed = await probe.resume(sid)
    sync = await resumed.watch.expect("sync_session", within=10)
    assert [m["uuid"] for m in sync.data["messages"]] == committed_ids
    assert [m["content"] for m in sync.data["messages"]] == [
        "original request",
        "first answer",
    ]
    assert (await resumed.get())["agent"]["tools"] == ["Read"]
    assert (await resumed.info())["usage"] == usage
    assert (await resumed.set_tools(["Read", "Write"]))["ok"]
    written = path.read_bytes()
    assert written.startswith(prefix) and written.endswith(b"\n")
    saved = json.loads(written[len(prefix) :].splitlines()[-1])
    assert saved["parent_uuid"] == json.loads(prefix.splitlines()[-1])["uuid"]

    await probe.restart_gateway()
    recovered = await probe.resume(sid)
    state = await recovered.get()
    assert state["agent"]["tools"] == ["Read", "Write"]
    first, second, reminder = state["messages"]
    assert [first["uuid"], second["uuid"]] == [m["uuid"] for m in sync.data["messages"]]
    assert reminder["uuid"] == saved["uuid"]
    assert reminder["content"] == saved["content"]
    assert "Added: Write (namespace: default)" in reminder["content"]
    assert (await recovered.chat("continue")).data["result"] == "after recovery"
    context = probe.context(MODEL, 1)
    assert context.tool_names == ["Read", "Write"]
    assert [m.content for m in context.messages] == [
        "original request",
        "first answer",
        reminder["content"],
        "continue",
    ]
    assert (await recovered.info())["usage"]["turns"] == 2


async def test_cold_metadata_repair_recovers_overrides_and_usage(probe: Probe) -> None:
    probe.register(
        MODEL,
        Turn.of(text="back online", usage=Usage(prompt_tokens=23, completion_tokens=4)),
    )
    sid = "repaired-snapshot"
    directory = probe.env.session_dir(sid)
    directory.mkdir(parents=True)
    history = directory / "history.jsonl"
    # Import a Python log with a non-finite diagnostic field and no final delimiter.
    original = (
        b'{"uuid":"first","role":"user","content":"history title","diagnostic":NaN}'
    )
    history.write_bytes(original)
    metadata = directory / "metadata.json"
    broken = {
        "session_name": "snapshot title",
        "model_id": MODEL,
        "tools": ["Read"],
        "max_turns": 1.5,
    }
    metadata.write_text(json.dumps(broken))
    (fallback,) = (await probe.driver_required.http.list_sessions())["sessions"]
    assert fallback["id"] == sid and fallback["name"] == "history title"
    assert json.loads(metadata.read_bytes()) == broken

    await probe.env.kill_gateway()
    repaired = {
        **broken,
        "max_turns": 3.0,
        "yolo": "yes",
        "tags": ["keep"],
        "tag_meta": {"keep": {"added_at": "2026-01-01T00:00:00"}, "bad": 7},
        "usage": {"turns": "2", "llm_calls": 2.0, "prompt_tokens": "1_024"},
    }
    metadata.write_text(json.dumps(repaired))
    await probe.restart_gateway()
    (row,) = (await probe.driver_required.http.list_sessions())["sessions"]
    assert row["name"] == "snapshot title" and row["tags"] == ["keep"]
    assert row["tag_meta"]["keep"]["added_at"] == "2026-01-01T00:00:00"
    session = await probe.resume(sid)
    info = await session.info()
    assert info["yolo"] is True
    assert info["usage"]["prompt_tokens"] == 1024
    assert (await session.chat("continue")).data["result"] == "back online"
    context = probe.context(MODEL, 0)
    assert context.tool_names == ["Read"]
    assert [m.content for m in context.messages] == ["history title", "continue"]
    assert history.read_bytes().startswith(original + b"\n")
    await evict(probe, sid)
    saved = json.loads(metadata.read_bytes())
    assert saved["usage"]["turns"] == 3 and saved["usage"]["llm_calls"] == 3
    assert saved["usage"]["prompt_tokens"] == 1047
    assert saved["max_turns"] == 3 and saved["tools"] == ["Read"]
