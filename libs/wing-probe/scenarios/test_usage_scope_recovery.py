"""An unreadable session catalog must not turn a scoped usage query into a 404."""

import sqlite3
from contextlib import closing

import pytest

from wing_probe import DriverHttpError, Probe, Turn, Usage

MODEL = "probe/usage-scope-recovery"


@pytest.mark.asyncio
@pytest.mark.probe_env(models=[MODEL])
async def test_usage_scope_survives_catalog_outage(probe: Probe) -> None:
    probe.register(MODEL, Turn.of(text="ok", usage=Usage(41, 3)))
    session = await probe.session(model=MODEL)
    assert (await session.chat("seed")).data["subtype"] == "success"

    http = probe.driver_required.http
    params = {"group_by": "session", "session_id": session.session_id, "since": "all"}
    initial = await http.request("GET", "/api/usage", params=params)
    assert initial["totals"]["prompt_tokens"] == 41

    path = probe.env.wing_home / "core" / "wing.db"
    with closing(sqlite3.connect(path, autocommit=True)) as db:
        db.execute("ALTER TABLE session_catalog RENAME TO offline_catalog")
        try:
            audit = db.execute("SELECT session_id, prompt_tokens FROM audit_llm_call")
            assert audit.fetchall() == [(session.session_id, 41)]
            degraded = await http.request("GET", "/api/usage", params=params)
            assert [row["key"] for row in degraded["rows"]] == [session.session_id]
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
