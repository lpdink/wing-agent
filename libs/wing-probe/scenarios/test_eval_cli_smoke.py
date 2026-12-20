"""Public CLI plumbing used by the evaluation runner."""

from __future__ import annotations

import asyncio
import json
import os
from pathlib import Path

import pytest

from wing_probe import Probe, ToolCall, Turn

EVAL_MODEL = "probe/eval-cli-smoke"


@pytest.mark.probe_env(models=[EVAL_MODEL])
@pytest.mark.asyncio
async def test_eval_cli_run_wait_info_and_artifacts(probe: Probe) -> None:
    wing = os.environ.get("WING_BIN")
    if not wing:
        wing = str(Path(__file__).resolve().parents[3] / "target/debug/wing")
    if not Path(wing).is_file():
        pytest.fail(f"wing binary is required for the public CLI smoke: {wing}")
    probe.register(
        EVAL_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Write", {"path": "answer.txt", "content": "good\n"}, id="write"
                )
            ]
        ),
        Turn.of(text="done"),
    )
    environment = os.environ.copy()
    environment.update(probe.env.env_vars())
    environment["WING_HOME"] = str(probe.env.wing_home)
    environment["WING_SESSIONS_PATH"] = str(probe.env.sessions_path)

    async def run_cli(*arguments: str) -> tuple[int, str, str]:
        process = await asyncio.create_subprocess_exec(
            wing,
            *arguments,
            cwd=probe.workspace,
            env=environment,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        stdout, stderr = await process.communicate()
        return process.returncode or 0, stdout.decode(), stderr.decode()

    run_code, run_stdout, run_stderr = await run_cli(
        "run",
        "--prompt",
        "write answer.txt",
        "--model",
        EVAL_MODEL,
        "--tools",
        "Write",
        "--no-notify",
        "--json",
    )
    assert run_code == 0, run_stderr
    session_id = json.loads(run_stdout)["session_id"]
    wait_code, _, wait_stderr = await run_cli(
        "wait", session_id, "--timeout", "30", "--json"
    )
    assert wait_code == 0, wait_stderr
    info_code, info_stdout, info_stderr = await run_cli("info", session_id, "--json")
    assert info_code == 0, info_stderr
    assert (probe.workspace / "answer.txt").read_text() == "good\n"
    session_dir = probe.env.sessions_path / session_id
    assert (session_dir / "history.jsonl").is_file()
    assert (session_dir / "metadata.json").is_file()
    assert isinstance(json.loads(info_stdout), dict)
    assert Path(probe.env.log_path).is_file()
