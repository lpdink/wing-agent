"""The usage endpoint can report committed facts while a rebuild is blocked."""

import sqlite3
from contextlib import closing
from datetime import date

import pytest
from _metrics_helpers import scrape_metrics

from wing_probe import Probe, Turn, Usage, read_only_connect

MODEL = "probe/data-rollup"


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
async def test_usage_live_fallback_and_rebuild_agree(probe: Probe) -> None:
    probe.register(
        MODEL,
        Turn.of(text="first", usage=Usage(prompt_tokens=53, completion_tokens=2)),
        Turn.of(
            text="after rebuild", usage=Usage(prompt_tokens=71, completion_tokens=5)
        ),
    )
    session = await probe.session(model=MODEL)
    assert (await session.chat("first fact")).data["subtype"] == "success"

    day = date.today().isoformat()
    http = probe.driver_required.http
    groups = ("day", "session", "agent", "origin", "workspace", "model", "tool")
    params = {
        "since": day,
        "until": day,
        "session_id": session.session_id,
        "tree": "true",
    }

    async def report(group: str) -> dict:
        return await http.request(
            "GET", "/api/usage", params={**params, "group_by": group}
        )

    expected = {group: await report(group) for group in groups}
    totals = expected["day"]["totals"]
    assert (totals["sessions"], totals["user_messages"], totals["llm_calls"]) == (
        1,
        1,
        1,
    )
    assert (totals["prompt_tokens"], totals["completion_tokens"]) == (53, 2)

    db_path = probe.env.wing_home / "core" / "wing.db"
    with closing(sqlite3.connect(db_path, isolation_level=None)) as blocker:
        blocker.execute("BEGIN IMMEDIATE")
        blocker.execute("DELETE FROM usage_rollup")
        blocker.execute("UPDATE usage_rollup_meta SET built=0")
        blocker.execute("COMMIT")
        blocker.execute("BEGIN IMMEDIATE")
        try:
            fallback = {group: await report(group) for group in groups}
            assert fallback == expected
            with closing(read_only_connect(db_path)) as reader:
                assert (
                    reader.execute("SELECT built FROM usage_rollup_meta").fetchone()[0]
                    == 0
                )
                assert (
                    reader.execute("SELECT COUNT(*) FROM usage_rollup").fetchone()[0]
                    == 0
                )
        finally:
            blocker.execute("ROLLBACK")

    key = (
        "wing_errors_total",
        (("component", "db"), ("kind", "usage_rollup_build_failed")),
    )
    assert (await scrape_metrics(http)).samples[key].value >= 1
    assert await report("session") == expected["session"]
    assert (await session.chat("fresh fact")).data["subtype"] == "success"
    totals = (await report("session"))["totals"]
    assert (totals["user_messages"], totals["llm_calls"], totals["prompt_tokens"]) == (
        2,
        2,
        124,
    )
    with closing(read_only_connect(db_path)) as reader:
        assert reader.execute("SELECT built FROM usage_rollup_meta").fetchone()[0] == 1
        sql = "SELECT SUM(prompt_tokens) FROM "
        assert (
            reader.execute(sql + "usage_rollup").fetchone()[0]
            == reader.execute(sql + "audit_llm_call").fetchone()[0]
        )
