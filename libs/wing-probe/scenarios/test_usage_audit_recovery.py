"""Follow committed audit facts while a missing projection cannot be rebuilt."""

import sqlite3
from contextlib import closing

import pytest
from _metrics_helpers import scrape_metrics

from wing_probe import DriverHttpError, Probe, Turn, Usage, read_only_connect

MODEL = "probe/audit-recovery"
pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]


async def test_missing_rollup_rebuild_preserves_new_audit_through_restart(
    probe: Probe,
) -> None:
    probe.register(
        MODEL,
        Turn.of(text="first", usage=Usage(prompt_tokens=83)),
        Turn.of(text="second", usage=Usage(prompt_tokens=157)),
    )
    session = await probe.session(model=MODEL)
    http = probe.driver_required.http
    params = {"session_id": session.session_id, "since": "all", "group_by": "model"}
    assert (await session.chat("seed")).data["subtype"] == "success"
    initial = await http.request("GET", "/api/usage", params=params)
    assert initial["totals"]["prompt_tokens"] == 83
    db = probe.env.wing_home / "core/wing.db"
    # Model a missing build marker and a persistent projection failure. Audit SQL stays writable.
    with closing(sqlite3.connect(db, isolation_level=None)) as writer:
        writer.executescript("""
            BEGIN IMMEDIATE;
            DELETE FROM usage_rollup_meta;
            CREATE TRIGGER fail_projection BEFORE INSERT ON usage_rollup
                WHEN NEW.llm_calls > 0 BEGIN SELECT RAISE(ROLLBACK, 'cannot project'); END;
            COMMIT;
        """)
        try:
            result = await session.chat("while unavailable")
            assert result.data["subtype"] == "success"
            live = await http.request("GET", "/api/usage", params=params)
            assert live["totals"]["llm_calls"] == live["totals"]["user_messages"] == 2
            assert (
                live["totals"]["prompt_tokens"]
                == live["rows"][0]["prompt_tokens"]
                == 240
            )
            assert writer.execute(
                "SELECT SUM(prompt_tokens) FROM usage_rollup"
            ).fetchone() == (83,)
            assert (
                writer.execute("SELECT built FROM usage_rollup_meta").fetchone() is None
            )
            metrics = await scrape_metrics(http)
            for kind in ("write_failed", "usage_rollup_build_failed"):
                key = ("wing_errors_total", (("component", "db"), ("kind", kind)))
                assert metrics.samples[key].value >= 1
        finally:
            writer.execute("DROP TRIGGER fail_projection")
    await probe.restart_gateway()
    params["until"] = live["range"]["until"]
    assert (
        await probe.driver_required.http.request("GET", "/api/usage", params=params)
        == live
    )
    with closing(read_only_connect(db)) as reader:
        assert reader.execute("SELECT built FROM usage_rollup_meta").fetchone()[0] == 1
        assert (
            reader.execute("SELECT SUM(prompt_tokens) FROM usage_rollup").fetchone()[0]
            == 240
        )
        assert [
            row[0]
            for row in reader.execute(
                "SELECT prompt_tokens FROM audit_llm_call ORDER BY id"
            )
        ] == [83, 157]


async def test_invalid_usage_scope_is_quoted_without_injecting_control_characters(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    invalid = "agent's\\archive\r\n\t\x1b[2J\u202e"
    with pytest.raises(DriverHttpError) as rejected:
        await http.request("GET", "/api/usage", params={"session_id": invalid})
    assert rejected.value.status == 400
    detail = rejected.value.call.response["detail"]
    assert detail.startswith(
        r"""invalid session id: "agent's\\archive\r\n\t\x1b[2J\u202e" """
    ), detail
    assert set("\r\n\t\x1b\u202e").isdisjoint(detail)
    missing = "agent's archive"
    with pytest.raises(DriverHttpError) as unknown:
        await http.request("GET", "/api/usage", params={"session_id": missing})
    assert unknown.value.status == 404
    assert unknown.value.call.response["detail"] == f'session not found: "{missing}"'
