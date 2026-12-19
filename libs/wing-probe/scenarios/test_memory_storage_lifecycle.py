"""Public memory queries remain correct across an offline FTS rebuild."""

from __future__ import annotations

import sqlite3
from contextlib import closing
from typing import Any

import pytest

from wing_probe import Probe

MEMORY = "/api/memory"
SEARCH = "/api/memory/search"
DB = "core/memory/memory.db"

pytestmark = pytest.mark.asyncio


async def _create(probe: Probe, content: str) -> dict[str, Any]:
    return await probe.driver_required.http.request(
        "POST", MEMORY, body={"summary": "stored", "content": content}
    )


async def _search(probe: Probe, text: str) -> dict[str, Any]:
    return await probe.driver_required.http.request("POST", SEARCH, body={"text": text})


@pytest.mark.probe_env(models=[])
async def test_public_memory_search_survives_fts_rebuild(probe: Probe) -> None:
    note = await _create(probe, "rebuildable search evidence")
    path = probe.env.wing_home / DB
    with closing(sqlite3.connect(path, autocommit=True)) as database:
        previous = database.execute("PRAGMA user_version").fetchone()[0]
        database.execute(f"PRAGMA user_version = {previous ^ 0x10000}")
        database.execute("INSERT INTO memory_fts(memory_fts) VALUES ('delete-all')")
        database.execute(
            "INSERT INTO memory_fts(rowid, exact, words) VALUES (?, 'aoldindex', '')",
            (note["id"],),
        )

    await probe.restart_gateway()
    expected = {key: value for key, value in note.items() if key != "content"}
    expected["summary"] = "stored"
    assert (await _search(probe, "rebuildable search"))["items"] == [expected]
    assert (await _search(probe, "oldindex"))["items"] == []
