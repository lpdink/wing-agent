"""Trace visibility while a source is damaged and after it is repaired."""

from __future__ import annotations

import asyncio
import json
import sqlite3
from contextlib import closing
from typing import Any

import pytest
from test_memory_trace import _config, _restart

from wing_probe import DriverHttpError, Probe

pytestmark = pytest.mark.asyncio
MEMORY = "/api/memory"


def _jsonl(*rows: dict[str, Any]) -> bytes:
    return b"".join(json.dumps(row).encode() + b"\n" for row in rows)


async def _traces(
    probe: Probe, *, count: int, warning: str | None = None
) -> dict[str, Any]:
    http = probe.driver_required.http
    page = {}
    try:
        async with asyncio.timeout(30):
            while True:
                page = await http.request(
                    "POST", f"{MEMORY}/list", body={"sources": ["trace"], "limit": 100}
                )
                warnings = page.get("warnings", [])
                ready = (
                    all(w == "轨迹索引尚未追平" for w in warnings)
                    if warning is None
                    else any(warning in w for w in warnings)
                )
                if ready and len(page["items"]) == count:
                    return page
                await asyncio.sleep(0.15)
    except TimeoutError:
        pytest.fail(f"trace status did not reach {count=}, {warning=}: {page}")


async def test_damaged_tail_defers_the_whole_tool_group_until_repaired(
    probe: Probe,
) -> None:
    archived = probe.env.sessions_path / ".archive" / "tools"
    archived.mkdir(parents=True)
    history = archived / "history.jsonl"
    prior = {"role": "user", "uuid": "prior", "content": "--prior-fact"}
    calls = {
        "role": "assistant",
        "uuid": "answer",
        "usage": {"model": "actual"},
        "model_name": "fallback",
        "workspace": "/source",
        "content_blocks": [
            {"type": "text", "text": "--group-conclusion"},
            {
                "type": "tool_use",
                "id": "find",
                "name": "Grep",
                "input": {"pattern": "--needle", "path": "lib", "extra": "--private"},
            },
            {
                "type": "tool_use",
                "id": "read",
                "name": "Read",
                "input": {"path": "lib/config.py"},
            },
        ],
    }
    found = {
        "role": "tool",
        "uuid": "match",
        "tool_call_id": "find",
        "tool_success": True,
        "content": "lib/config.py",
    }
    read = {
        "role": "tool",
        "uuid": "file",
        "tool_call_id": "read",
        "content": "--verified",
        "ts": "2026-06-01T08:10+01",
    }
    # A prefix longer than one digest block must survive verification and replay.
    complete = b" " * 66000 + _jsonl(prior, calls, found) + b"\n" + _jsonl(read)
    history.write_bytes(complete[: complete.index(b"--verified") + 4])
    await _restart(probe, _config(probe), enabled=True)
    damaged = await _traces(probe, count=1, warning="末条记录损坏")
    (before,) = damaged["items"]
    assert before["message_uuid"] == "prior"
    http = probe.driver_required.http
    query = f"{MEMORY}/search"
    assert not (await http.request("POST", query, body={"text": "--needle"}))["items"]
    replacement = history.with_suffix(".repair")
    replacement.write_bytes(complete)
    replacement.replace(history)
    repaired = await _traces(probe, count=4)
    items = {item["message_uuid"]: item for item in repaired["items"]}
    assert set(items) == {
        "prior",
        "answer",
        "match",
        "file",
    }
    assert items["prior"] == before
    for key in ("answer", "match", "file"):
        item = items[key]
        assert (item["session_id"], item["model_name"], item["workspace"]) == (
            "tools",
            "actual",
            "/source",
        )
    for token, key, content in [
        (
            "--needle",
            "match",
            "Grep · 成功\npattern: --needle\npath: lib\nlib/config.py",
        ),
        ("--verified", "file", "Read · 未知\npath: lib/config.py\n--verified"),
    ]:
        page = await http.request("POST", query, body={"text": token})
        (hit,) = page["items"]
        assert hit["id"] == items[key]["id"]
        detail = await http.request("GET", f"{MEMORY}/{hit['id']}")
        assert detail["content"] == content
    assert not (await http.request("POST", query, body={"text": "--private"}))["items"]
    assert (
        await http.request(
            "POST",
            f"{MEMORY}/list",
            body={"since": "2026-06-01T07:10Z", "until": "2026-06-01T07:11Z"},
        )
    )["items"] == [items["file"]]


async def test_unpaired_tools_are_not_searchable_and_conflicts_pause_only_their_source(
    probe: Probe,
) -> None:
    source = probe.env.session_dir("mixed")
    source.mkdir()
    call = {
        "type": "tool_use",
        "id": "ambiguous",
        "name": "Read",
        "input": {"path": "--wrong"},
    }
    result = {
        "role": "tool",
        "uuid": "orphan",
        "content": "--wrong",
        "tool_call_id": "ambiguous",
    }
    prior = {"role": "user", "uuid": "same", "content": "--retained"}
    (source / "history.jsonl").write_bytes(
        _jsonl(
            prior,
            {
                "role": "assistant",
                "uuid": "a",
                "content_blocks": [call, call, {**call, "id": "repeated"}],
            },
            result,
            {**result, "uuid": "one", "tool_call_id": "repeated"},
            {**result, "uuid": "two", "tool_call_id": "repeated"},
            {"role": "user", "content": "--wrong"},
            {
                **prior,
                "uuid": "forward",
                "origin_session_id": "other",
                "content": "--wrong",
            },
            {**prior, "uuid": "last", "content": "--retained"},
        )
    )
    other = probe.env.session_dir("independent")
    other.mkdir()
    path = other / "history.jsonl"
    path.write_bytes(_jsonl(prior))
    await _restart(probe, _config(probe), enabled=True)
    page = await _traces(
        probe, count=3, warning="已跳过 1 条异常记录和 5 条未配对工具记录"
    )
    assert {(item["session_id"], item["message_uuid"]) for item in page["items"]} == {
        ("mixed", "same"),
        ("mixed", "last"),
        ("independent", "same"),
    }
    query = f"{MEMORY}/search"
    assert not (
        await probe.driver_required.http.request(
            "POST", query, body={"text": "--wrong"}
        )
    )["items"]
    with path.open("ab") as history:
        history.write(_jsonl({**prior, "content": "--replacement"}))
    await probe.restart_gateway()
    paused = await _traces(probe, count=2, warning="已暂停 1 个历史来源（independent）")
    assert paused["items"] == [
        item for item in page["items"] if item["session_id"] == "mixed"
    ]
    hidden = next(item for item in page["items"] if item["session_id"] == "independent")
    http = probe.driver_required.http
    with pytest.raises(DriverHttpError) as missing:
        await http.request("GET", f"{MEMORY}/{hidden['id']}")
    assert missing.value.status == 404
    assert "暂停" in missing.value.call.response["detail"]
    retained = await http.request("POST", query, body={"text": "--retained"})
    assert {hit["id"] for hit in retained["items"]} == {
        item["id"] for item in paused["items"]
    }


async def test_large_trace_survives_missing_and_truncated_neighbors(
    probe: Probe,
) -> None:
    paths = {}
    for name in ("missing", "truncated", "large"):
        root = probe.env.session_dir(name)
        root.mkdir()
        paths[name] = root / "history.jsonl"
    prefix = _jsonl({"role": "user", "uuid": "prior", "content": "--old-evidence"})
    paths["missing"].write_bytes(prefix)
    paths["truncated"].write_bytes(prefix)
    await _restart(probe, _config(probe), enabled=True)
    previous = (await _traces(probe, count=2))["items"]
    assert {hit["session_id"] for hit in previous} == {"missing", "truncated"}
    paths["missing"].unlink()
    paths["truncated"].write_bytes(b"")
    # The row exceeds both the segment count and the byte budget of one save.
    body = "".join(f"--part-{i} " + " " * 7900 + "\n" for i in range(34))
    paths["large"].write_bytes(
        _jsonl({"role": "user", "uuid": "long", "content": body})
    )
    await probe.restart_gateway()
    paused = await _traces(probe, count=34, warning="已暂停 2 个历史来源")
    assert all(item["session_id"] == "large" for item in paused["items"])
    http = probe.driver_required.http
    prior_hit = await http.request(
        "POST", f"{MEMORY}/search", body={"text": "--old-evidence"}
    )
    assert prior_hit["items"] == []
    paths["missing"].write_bytes(prefix)
    paths["truncated"].write_bytes(prefix)
    await probe.restart_gateway()
    recovered = await _traces(probe, count=36)
    assert [
        item for item in recovered["items"] if item["session_id"] != "large"
    ] == previous
    pieces = [item for item in recovered["items"] if item["session_id"] == "large"]
    assert len(pieces) == 34
    assert {item["summary"].splitlines()[-1] for item in pieces} == {
        f"--part-{i}" for i in range(34)
    }
    assert pieces == paused["items"]


async def test_trace_write_failure_preserves_prior_facts_and_retries(
    probe: Probe,
) -> None:
    paths = {}
    for name in ("healthy", "blocked"):
        root = probe.env.session_dir(name)
        root.mkdir()
        paths[name] = root / "history.jsonl"
        paths[name].write_bytes(
            _jsonl({"role": "user", "uuid": "prior", "content": f"--prior-{name}"})
        )
    await _restart(probe, _config(probe), enabled=True)
    previous = (await _traces(probe, count=2))["items"]
    http = probe.driver_required.http
    path = probe.env.wing_home / "core/memory/memory.db"
    with closing(sqlite3.connect(path, autocommit=True)) as db:
        db.execute("""CREATE TRIGGER block_trace BEFORE INSERT ON memory_documents
                   WHEN NEW.session_id='blocked' BEGIN SELECT RAISE(ABORT,'injected'); END""")
        for name, log_path in paths.items():
            with log_path.open("ab") as history:
                history.write(
                    _jsonl(
                        {"role": "user", "uuid": "next", "content": f"--fact-{name}"}
                    )
                )
        partial = await _traces(probe, count=3, warning="将重试")
        (added,) = [item for item in partial["items"] if item not in previous]
        assert added["session_id"] == "healthy" and added["message_uuid"] == "next"
        assert not (
            await http.request(
                "POST", f"{MEMORY}/search", body={"text": "--fact-blocked"}
            )
        )["items"]
        db.execute("DROP TRIGGER block_trace")
    recovered = await _traces(probe, count=4)
    assert all(item in recovered["items"] for item in partial["items"])
    result = await http.request(
        "POST", f"{MEMORY}/search", body={"text": "--fact-blocked"}
    )
    (hit,) = result["items"]
    assert hit["session_id"] == "blocked" and hit["message_uuid"] == "next"
