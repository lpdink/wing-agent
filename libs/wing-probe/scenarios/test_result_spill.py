"""Read 返回超限时的截断回执与溢写文件契约。"""

from __future__ import annotations

import re
import stat
from pathlib import Path
from typing import Any

import pytest

from wing_probe import Probe, Session, ToolCall, Turn


READ_SPILL_MODEL = "probe/result-spill"
TRUNCATE_MAX = 100_000
KEEP_CHARS = 200
MARKER_RE = re.compile(
    r"\.\.\. \[truncated, original length: (?P<length>\d+) chars, "
    r"(?P<note>[^\]]+)\]"
)


def _result(session: Session) -> str:
    messages = [
        message
        for message in session.history.messages()
        if message["role"] == "tool" and message["tool_call_id"] == "read_spill"
    ]
    assert len(messages) == 1, messages
    message = messages[0]
    assert message["tool_success"] is True, message
    return str(message["content"])


@pytest.mark.probe_env(models=[READ_SPILL_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_read_result_spill_preserves_bytes_and_receipt(probe: Probe) -> None:
    pseudo_marker = "... [truncated, original length: fake chars, fake]"
    rows = ["测🙂" * 350 for _ in range(299)]
    rows.append("测🙂" * 300 + " " + pseudo_marker)
    payload = "\n".join(rows)
    path = probe.workspace / "long-read.txt"
    path.write_text(payload, encoding="utf-8")

    probe.register(
        READ_SPILL_MODEL,
        Turn.of(
            tool_calls=[ToolCall("Read", {"path": "long-read.txt"}, id="read_spill")]
        ),
        Turn.of(text="read complete"),
    )
    session = await probe.session(model=READ_SPILL_MODEL, tools=["Read"])
    http: Any = probe.driver_required.http
    current = await http.request("GET", "/api/settings/get")
    document = current["values"]
    document["tool_result_truncate"] = {
        "max_length": TRUNCATE_MAX,
        "keep_chars": KEEP_CHARS,
    }
    receipt = await http.request(
        "POST",
        "/api/settings/set",
        body={"base": current["fingerprint"], "document": document},
    )
    assert receipt["ok"] is True, receipt
    assert receipt["restart_required"] == [], receipt
    response = await session.chat("read the long file")

    assert response.data["subtype"] == "success", response.data
    truncated = _result(session)
    match = MARKER_RE.search(truncated)
    assert match is not None, truncated
    assert int(match.group("length")) > TRUNCATE_MAX
    assert truncated.count(f"original length: {match.group('length')} chars") == 1, (
        truncated
    )
    assert pseudo_marker in truncated

    saved = re.fullmatch(
        r"full result saved to: (?P<path>.+)\. Use Read tool to view it\.\]",
        match.group("note") + "]",
    )
    assert saved is not None, match.group("note")
    saved_path = Path(saved.group("path"))
    assert saved_path.exists()
    assert stat.S_IMODE(saved_path.stat().st_mode) == 0o600
    stored = saved_path.read_text(encoding="utf-8")
    header, stored_body = stored.split("\n", 1)
    assert header.startswith("[file: ")
    assert "[... " not in stored
    assert stored_body == payload
    assert int(match.group("length")) == len(stored)
    assert truncated.startswith(stored[:KEEP_CHARS])
    assert truncated.endswith(stored[-KEEP_CHARS:])
