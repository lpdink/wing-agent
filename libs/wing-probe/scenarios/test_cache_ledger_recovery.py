"""Cache attribution follows committed history across restart and repair."""

import sqlite3
from contextlib import closing

import pytest
import yaml
from _log_helpers import wait_for_log

from wing_probe import Probe, Turn, Usage

MODEL = "probe/cache-recovery"
pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]


def _turn(prompt: int, cached: int = 0) -> Turn:
    return Turn.of(
        text="done",
        usage=Usage(prompt_tokens=prompt, completion_tokens=3, cached_tokens=cached),
    )


async def _report(probe: Probe, sid: str) -> dict:
    return await probe.driver_required.http.request(
        "GET", "/api/session/cache", params={"session_id": sid}
    )


async def test_expired_reference_and_rolled_back_head_do_not_inflate_cache_credit(
    probe: Probe,
) -> None:
    probe.register(
        MODEL, _turn(1000), _turn(1200, 1000), _turn(1500, 1200), _turn(1800, 1200)
    )
    session = await probe.session(model=MODEL)
    sid = session.session_id
    assert (await session.chat("first")).data["subtype"] == "success"
    db = probe.env.wing_home / "core/wing.db"
    with closing(sqlite3.connect(db, isolation_level=None)) as writer:
        assert (
            writer.execute(
                "UPDATE cache_call SET ts_ms=ts_ms-? WHERE session_id=?",
                (73 * 3600 * 1000, sid),
            ).rowcount
            == 1
        )
    await probe.restart_gateway()
    resumed = await probe.resume(sid)
    assert (await resumed.chat("after expiry")).data["subtype"] == "success"
    expired = await _report(probe, sid)
    live = resumed.watch.events("llm_call_metrics")[-1].data
    assert live["cache_verdict"] == expired["calls"][0]["verdict"] == "cold_expired"
    assert (
        "cache_expected_tokens" not in live and expired["calls"][0]["expected"] is None
    )
    assert expired["summary"]["expected_tokens"] == 0

    with closing(sqlite3.connect(db, isolation_level=None)) as writer:
        writer.execute(
            "CREATE TRIGGER reject_head BEFORE UPDATE ON cache_head "
            "BEGIN SELECT RAISE(ABORT, 'head unavailable'); END"
        )
        try:
            assert (await resumed.chat("write fails")).data["subtype"] == "success"
            live = resumed.watch.events("llm_call_metrics")[-1].data
            assert live["cache_verdict"] == "" and "cache_expected_tokens" not in live
            assert await _report(probe, sid) == expired
        finally:
            writer.execute("DROP TRIGGER reject_head")

    assert (await resumed.chat("resume recording")).data["subtype"] == "success"
    recovered = await _report(probe, sid)
    latest, reference, first = recovered["calls"]
    assert [latest["prompt"], reference["prompt"], first["prompt"]] == [
        1800,
        1200,
        1000,
    ]
    assert latest["verdict"] == "hit"
    assert (
        latest["expected"]
        == recovered["summary"]["expected_tokens"]
        == reference["prompt"]
    )
    assert recovered["summary"]["provider_debt_rate"] == 0
    usage = await probe.driver_required.http.request(
        "GET", "/api/usage", params={"since": "all", "session_id": sid}
    )
    assert (
        usage["totals"]["prompt_tokens"] == recovered["summary"]["prompt_tokens"] + 1500
    )


async def test_mismatched_snapshot_cannot_blame_a_rule_until_the_head_is_repaired(
    probe: Probe,
) -> None:
    probe.register(MODEL, _turn(1000), _turn(1300, 1000), _turn(1600), _turn(1900))
    session = await probe.session(model=MODEL)
    sid = session.session_id
    db = probe.env.wing_home / "core/wing.db"
    with closing(sqlite3.connect(db, isolation_level=None)) as writer:
        assert (await session.chat("one")).data["subtype"] == "success"
        old = writer.execute(
            "SELECT segments FROM cache_head WHERE session_id=?", (sid,)
        ).fetchone()[0]
        assert (await session.chat("two")).data["subtype"] == "success"
        assert (
            writer.execute(
                "UPDATE cache_head SET segments=? WHERE session_id=? AND segments<>?",
                (old, sid, old),
            ).rowcount
            == 1
        )
    rule = probe.workspace / "team.md"
    rule.write_text("Be brief.", encoding="utf-8")
    await probe.restart_gateway()
    config_path = probe.env.config_path
    config = yaml.safe_load(config_path.read_bytes())
    config["agents"][0]["rules"] = ["*.md"]
    config_path.write_text(yaml.safe_dump(config, sort_keys=False), encoding="utf-8")
    assert (await probe.driver_required.http.reload())["ok"]
    resumed = await probe.resume(sid)
    assert (await resumed.chat("with rule")).data["subtype"] == "success"
    report = await _report(probe, sid)
    live = resumed.watch.events("llm_call_metrics")[-1].data
    assert report["calls"][0]["verdict"] == live["cache_verdict"] == "prefix_broken"
    assert live["cache_diverged"] == "" and report["forks"] == []

    rule.unlink()
    assert (await probe.driver_required.http.reload())["ok"]
    assert (await resumed.chat("without rule")).data["subtype"] == "success"
    repaired = await _report(probe, sid)
    (fork,) = repaired["forks"]
    assert (fork["kind"], fork["blame"], fork["avoidable"]) == (
        "remove",
        "external",
        True,
    )
    assert fork["detail"]["path"] == str(rule)
    assert fork["detail"]["ref_ts"] == report["calls"][0]["ts"]
    assert (
        resumed.watch.events("llm_call_metrics")[-1].data["cache_diverged"]
        == fork["label"]
    )


async def test_cache_report_recovers_after_window_read_failure(probe: Probe) -> None:
    probe.register(MODEL, _turn(1000), _turn(1200, 1000), _turn(1400, 1000))
    session = await probe.session(model=MODEL)
    sid = session.session_id
    assert (await session.chat("baseline")).data["subtype"] == "success"
    baseline = await _report(probe, sid)
    assert baseline["summary"]["calls"] == 1
    db = probe.env.wing_home / "core/wing.db"
    with closing(sqlite3.connect(db, isolation_level=None)) as writer:
        writer.execute("ALTER TABLE cache_call RENAME TO unavailable_window")
        try:
            empty = await _report(probe, sid)
            assert empty["session_id"] == sid and empty["calls"] == empty["forks"] == []
            assert (
                empty["summary"]["calls"] == 0
                and empty["summary"]["actual_rate"] is None
            )
            await wait_for_log(probe, "no such table: cache_call")
            assert (await session.chat("no ledger")).data["subtype"] == "success"
            assert (
                session.watch.events("llm_call_metrics")[-1].data["cache_verdict"] == ""
            )
        finally:
            writer.execute("ALTER TABLE unavailable_window RENAME TO cache_call")
    assert await _report(probe, sid) == baseline
    assert (await session.chat("after repair")).data["subtype"] == "success"
    latest, original = (await _report(probe, sid))["calls"]
    assert (
        latest["verdict"] == "hit" and latest["expected"] == original["prompt"] == 1000
    )
