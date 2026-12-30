"""Compressed cold history keeps the active window and on-demand expiry checks."""

import gzip
import json

import pytest

from wing_probe import DriverHttpError, Probe, Turn

pytestmark = [pytest.mark.asyncio, pytest.mark.timeout(120)]
MODEL = "probe/default"


async def test_gzip_active_window_restore_and_expired_lookup(probe: Probe) -> None:
    probe.register(MODEL, Turn.of(text="continued"))
    sid = "gzip-window"
    directory = probe.env.session_dir(sid)
    directory.mkdir()
    (directory / "metadata.json").write_text("{}", encoding="utf-8")
    rows = [
        dict(role="user", uuid="old", content="old body"),
        dict(
            role="event",
            uuid="result",
            parent_uuid="old",
            type="turn_result",
            subtype="interrupted",
            ts="2026-01-01T12:00:00",
        ),
        dict(
            role="user",
            uuid="summary",
            sender="compaction",
            unzip_last_uuid="result",
            content="[Compact] summary",
        ),
        dict(role="user", uuid="next", parent_uuid="summary", content="next"),
    ]
    original = gzip.compress("".join(json.dumps(row) + "\n" for row in rows).encode())
    (directory / "history.jsonl.gz").write_bytes(original)
    http = probe.driver_required.http
    session = await probe.resume(sid)
    assert [m["content"] for m in (await session.get())["messages"]] == [
        "[Compact] summary",
        "next",
    ]
    info = await session.info()
    assert info["last_turn_subtype"] == "interrupted"
    assert info["last_turn_end"] == "2026-01-01T12:00:00"
    assert [t["uuid"] for t in (await session.branches())["targets"]] == [
        "summary",
        "next",
        "current",
    ]
    for target, detail in (
        ("old", "active window"),
        ("result", "is not a message node"),
    ):
        with pytest.raises(DriverHttpError) as refused:
            await http.rewind_session(sid, target)
        assert refused.value.status == 400
        assert detail in refused.value.call.response["detail"]

    fixed = await http.fork_session(sid, "next")
    assert fixed["draft"] == "next"
    assert [
        m["content"] for m in (await http.get_session(fixed["session_id"]))["messages"]
    ] == ["[Compact] summary"]
    full = await http.fork_session(sid, "current")
    child = full["session_id"]
    assert [m["content"] for m in (await http.get_session(child))["messages"]] == [
        "[Compact] summary",
        "next",
    ]
    copied = [
        json.loads(line)
        for line in (probe.env.session_dir(child) / "history.jsonl")
        .read_text(encoding="utf-8")
        .splitlines()
    ]
    assert [r["content"] for r in copied if r.get("role") == "user"] == [
        "old body",
        "[Compact] summary",
        "next",
    ]
    assert (directory / "history.jsonl.gz").read_bytes() == original

    await probe.restart_gateway()
    restored = await probe.resume(sid)
    assert [m["content"] for m in (await restored.get())["messages"]] == [
        "[Compact] summary",
        "next",
    ]
    assert (await restored.info())["last_turn_subtype"] == "interrupted"
    assert (directory / "history.jsonl.gz").read_bytes() == original
