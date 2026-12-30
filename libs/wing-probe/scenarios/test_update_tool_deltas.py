"""Drive tool selection through the Rust CLI against the isolated gateway."""

from __future__ import annotations

import asyncio
import json
import os
import subprocess
from pathlib import Path

import pytest
from _sdk_helpers import remote_refs

from wing_probe import Probe, Session, ToolHost, Turn

pytestmark = pytest.mark.asyncio


async def _wing(probe: Probe, *args: str, success: bool = True) -> str:
    cli = Path(os.environ["WING_BIN"]).resolve(strict=True)
    result = await asyncio.to_thread(
        lambda: subprocess.run(
            [cli, *args],
            env=probe.env.env_vars(),
            cwd=probe.workspace,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=15,
        )
    )
    if success:
        assert result.returncode == 0, result
        return result.stdout
    assert result.returncode == 1 and result.stdout == "", result
    return result.stderr


async def test_update_merges_repeated_tool_flags_and_clears(probe: Probe) -> None:
    session = await probe.session(tools=["Read", "Grep", "Edit", "Bash"])
    sid = session.session_id
    receipt = await _wing(
        probe,
        "update",
        sid,
        "--tools-add",
        " Glob, Write ",
        "--tools-add=Edit",
        "--tools-remove",
        "Grep, Edit",
        "--tools-remove=Bash",
        "--json",
    )
    assert json.loads(receipt) == {
        "ok": True,
        "session_id": sid,
        "applied": [
            {"field": "tools_add", "value": "Glob,Write,Edit"},
            {"field": "tools_remove", "value": "Grep,Edit,Bash"},
        ],
    }
    assert sorted((await session.info())["tool_refs"]) == [
        "Edit",
        "Glob",
        "Read",
        "Write",
    ]
    await _wing(probe, "update", sid, "--tools", "")
    info = await session.info()
    assert info["tool_refs"] == info["tools"] == []


async def test_concurrent_cli_deltas_preserve_each_other(probe: Probe) -> None:
    session = await probe.session(tools=["Read", "Grep", "Edit"])
    sid = session.session_id
    await asyncio.gather(
        _wing(probe, "update", sid, "--tools-add=Write", "--tools-remove=Edit"),
        _wing(probe, "update", sid, "--tools-add=Glob", "--tools-remove=Grep"),
        _wing(probe, "update", sid, "--title", "concurrent", "--tools-add=Bash"),
    )
    info = await session.info()
    assert info["session_name"] == "concurrent"
    assert sorted(info["tool_refs"]) == ["Bash", "Glob", "Read", "Write"]


async def _offline_selection(probe: Probe) -> Session:
    host = ToolHost("browser", probe.env.gateway_url, started_at=probe.env.started_at)
    host.add_tool("capture", lambda: "captured")
    await host.start()
    try:
        session = await probe.session(tools=["Read"])
        await _wing(probe, "update", session.session_id, "--tools-add=browser.capture")
        assert sorted((await session.info())["tool_refs"]) == [
            "Read",
            "browser.capture",
        ]
    finally:
        await host.close()
    async with asyncio.timeout(5):
        while await remote_refs(probe, "browser"):
            await asyncio.sleep(0.02)
    return session


async def test_update_preserves_then_removes_offline_selection(probe: Probe) -> None:
    session = await _offline_selection(probe)
    sid = session.session_id
    await _wing(probe, "update", sid, "--tools-remove=Read", "--tools-add=Grep")
    info = json.loads(await _wing(probe, "info", sid, "--json"))
    assert sorted(info["tool_refs"]) == ["Grep", "browser.capture"]
    assert info["tools"] == ["Grep"]
    text = await _wing(probe, "info", sid)
    assert any(
        line.startswith("tool_refs:") and "browser.capture" in line
        for line in text.splitlines()
    ), text
    await _wing(probe, "update", sid, "--tools-remove=browser.capture")
    assert (await session.info())["tool_refs"] == ["Grep"]


async def test_adding_and_removing_selected_offline_ref_is_a_noop(probe: Probe) -> None:
    session = await _offline_selection(probe)
    probe.register(probe.env.model, Turn.of(text="ready"))
    assert (await session.chat("start")).data["subtype"] == "success"
    before = (await session.info())["tool_refs"]
    messages = probe.history(session).messages()
    await _wing(
        probe,
        "update",
        session.session_id,
        "--tools-remove=browser.capture",
        "--tools-add=browser.capture",
    )
    assert (await session.info())["tool_refs"] == before
    assert probe.history(session).messages() == messages


async def test_update_matches_bare_and_qualified_builtin_refs(probe: Probe) -> None:
    session = await probe.session(tools=["Read", "Grep"])
    await _wing(probe, "update", session.session_id, "--tools-remove=default.Read")
    assert (await session.info())["tool_refs"] == ["Grep"]


async def test_unknown_addition_rejects_the_entire_update(probe: Probe) -> None:
    probe.register(probe.env.model, Turn.of(text="ready"))
    session = await probe.session(tools=["Read"])
    assert (await session.chat("start")).data["subtype"] == "success"
    before = await session.info()
    messages = probe.history(session).messages()
    error = await _wing(
        probe,
        "update",
        session.session_id,
        "--title=discarded",
        "--tools-remove=Read",
        "--tools-add=Grep,missing.capture",
        "--json",
        success=False,
    )
    assert "missing.capture" in error, error
    info = await session.info()
    assert info["session_name"] == before["session_name"]
    assert info["tool_refs"] == info["tools"] == ["Read"]
    assert probe.history(session).messages() == messages
