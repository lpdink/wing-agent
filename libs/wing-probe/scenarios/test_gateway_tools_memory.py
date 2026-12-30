"""Memory tool execution through a live gateway and a scripted provider."""

from __future__ import annotations

import asyncio
import sqlite3
from contextlib import closing

import pytest

from wing_probe import Probe, ToolCall, Turn

MODEL = "probe/tools-memory-batch"
WRITE_HINT = (
    "The memory write may have committed. Check by ID or search before retrying."
)
INTERRUPTED = "Tool call interrupted by user."


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
async def test_frozen_tool_origin_keeps_current_permissions(probe: Probe) -> None:
    new_workspace = probe.workspace / "new"
    new_workspace.mkdir()
    bash = ToolCall(
        "Bash", {"command": 'printf "%s\\n%s" "$WING_WORKSPACE" "$PWD"'}, id="cwd"
    )
    probe.register(
        MODEL,
        Turn.of(
            text="starting",
            tool_calls=[
                bash,
                ToolCall(
                    "MemoryWrite",
                    {"action": "create", "summary": "forbidden", "content": "note"},
                    id="removed",
                ),
            ],
        ),
        Turn.of(text="checked"),
    )
    session = await probe.session(model=MODEL, tools=["Bash", "MemoryWrite"], yolo=True)
    http = probe.driver_required.http
    with probe.provider.hold_first_content(MODEL) as reached:
        await session.send("check frozen attributes and live permissions")
        await asyncio.wait_for(reached.wait(), timeout=10)
        await session.set_tools(["Bash"])
        await http.request(
            "POST",
            "/api/session/update",
            body={"session_id": session.session_id, "workspace": str(new_workspace)},
        )
    assert (await session.watch.expect("turn_result")).data["result"] == "checked"
    (cwd,) = session.watch.events("tool_call_result", where={"tool_call_id": "cwd"})
    assert cwd.data["tool_success"] is True
    assert cwd.data["tool_result"].splitlines()[1:] == [str(probe.workspace)] * 2
    (removed,) = session.watch.events(
        "tool_call_result", where={"tool_call_id": "removed"}
    )
    assert removed.data["tool_success"] is False
    assert "Tool is not selected: MemoryWrite" in removed.data["tool_result"]
    assert await http.request("POST", "/api/memory/list", body={}) == {"items": []}


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
async def test_interrupted_memory_write_warns_only_for_the_inflight_write(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    await http.request(
        "POST", "/api/memory", body={"summary": "seed", "content": "initialized"}
    )
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[
                ToolCall(
                    "MemoryWrite",
                    {"action": "create", "summary": "blocked", "content": "waiting"},
                    id="blocked",
                ),
                ToolCall("MemoryWrite", {"action": "create"}, id="invalid"),
                ToolCall("Bash", {"command": "sleep 0.2"}, id="ready"),
            ]
        ),
    )
    session = await probe.session(model=MODEL, tools=["MemoryWrite", "Bash"], yolo=True)
    path = probe.env.wing_home / "core/memory/memory.db"
    with closing(sqlite3.connect(f"{path.as_uri()}?mode=rw", uri=True)) as writer:
        writer.execute("BEGIN IMMEDIATE")
        try:
            await session.send("start writing under reader control")
            bad = await session.watch.expect(
                "tool_call_result", where={"tool_call_id": "invalid"}
            )
            assert bad.data["tool_success"] is False
            assert WRITE_HINT not in bad.data["tool_result"]
            await session.watch.expect(
                "tool_call_result", where={"tool_call_id": "ready"}
            )
            assert not session.watch.events(
                "tool_call_result", where={"tool_call_id": "blocked"}
            )
            await session.interrupt()
        finally:
            writer.rollback()

    await session.watch.expect("interrupted", within=15)
    (warning,) = session.watch.events("notice", where={"message": WRITE_HINT})
    assert warning.data["level"] == "warning"
    (result,) = session.watch.events(
        "tool_call_result", where={"tool_call_id": "blocked"}
    )
    assert result.data["tool_success"] is False
    assert result.data["tool_result"] == f"{WRITE_HINT}\n{INTERRUPTED}"
    assert (
        isinstance(result.data["duration_ms"], int) and result.data["duration_ms"] >= 0
    )
    (turn,) = session.watch.events("tool_result_turn", where={"tool_use_id": "blocked"})
    assert turn.data["is_error"] is True and turn.data["interrupted"] is True
    assert turn.data["content"] == result.data["tool_result"]
    assert warning.index < result.index < turn.index
    (stored,) = [
        item
        for item in session.history.messages()
        if item.get("tool_call_id") == "blocked"
    ]
    assert (
        stored["content"] == result.data["tool_result"]
        and stored["tool_success"] is False
    )
