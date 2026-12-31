"""Bash 并发排空双流，按命令共享字符预算，完整输出按流落盘。"""

from __future__ import annotations

import re
import time
from pathlib import Path

import pytest

from wing_probe import Probe, Session, ToolCall, Turn

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
BASH_MODEL = "probe/bash-large-output"

OUTPUT_CHARS = 512 * 1024
DEADLINE_SECONDS = 5.0

MARKER_RE = re.compile(
    r"\.\.\. \[truncated, original length: (?P<length>\d+) chars, "
    r"full result saved to: (?P<path>\S+?\.txt)\. Use Read tool to view it\.\]"
)


def _tool_texts(session: Session) -> list[str]:
    """本会话落盘链上的 tool 消息正文。"""
    return [
        record["content"] or ""
        for record in session.history.messages()
        if record["role"] == "tool"
    ]


@pytest.mark.probe_env(models=[BASH_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_bash_512k_output_returns_fast_with_marker_and_spill_file(
    probe: Probe,
) -> None:
    """512 KiB 输出应在超时前收尾，保留两端，临时文件与原文一致。"""
    payload = "a" * OUTPUT_CHARS
    big_path: Path = probe.workspace / "big.txt"
    big_path.write_text(payload, encoding="utf-8")

    probe.register(
        BASH_MODEL,
        Turn.of(
            tool_calls=[ToolCall("Bash", {"command": f"cat {big_path}"}, id="big_out")]
        ),
        Turn.of(text="done"),
    )
    session = await probe.session(model=BASH_MODEL, yolo=True)
    tmp_dir = probe.env.wing_home / "core" / "tmp"

    started = time.monotonic()
    result = await session.chat("cat the big file", within=DEADLINE_SECONDS + 10)
    elapsed = time.monotonic() - started

    assert result.data["subtype"] == "success", result.data
    assert elapsed < DEADLINE_SECONDS, (
        f"{elapsed:.1f}s 才拿到 turn_result —— 管道又写满了，"
        f"这一轮死等的是 Bash 自己的 timeout"
    )

    content = _tool_texts(session)[-1]
    assert content.splitlines()[1] == content.splitlines()[-1] == "a" * 12_000
    match = MARKER_RE.search(content)
    assert match is not None, content
    assert int(match.group("length")) == OUTPUT_CHARS, match.group("length")
    assert content.startswith("[exit code: 0 | "), content

    saved = Path(match.group("path"))
    assert saved.parent == tmp_dir, saved
    assert saved.exists(), saved
    assert saved.read_text(encoding="utf-8") == payload


@pytest.mark.probe_env(models=[BASH_MODEL])
@pytest.mark.asyncio
async def test_command_budget_preserves_diagnostics_and_read_window(
    probe: Probe,
) -> None:
    stdout = "甲" * 15_000
    stderr = "乙" * 16_000
    (probe.workspace / "out").write_text(stdout)
    (probe.workspace / "err").write_text(stderr)
    (probe.workspace / "source").write_text(stdout + stderr)
    probe.register(
        BASH_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Bash", {"command": "cat out; cat err >&2; exit 7"}, id="both"
                ),
                ToolCall("Read", {"path": "source"}, id="read"),
            ]
        ),
        Turn.of(text="checked"),
    )
    session = await probe.session(model=BASH_MODEL, tools=["Bash", "Read"], yolo=True)
    await session.chat("inspect both streams and the file")
    command, read = probe.last_request(BASH_MODEL).context().texts("tool")
    assert command.startswith("[exit code: 7 |")
    assert "\n[stderr] " in command
    assert command.count("甲") == command.count("乙") == 12_000
    paths = [Path(m["path"]) for m in MARKER_RE.finditer(command)]
    assert [p.read_text() for p in paths] == [stdout, stderr]
    assert read.endswith(stdout + stderr)
    assert _tool_texts(session) == [command, read]
