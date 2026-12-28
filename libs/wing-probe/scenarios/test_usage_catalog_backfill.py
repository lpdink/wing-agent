"""Startup rebuilds usage scopes and timestamps from incomplete session data."""

import json
import sqlite3
from contextlib import closing
from datetime import datetime
from zoneinfo import ZoneInfo

import pytest
from _log_helpers import wait_for_log

from wing_probe import Probe, Turn, Usage, read_only_connect

MODEL = "probe/catalog-backfill"
ZONE = "America/Los_Angeles"


@pytest.mark.asyncio
@pytest.mark.probe_env(
    models=[MODEL], env_overrides={"TZ": ZONE}, sessions={"archive": {"idle_days": 0}}
)
async def test_usage_tree_recovers_live_and_archived_sessions_without_creation(
    probe: Probe,
) -> None:
    probe.register(MODEL, Turn.of(text="archived", usage=Usage(prompt_tokens=91)))
    driver = probe.driver_required
    child = "20260308-023000-archived"
    root = "imported-root"
    await driver.http.request(
        "POST",
        "/api/session/create",
        body={
            "session_id": child,
            "parent_session_id": root,
            "workspace": str(probe.workspace),
            "agent": {"model_id": MODEL},
        },
    )
    session = await driver.attach(child)
    assert (await session.chat("keep this usage")).data["subtype"] == "success"
    await driver.http.unsubscribe(child, driver.client_id)
    archived = await driver.http.request(
        "POST", "/api/session/archive", body={"session_id": child}
    )
    assert archived["changed"] is True
    assert (await driver.http.request("GET", "/api/usage"))["totals"][
        "prompt_tokens"
    ] == 91
    await probe.env.kill_gateway()

    # Lose the derived catalog row while retaining the audit facts.
    db = probe.env.wing_home / "core/wing.db"
    with closing(sqlite3.connect(db, isolation_level=None)) as conn:
        assert (
            conn.execute(
                "DELETE FROM session_catalog WHERE session_id=?", (child,)
            ).rowcount
            == 1
        )
    archive = probe.env.sessions_path / ".archive" / child / "metadata.json"
    metadata = json.loads(archive.read_bytes())
    # Simulate a partial restore of the archive. Creation is optional on disk.
    assert metadata["creation"]["created_at"]
    del metadata["creation"]
    archive.write_text(json.dumps(metadata), encoding="utf-8")

    # Message.ts is a string. Use a valid ISO week date with a fractional offset.
    from_log = "2020W537T233000,125-033015.5"
    from_event = "2026-01-05T10:30:00.125000"
    from_meta = "2026-11-01T01:30:00"
    # A damaged event timestamp falls back to created_at, then to last_interaction.
    event = {"role": "event", "type": "turn_started", "ts": "2021-W53-1"}
    for sid, first in (
        (root, {"role": "user", "content": "imported", "ts": from_log}),
        ("event-clock", {**event, "created_at": from_event}),
        ("bad-clocks", {**event, "created_at": "2026-11-01T25:00"}),
    ):
        folder = probe.env.session_dir(sid)
        folder.mkdir()
        (folder / "metadata.json").write_text(
            json.dumps({"last_interaction": from_meta}), encoding="utf-8"
        )
        (folder / "history.jsonl").write_text(
            json.dumps(first) + "\n", encoding="utf-8"
        )

    await probe.restart_gateway()
    await wait_for_log(probe, "session_catalog: backfilled")
    report = await probe.driver_required.http.request(
        "GET",
        "/api/usage",
        params={
            "since": "all",
            "group_by": "session",
            "session_id": root,
            "tree": True,
        },
    )
    assert report["totals"]["prompt_tokens"] == 91
    assert [
        (r["key"], r["parent_session_id"], r["llm_calls"]) for r in report["rows"]
    ] == [(child, root, 1), (root, None, 0)]

    with closing(read_only_connect(db)) as reader:
        rows = {
            row["session_id"]: row
            for row in reader.execute("SELECT * FROM session_catalog")
        }
    # Local clocks in the spring gap and autumn overlap follow datetime's fold=0.
    for sid, source, raw in (
        (root, "log", from_log),
        (child, "id", "2026-03-08T02:30:00"),
        ("event-clock", "log", from_event),
        ("bad-clocks", "meta", from_meta),
    ):
        stamp = datetime.fromisoformat(raw)
        instant = stamp if stamp.tzinfo else stamp.replace(tzinfo=ZoneInfo(ZONE))
        assert rows[sid]["created_source"] == source
        assert rows[sid]["created_ts"] == stamp.isoformat()
        assert rows[sid]["created_at_ms"] == int(instant.timestamp() * 1000)
