"""A failed usage projection must not hide committed audit facts."""

import sqlite3
from contextlib import closing

import pytest

from wing_probe import Probe, Turn, Usage

MODEL = "probe/projection-failure"


@pytest.mark.asyncio
@pytest.mark.probe_env(models=[MODEL])
async def test_audit_survives_failed_projection(probe: Probe) -> None:
    probe.register(
        MODEL,
        Turn.of(text="before", usage=Usage(prompt_tokens=17)),
        Turn.of(text="during", usage=Usage(prompt_tokens=83)),
    )
    session = await probe.session(model=MODEL)
    http = probe.driver_required.http
    params = {"since": "all"}
    await session.chat("initial call")
    before = await http.request("GET", "/api/usage", params=params)
    assert before["totals"]["prompt_tokens"] == 17

    path = probe.env.wing_home / "core/wing.db"
    with closing(sqlite3.connect(path, isolation_level=None)) as db:
        assert db.execute("SELECT built FROM usage_rollup_meta").fetchone() == (1,)
        db.execute(
            "CREATE TRIGGER fail_projection BEFORE INSERT ON usage_rollup "
            "WHEN NEW.llm_calls > 0 BEGIN SELECT RAISE(ROLLBACK, 'projection unavailable'); END"
        )
        await session.chat("call with broken projection")
        live = await http.request("GET", "/api/usage", params=params)
        facts = db.execute("SELECT prompt_tokens FROM audit_llm_call ORDER BY id")
        assert facts.fetchall() == [(17,), (83,)]
        assert live["totals"]["llm_calls"] == 2
        assert live["totals"]["prompt_tokens"] == 100
        assert live["totals"]["user_messages"] == 2
        marker = db.execute("SELECT built FROM usage_rollup_meta").fetchone()
        assert marker == (0,)
        assert db.execute(
            "SELECT SUM(llm_calls), SUM(prompt_tokens) FROM usage_rollup"
        ).fetchone() == (1, 17)
        db.execute("DROP TRIGGER fail_projection")

    await probe.restart_gateway()
    recovered = await probe.driver_required.http.request(
        "GET", "/api/usage", params=params
    )
    assert recovered["totals"] == live["totals"]
    with closing(sqlite3.connect(path)) as db:
        assert db.execute("SELECT built FROM usage_rollup_meta").fetchone() == (1,)
        assert db.execute(
            "SELECT SUM(llm_calls), SUM(prompt_tokens) FROM usage_rollup"
        ).fetchone() == (2, 100)
