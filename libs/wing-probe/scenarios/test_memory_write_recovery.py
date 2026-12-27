"""Memory search and Dream recovery after SQLite rejects a write."""

from __future__ import annotations

import asyncio
import json
import re
import sqlite3
from contextlib import closing
from datetime import datetime

import pytest
from _metrics_helpers import scrape_metrics
from test_memory_dream import _enable_dream

from wing_probe import DriverHttpError, Probe, Turn, read_only_connect

MEMORY = "/api/memory"
DATABASE = "core/memory/memory.db"
MODEL = "probe/default"
pytestmark = pytest.mark.asyncio


async def test_failed_edit_preserves_ranked_pages_and_retries_after_repair(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    bodies = ["gzip history.jsonl.gz", "gzip history jsonl gz", "gzip"]
    receipts = [
        await http.request(
            "POST", MEMORY, body={"summary": "snapshot", "content": text}
        )
        for text in bodies
    ]
    first = f"{MEMORY}/{receipts[0]['id']}"
    patch = {"content": "--new-policy"}
    path = probe.env.wing_home / DATABASE
    with closing(sqlite3.connect(path, autocommit=True)) as db:
        db.execute("""CREATE TRIGGER reject_edit AFTER UPDATE ON memory_documents
                   BEGIN SELECT RAISE(ABORT, 'private storage detail'); END""")
    with pytest.raises(DriverHttpError) as failed:
        await http.request("PATCH", first, body=patch)
    assert failed.value.status == 503
    assert failed.value.call.response["detail"] == "Memory storage is unavailable."
    assert await http.request("GET", first) == {
        **receipts[0],
        "summary": "snapshot",
        "content": bodies[0],
    }
    search = f"{MEMORY}/search"
    assert await http.request("POST", search, body={"text": patch["content"]}) == {
        "items": []
    }
    for offset, receipt in enumerate(receipts):
        page = await http.request(
            "POST", search, body={"text": bodies[0], "limit": 1, "offset": offset}
        )
        assert page["items"] == [{**receipt, "summary": "snapshot"}]
        assert page.get("next_offset") == (offset + 1 if offset < 2 else None)

    await probe.restart_gateway()
    http = probe.driver_required.http
    with pytest.raises(DriverHttpError) as incompatible:
        await http.request("GET", first)
    assert incompatible.value.status == 503
    assert incompatible.value.call.response["error"] == "memory_schema_error"
    with closing(sqlite3.connect(path, autocommit=True)) as db:
        db.execute("DROP TRIGGER reject_edit")
    updated = await http.request("PATCH", first, body=patch)
    with closing(read_only_connect(path)) as reader:
        (edited_at,) = reader.execute(
            "SELECT updated_at FROM memory_documents WHERE id=?", (receipts[0]["id"],)
        ).fetchone()
    assert datetime.fromisoformat(edited_at) > datetime.fromisoformat(receipts[0]["ts"])
    assert updated == {**receipts[0], "updated_at": edited_at}
    assert await http.request("POST", search, body={"text": "history.jsonl.gz"}) == {
        "items": []
    }
    assert await http.request("POST", search, body={"text": patch["content"]}) == {
        "items": [{**updated, "summary": "snapshot"}]
    }


async def test_partial_dream_keeps_other_notes_and_reviews_the_failed_window(
    probe: Probe,
) -> None:
    await _enable_dream(probe)
    http = probe.driver_required.http
    old = await http.request(
        "POST", MEMORY, body={"summary": "prior", "content": "--old-fact"}
    )
    notes = [
        {"summary": name, "content": f"--fact-{name}"}
        for name in ("amber", "jasper", "onyx")
    ]
    with closing(
        sqlite3.connect(probe.env.wing_home / DATABASE, autocommit=True)
    ) as db:
        db.execute("""CREATE TRIGGER reject_one BEFORE INSERT ON memory_documents
                   WHEN NEW.summary='jasper' BEGIN SELECT RAISE(ABORT, 'injected'); END""")
        probe.register(
            MODEL,
            *(Turn.of(text=f"answer {i}") for i in range(6)),
            Turn.of(text=json.dumps(notes)),
            *(Turn.of(text=f"answer {i}") for i in range(6, 12)),
            Turn.of(text=json.dumps([notes[1]])),
        )
        session = await probe.session()
        for i in range(6):
            await session.chat(f"task {i}")
        await session.watch.expect(
            "notice",
            where={
                "level": "warning",
                "message": "记忆整理已保存 2 条，1 条保存失败。",
            },
            within=10,
        )
        first = probe.history(session).messages()[-1]["uuid"]
        first_prompt = probe.requests_for(MODEL)[-1].context().all_messages[-1].content
        page = await http.request("POST", f"{MEMORY}/list", body={"sources": ["dream"]})
        assert sorted(item["summary"] for item in page["items"]) == ["amber", "onyx"]
        assert all(item["message_uuid"] == first for item in page["items"])
        assert await http.request(
            "POST", f"{MEMORY}/search", body={"text": "--fact-jasper"}
        ) == {"items": []}
        db.execute("DROP TRIGGER reject_one")
    for i in range(6, 12):
        await session.chat(f"task {i}")
    await session.watch.expect(
        "notice", where={"level": "info", "message": "记忆整理已保存 1 条。"}, within=10
    )
    retry = probe.requests_for(MODEL)[-1].context().all_messages
    assert [m.content for m in retry[:-1] if m.role == "assistant"] == [
        f"answer {i}" for i in range(12)
    ]
    # Both requests carry history. Only the requested review window should grow.
    assert retry[-1].role == "user"
    counts = zip(
        re.findall(r"\d+", first_prompt),
        re.findall(r"\d+", retry[-1].content),
        strict=True,
    )
    assert [(a, b) for a, b in counts if a != b] == [("6", "12")]
    async with asyncio.timeout(5):
        while (metrics := await scrape_metrics(http)).value(
            "wing_dream_finished_total", outcome="saved"
        ) != 1:
            await asyncio.sleep(0.05)
    assert metrics.value("wing_dream_finished_total", outcome="partial") == 1
    assert metrics.value("wing_dream_notes_total", outcome="inserted") == 3
    assert metrics.value("wing_dream_notes_total", outcome="failed") == 1
    recovered = await http.request(
        "POST", f"{MEMORY}/search", body={"text": "--fact-jasper"}
    )
    (hit,) = recovered["items"]
    assert hit["source"] == "dream" and hit["session_id"] == session.session_id
    assert hit["message_uuid"] == probe.history(session).messages()[-1]["uuid"] != first
    assert await http.request(
        "POST", f"{MEMORY}/search", body={"text": "--old-fact"}
    ) == {"items": [{**old, "summary": "prior"}]}


async def test_corrupt_origin_rejects_the_entire_page_and_repair_restores_it(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    receipts = [
        await http.request(
            "POST", MEMORY, body={"summary": summary, "content": "--shared-fact"}
        )
        for summary in ("older", "newer")
    ]
    search = f"{MEMORY}/search"
    query = {"text": "--shared-fact"}
    before = await http.request("POST", search, body=query)
    assert {item["id"] for item in before["items"]} == {r["id"] for r in receipts}
    with closing(
        sqlite3.connect(probe.env.wing_home / DATABASE, autocommit=True)
    ) as db:
        db.execute(
            "UPDATE memory_documents SET session_id='missing-model' WHERE id=?",
            (receipts[0]["id"],),
        )
        with pytest.raises(DriverHttpError) as broken_page:
            await http.request("POST", search, body=query)
        assert broken_page.value.status == 503
        assert "items" not in broken_page.value.call.response
        with pytest.raises(DriverHttpError) as broken_note:
            await http.request("GET", f"{MEMORY}/{receipts[0]['id']}")
        assert broken_note.value.status == 503
        other = await http.request("GET", f"{MEMORY}/{receipts[1]['id']}")
        assert other == {**receipts[1], "summary": "newer", "content": "--shared-fact"}
        db.execute(
            "UPDATE memory_documents SET session_id=NULL WHERE id=?",
            (receipts[0]["id"],),
        )
    assert await http.request("POST", search, body=query) == before


async def test_lost_index_and_version_change_fence_writes_until_rebuild(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    note = {"summary": "policy", "content": "--old-policy"}
    saved = await http.request("POST", MEMORY, body=note)
    path = f"{MEMORY}/{saved['id']}"
    with closing(
        sqlite3.connect(probe.env.wing_home / DATABASE, autocommit=True)
    ) as db:
        (definition,) = db.execute(
            "SELECT sql FROM sqlite_schema WHERE name='memory_fts'"
        ).fetchone()
        db.execute("DROP TABLE memory_fts")
        with pytest.raises(DriverHttpError) as insert:
            await http.request("POST", MEMORY, body={**note, "content": "--orphan"})
        assert insert.value.status == 503
        with pytest.raises(DriverHttpError) as delete:
            await http.request("DELETE", path)
        assert delete.value.status == 503
        with pytest.raises(DriverHttpError) as unavailable:
            await http.request(
                "POST", f"{MEMORY}/search", body={"text": note["content"]}
            )
        assert unavailable.value.status == 503
        assert await http.request("POST", f"{MEMORY}/list", body={}) == {
            "items": [{**saved, "summary": note["summary"]}]
        }
        db.execute(definition)
        db.execute("PRAGMA user_version=0")
    with pytest.raises(DriverHttpError) as stale:
        await http.request("PATCH", path, body={"content": "--stale-edit"})
    assert stale.value.status == 503
    with pytest.raises(DriverHttpError) as unknown:
        await http.request("POST", f"{MEMORY}/search", body={"text": "--old-policy"})
    assert unknown.value.status == 503
    await probe.restart_gateway()
    http = probe.driver_required.http
    assert await http.request("GET", path) == {**saved, **note}
    assert await http.request(
        "POST", f"{MEMORY}/search", body={"text": note["content"]}
    ) == {"items": [{**saved, "summary": note["summary"]}]}
    updated = await http.request("PATCH", path, body={"content": "--confirmed-edit"})
    assert await http.request(
        "POST", f"{MEMORY}/search", body={"text": "--confirmed-edit"}
    ) == {"items": [{**updated, "summary": "policy"}]}


async def test_invalid_edits_and_search_bounds_preserve_original_note(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    note = {"summary": "source", "content": "--retained"}
    saved = await http.request("POST", MEMORY, body=note)
    path = f"{MEMORY}/{saved['id']}"
    for patch, field in [
        ({"summary": " ", "content": "--discarded"}, "summary"),
        ({"summary": "discarded", "content": "a\0b"}, "content"),
        ({}, "summary or content"),
    ]:
        with pytest.raises(DriverHttpError) as rejected:
            await http.request("PATCH", path, body=patch)
        assert rejected.value.status == 400
        assert field in rejected.value.call.response["detail"]
    assert await http.request("GET", path) == {**saved, **note}
    search = f"{MEMORY}/search"
    query = {"text": note["content"], "since": saved["ts"]}
    for bounds in [
        {"until": saved["ts"]},
        {"since": "2026-06-01T10:20"},
        {"offset": 2**63},
        {"limit": 2**63},
        {"session_id": "bad/id"},
    ]:
        with pytest.raises(DriverHttpError) as invalid:
            await http.request("POST", search, body={**query, **bounds})
        assert invalid.value.status == 400
        assert "items" not in invalid.value.call.response
    assert await http.request("POST", search, body=query) == {
        "items": [{**saved, "summary": note["summary"]}]
    }
