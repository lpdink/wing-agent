"""Search visibility across trace checkpoints and damaged history boundaries."""

from __future__ import annotations

import asyncio
import gzip
import json
import signal
import sqlite3
from contextlib import closing
from pathlib import Path

import pytest
from test_memory_trace import (
    MEMORY,
    MEMORY_DB,
    _config,
    _get,
    _list,
    _restart,
    _search,
    _wait_query,
)

from wing_probe import DriverHttpError, Probe
from wing_probe.env import DEFAULT_SHUTDOWN_WAIT

pytestmark = pytest.mark.asyncio


def _replace(path: Path, data: bytes) -> None:
    replacement = path.with_suffix(".replacement")
    replacement.write_bytes(data)
    replacement.replace(path)


async def test_pending_trace_checks_unsaved_suffix_before_resuming(
    probe: Probe,
) -> None:
    prior = b'{"role":"user","uuid":"shared","content":"--anchor"}\n'
    healthy = probe.env.session_dir("healthy")
    healthy.mkdir()
    (healthy / "history.jsonl").write_bytes(prior)
    path = probe.env.session_dir("split-source") / "history.jsonl"
    path.parent.mkdir()
    # Verifying the pending record and replaying the committed prefix span two reads.
    prefix = b" " * 150_000 + prior
    path.write_bytes(prefix)
    await _restart(probe, _config(probe), enabled=True)
    anchors = (await _wait_query(probe, "--anchor", warnings=False))["items"]
    assert {item["session_id"] for item in anchors} == {"healthy", "split-source"}

    # Keep the tail too long to share the last line's 8192-character segment.
    tail_text = "--tail-fact " + "verified " * 50
    body = ("--chunk" + " " * 7900 + "\n") * 32 + tail_text
    row = json.dumps({"role": "user", "uuid": "split", "content": body})
    original = prefix + row.encode() + b"\n"
    with closing(
        sqlite3.connect(probe.env.wing_home / MEMORY_DB, autocommit=True)
    ) as db:
        db.execute("""CREATE TRIGGER reject_tail BEFORE INSERT ON memory_documents
                   WHEN NEW.message_uuid='split' AND NEW.segment=33
                   BEGIN SELECT RAISE(ABORT, 'injected'); END""")
        _replace(path, original)
        await _wait_query(probe, "--chunk", warnings="来源暂时不可用")
        partial = (await _list(probe, message_uuid="split", limit=100))["items"]
        assert len(partial) == 32
        assert not (await _search(probe, "--tail-fact"))["items"]
        _replace(path, original.replace(b"--tail-fact", b"--tail-fake"))
        await _wait_query(
            probe,
            "--chunk",
            warnings="已暂停 1 个历史来源（split-source）",
            visible=False,
        )
        remaining = (await _search(probe, "--anchor", limit=100))["items"]
        assert remaining == [
            item for item in anchors if item["session_id"] != "split-source"
        ]
        assert not (await _search(probe, "--tail-fake"))["items"]

        # Keep the fault in place through shutdown so only the next process can replay.
        process = probe.env.process
        assert process is not None
        try:
            await probe.driver_required.http.request("POST", "/api/shutdown", body={})
            code = await asyncio.to_thread(process.wait, timeout=DEFAULT_SHUTDOWN_WAIT)
            assert code in (0, -signal.SIGTERM)
        finally:
            # Reap a stalled gateway or clear the exited process before repairing the index.
            await probe.env.kill_gateway()
        db.execute("DROP TRIGGER reject_tail")
    _replace(path, original)
    # Restart with a backlog larger than the discovery page and reader pool.
    for i in range(15):
        root = probe.env.session_dir(f"new-{i}")
        root.mkdir()
        (root / "history.jsonl").write_bytes(
            (b"\n" * 31 if i < 5 else b"") + prior.replace(b"--anchor", b"--backlog")
        )
    await probe.restart_gateway()
    (tail,) = (await _wait_query(probe, "--tail-fact", warnings=False))["items"]
    detail = await _get(probe, tail["id"])
    assert (detail["segment"], detail["content"]) == (
        33,
        "User · 第 33 段\n" + tail_text,
    )
    replay = (await _list(probe, message_uuid="split", limit=100))["items"]
    assert replay[0]["id"] == tail["id"] and replay[1:] == partial
    assert (await _search(probe, "--anchor"))["items"] == anchors
    backlog = (await _search(probe, "--backlog", limit=100))["items"]
    assert sorted(item["session_id"] for item in backlog) == sorted(
        f"new-{i}" for i in range(15)
    )


async def test_broken_turn_boundary_keeps_only_attributable_evidence(
    probe: Probe,
) -> None:
    root = probe.env.sessions_path / ".archive" / "broken"
    root.mkdir(parents=True)
    path = root / "history.jsonl"
    call = {
        "type": "tool_use",
        "id": "same",
        "name": "Lookup",
        "input": {"query": "--private"},
    }
    assistant = {
        "role": "assistant",
        "model_name": "fallback",
        "content_blocks": [call],
    }
    result = {"role": "tool", "tool_call_id": "same", "content": "--private"}
    rows = [
        assistant,
        {**result, "uuid": "discarded"},
        None,  # A broken JSONL boundary invalidates the preceding tool pairing.
        {**result, "uuid": "orphan"},
        {
            "role": "assistant",
            "content_blocks": [{"type": "text", "text": "--private"}],
        },
        {"role": "assistant", "content_blocks": [{"type": "unknown"}]},
        assistant,
        {**result, "uuid": "invalid", "content": "--private\ud800"},
        assistant,
        {**result, "uuid": "valid", "tool_success": False, "content": "--verified 🧭"},
    ]
    prefix = b"".join(json.dumps(row).encode() + b"\n" for row in rows)
    path.write_bytes(prefix + b'{"role":')
    await _restart(probe, _config(probe), enabled=True)
    page = await _wait_query(probe, "--verified", warnings="末条记录损坏")
    diagnostic = "轨迹索引已跳过 4 条异常记录和 3 条未配对工具记录"
    assert diagnostic in page["warnings"]
    (hit,) = page["items"]
    assert hit["message_uuid"] == "valid" and hit["model_name"] == "fallback"
    assert (await _get(probe, hit["id"]))["content"] == "Lookup · 失败\n--verified 🧭"
    assert not (await _search(probe, "--private"))["items"]
    _replace(
        path, prefix + b'{"role":"user","uuid":"next","content":"--after-repair"}\n'
    )
    await probe.restart_gateway()
    repaired = await _wait_query(probe, "--after-repair", warnings=diagnostic)
    assert all("末条记录损坏" not in warning for warning in repaired["warnings"])
    assert (await _search(probe, "--verified"))["items"] == [hit]
    assert [item["message_uuid"] for item in (await _list(probe))["items"]] == [
        "next",
        "valid",
    ]


async def test_search_requires_trace_visibility_only_for_included_sources(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    note = {"summary": "confirmed", "content": "--checkpoint"}
    receipt = await http.request("POST", MEMORY, body=note)
    expected = {"items": [{**receipt, "summary": note["summary"]}]}
    assert await _search(probe, "--checkpoint") == expected
    with closing(
        sqlite3.connect(probe.env.wing_home / MEMORY_DB, autocommit=True)
    ) as db:
        # SQLite rewrites DDL on rename. Restore the exact empty table and indexes.
        definitions = db.execute(
            "SELECT sql FROM sqlite_schema WHERE tbl_name='trace_cursors' ORDER BY type DESC"
        ).fetchall()
        db.execute("DROP TABLE trace_cursors")
        with pytest.raises(DriverHttpError) as failed:
            await _search(probe, "--checkpoint")
        assert failed.value.status == 503 and "items" not in failed.value.call.response
        with pytest.raises(DriverHttpError) as unknown:
            await _get(probe, receipt["id"])
        assert unknown.value.status == 503
        assert await _search(probe, "--checkpoint", sources=["explicit"]) == expected
        for (ddl,) in definitions:
            db.execute(ddl)
        db.execute("UPDATE memory_metadata SET trace_projection=trace_projection+1")
        with pytest.raises(DriverHttpError) as changed:
            await _list(probe)
        assert changed.value.status == 503
    await probe.restart_gateway()
    with pytest.raises(DriverHttpError) as incompatible:
        await _search(probe, "--checkpoint")
    assert incompatible.value.status == 503
    with closing(
        sqlite3.connect(probe.env.wing_home / MEMORY_DB, autocommit=True)
    ) as db:
        db.execute("UPDATE memory_metadata SET trace_projection=trace_projection-1")
    assert await _search(probe, "--checkpoint") == expected
    assert await _get(probe, receipt["id"]) == {**receipt, **note}


async def test_archive_scan_failure_preserves_live_history_and_time_filters(
    probe: Probe,
) -> None:
    archive = probe.env.sessions_path / ".archive"
    archive.write_bytes(b"blocked")
    live = probe.env.session_dir("live")
    live.mkdir()
    row = {"role": "user", "uuid": "shared", "content": "--timeproof"}
    instant = "2026-01-01T08:00:00+0800"
    (live / "history.jsonl").write_text(json.dumps({**row, "ts": instant}) + "\n")
    await _restart(probe, _config(probe), enabled=True)
    page = await _wait_query(probe, "--timeproof", warnings="暂时无法扫描历史")
    (known,) = page["items"]
    assert known["session_id"] == "live" and known["ts"] == instant

    archive.unlink()
    restored = archive / "restored"
    restored.mkdir(parents=True)
    path = restored / "history.jsonl.gz"
    # A valid first member must not leak if the following gzip trailer is truncated.
    payload = gzip.compress(json.dumps({**row, "ts": "unknown"}).encode() + b"\n")
    path.write_bytes(payload + gzip.compress(b"\n")[:-4])
    await probe.restart_gateway()
    damaged = await _wait_query(probe, "--timeproof", warnings="来源暂时不可用")
    assert damaged["items"] == [known]
    _replace(path, payload)
    await probe.restart_gateway()
    hits = (await _wait_query(probe, "--timeproof", warnings=False))["items"]
    assert {hit["session_id"] for hit in hits} == {"live", "restored"}
    boundary = "2026-01-01T00:00:00Z"
    assert (await _search(probe, "--timeproof", since=boundary))["items"] == [known]
    assert not (await _search(probe, "--timeproof", until=boundary))["items"]
