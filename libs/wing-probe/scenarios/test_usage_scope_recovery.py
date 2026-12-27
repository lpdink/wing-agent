"""An unreadable session catalog must not turn a scoped usage query into a 404."""

import sqlite3
from contextlib import closing

import pytest

from wing_probe import DriverHttpError, Probe, Turn, Usage

MODEL = "probe/usage-scope-recovery"


@pytest.mark.asyncio
@pytest.mark.probe_env(models=[MODEL])
async def test_usage_scope_survives_catalog_outage(probe: Probe) -> None:
    """The single session must account for the entire scoped total during the outage.

    Python retains the readable rollup. Go currently discards the scoped read
    on catalog failure. Check the common accounting rule without requiring
    Go to keep discarding usage. The Python store test also requires all 41 tokens.
    """
    probe.register(MODEL, Turn.of(text="ok", usage=Usage(41, 3)))
    session = await probe.session(model=MODEL)
    assert (await session.chat("seed")).data["subtype"] == "success"

    http = probe.driver_required.http
    params = {"group_by": "session", "session_id": session.session_id, "since": "all"}
    initial = await http.request("GET", "/api/usage", params=params)
    assert initial["totals"]["prompt_tokens"] == 41

    path = probe.env.wing_home / "core" / "wing.db"
    with closing(sqlite3.connect(path, autocommit=True)) as db:
        db.row_factory = sqlite3.Row
        db.execute("ALTER TABLE session_catalog RENAME TO offline_catalog")
        try:
            audit = db.execute(
                "SELECT session_id, prompt_tokens FROM audit_llm_call"
            ).fetchall()
            assert len(audit) == 1, [dict(row) for row in audit]
            assert audit[0]["session_id"] == session.session_id
            assert audit[0]["prompt_tokens"] == 41
            degraded = await http.request("GET", "/api/usage", params=params)
            assert [row["key"] for row in degraded["rows"]] == [session.session_id]
            row = degraded["rows"][0]
            assert {name: row[name] for name in initial["totals"]} == degraded["totals"]
            day = await http.request(
                "GET", "/api/usage", params={**params, "group_by": "day"}
            )
            assert degraded["totals"] == day["totals"]
            unscoped = await http.request("GET", "/api/usage", params={"since": "all"})
            assert unscoped["totals"] == initial["totals"]

            unknown = await http.request(
                "GET", "/api/usage", params={**params, "session_id": "unknown"}
            )
            assert [row["key"] for row in unknown["rows"]] == ["unknown"]
            assert unknown["totals"]["prompt_tokens"] == 0
            assert unknown["rows"][0]["prompt_tokens"] == 0
        finally:
            db.execute("ALTER TABLE offline_catalog RENAME TO session_catalog")

    restored = await http.request("GET", "/api/usage", params=params)
    assert restored["totals"] == initial["totals"]
    assert restored["rows"] == initial["rows"]
    with pytest.raises(DriverHttpError) as missing:
        await http.request(
            "GET", "/api/usage", params={**params, "session_id": "unknown"}
        )
    assert missing.value.status == 404
