"""Real-gateway crash barriers for durable tool execution facts."""

from __future__ import annotations

import asyncio
import shlex
import time
from pathlib import Path

import pytest

from wing_probe import Probe, ToolCall, Turn
from wing_probe.history import tool_execution_states

MODEL = "probe/tool-execution-recovery"
CALL_ID = "recovery-call"


async def _wait_for_marker(marker_dir: Path, *, within: float = 15.0) -> None:
    deadline = time.monotonic() + within
    marker = marker_dir / "entered"
    while time.monotonic() < deadline:
        if marker.exists():
            return
        await asyncio.sleep(0.02)
    raise AssertionError(f"barrier did not open: {marker}")


@pytest.mark.probe_env(models=[MODEL], tools=["Bash"])
@pytest.mark.parametrize(
    ("barrier", "expected_state"),
    [
        ("before_started", "not_started"),
        ("after_started_fsync", "started_unknown"),
        ("after_tool_messages_fsync", "returned_uncommitted"),
        ("after_finished_fsync", "committed"),
    ],
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_tool_execution_recovery_barriers(
    probe: Probe, barrier: str, expected_state: str
) -> None:
    """SIGKILL at each durable boundary leaves one explainable state."""
    marker_dir = probe.env.root / "tool-execution-barrier"
    marker_dir.mkdir(parents=True, exist_ok=True)
    count_file = probe.workspace / "side-effect-count"
    command = f"printf x >> {shlex.quote(str(count_file))}"
    probe.env._env_overrides.update(
        {
            "WING_TOOL_EXECUTION_BARRIER": barrier,
            "WING_TOOL_EXECUTION_BARRIER_DIR": str(marker_dir),
        }
    )
    await probe.restart_gateway()
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall("Bash", {"command": command}, id=CALL_ID)]),
        Turn.of(text="finished"),
    )
    session = await probe.session(model=MODEL, tools=["Bash"], yolo=True)
    pending = asyncio.create_task(session.chat("run the tool", within=60))
    await _wait_for_marker(marker_dir)
    await probe.restart_gateway()
    pending.cancel()
    with pytest.raises(BaseException):
        await pending

    probe.env._env_overrides.pop("WING_TOOL_EXECUTION_BARRIER")
    probe.env._env_overrides.pop("WING_TOOL_EXECUTION_BARRIER_DIR")
    await probe.restart_gateway()
    resumed = await probe.resume(session.session_id)
    states = tool_execution_states(resumed.history.records, [CALL_ID])
    assert states == {CALL_ID: expected_state}
    assert len(
        [record for record in resumed.history.records if record.get("role") == "tool"]
    ) == (0 if barrier in {"before_started", "after_started_fsync"} else 1)
    count = count_file.read_text(encoding="utf-8") if count_file.exists() else ""
    assert len(count) == (
        0 if barrier in {"before_started", "after_started_fsync"} else 1
    )


@pytest.mark.probe_env(models=[MODEL], tools=["Bash"])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_tool_execution_normal_success_commits_once(probe: Probe) -> None:
    """The normal path still has one tool message and one lifecycle pair."""
    count_file = probe.workspace / "normal-side-effect-count"
    command = f"printf x >> {shlex.quote(str(count_file))}"
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall("Bash", {"command": command}, id=CALL_ID)]),
        Turn.of(text="finished"),
    )
    session = await probe.session(model=MODEL, tools=["Bash"], yolo=True)
    result = await session.chat("run the tool")

    assert result.data["subtype"] == "success"
    session.watch.assert_never("tool_execution_started")
    session.watch.assert_never("tool_execution_finished")
    assert count_file.read_text(encoding="utf-8") == "x"
    states = tool_execution_states(session.history.records, [CALL_ID])
    assert states == {CALL_ID: "committed"}
    assert (
        len(
            [
                record
                for record in session.history.records
                if record.get("role") == "tool"
            ]
        )
        == 1
    )
