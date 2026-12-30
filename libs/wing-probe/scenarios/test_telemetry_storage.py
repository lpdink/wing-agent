"""Compare live counters, persisted usage and cache evidence across storage faults."""

import shutil
import sqlite3
from contextlib import closing
from pathlib import Path

import pytest
from _log_helpers import wait_for_log
from _metrics_helpers import scrape_metrics
from _session_helpers import evict

from wing_probe import Probe, Turn, Usage, read_only_connect

MODEL = "probe/telemetry-storage"
pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]


def _turn(prompt: int, cached: int = 0) -> Turn:
    return Turn.of(text="done", usage=Usage(prompt, 7, cached))


def _db_path(probe: Probe) -> Path:
    return probe.env.wing_home / "core/wing.db"


def _fault_connection(probe: Probe) -> sqlite3.Connection:
    return sqlite3.connect(
        f"{_db_path(probe).as_uri()}?mode=rw", uri=True, autocommit=True
    )


def _assert_rollup_schema(db: sqlite3.Connection, version: int, *tables: str) -> None:
    assert db.execute("PRAGMA user_version").fetchone()[0] == version
    objects = db.execute(
        "SELECT name, type FROM sqlite_schema WHERE name LIKE 'usage_rollup%' ORDER BY name"
    )
    assert [tuple(row) for row in objects] == [(name, "table") for name in tables]


async def _cache(probe: Probe, sid: str) -> dict:
    return await probe.driver_required.http.request(
        "GET", "/api/session/cache", params={"session_id": sid}
    )


async def test_failed_migration_keeps_live_counts_and_preserves_prior_usage(
    probe: Probe,
) -> None:
    probe.register(MODEL, _turn(101), _turn(203, 51), _turn(307, 101))
    session = await probe.session(model=MODEL)
    sid = session.session_id
    params = {"session_id": sid, "group_by": "session", "since": "all"}
    assert (await session.chat("before")).data["subtype"] == "success"
    initial = await probe.driver_required.http.request(
        "GET", "/api/usage", params=params
    )
    assert initial["totals"]["prompt_tokens"] == 101
    await probe.env.kill_gateway()
    # v8 creates the rollup first, then the marker. Leave the latter to reject the second DDL.
    with closing(read_only_connect(_db_path(probe))) as db:
        _assert_rollup_schema(db, 8, "usage_rollup", "usage_rollup_meta")
    with closing(_fault_connection(probe)) as db:
        db.executescript("DROP TABLE usage_rollup; PRAGMA user_version=7;")
    with closing(read_only_connect(_db_path(probe))) as db:
        _assert_rollup_schema(db, 7, "usage_rollup_meta")

    await probe.restart_gateway()
    await wait_for_log(probe, "usage_rollup_meta")
    offline = await probe.resume(sid)
    result = await offline.chat("during")
    assert result.data["subtype"] == "success"
    http = probe.driver_required.http
    metrics = await scrape_metrics(http)
    assert metrics.value("wing_db_ready") == 0
    assert metrics.value("wing_errors_total", component="db", kind="degraded") == 1
    labels = {"provider": "probe", "model": MODEL}
    assert metrics.value("wing_llm_calls_total", **labels) == 1
    assert (
        metrics.value("wing_llm_tokens_total", **labels, kind="prompt")
        == result.data["usage"]["input_tokens"]
        == 203
    )
    assert metrics.value("wing_llm_tokens_total", **labels, kind="cached") == 51
    assert metrics.value("wing_llm_tokens_total", **labels, kind="completion") == 7
    assert not any(
        name in {"wing_cache_verdicts_total", "wing_llm_cache_expected_tokens_total"}
        for name, _ in metrics.samples
    )
    empty = await http.request("GET", "/api/usage", params=params)
    (anchor,) = empty["rows"]
    assert anchor["key"] == sid and anchor["llm_calls"] == 0
    assert not any(empty["totals"].values()) and empty["range"]["data_since"] is None
    assert (await _cache(probe, sid))["calls"] == []

    await probe.env.kill_gateway()
    with closing(read_only_connect(_db_path(probe))) as db:
        _assert_rollup_schema(db, 7, "usage_rollup_meta")
        calls = db.execute("SELECT prompt_tokens FROM audit_llm_call")
        assert [row[0] for row in calls] == [101]
    with closing(_fault_connection(probe)) as db:
        db.execute("DROP TABLE usage_rollup_meta")
    await probe.restart_gateway()
    http = probe.driver_required.http
    assert (await scrape_metrics(http)).value("wing_db_ready") == 1
    with closing(read_only_connect(_db_path(probe))) as db:
        _assert_rollup_schema(db, 8, "usage_rollup", "usage_rollup_meta")
    restored = await http.request("GET", "/api/usage", params=params)
    assert (
        restored["rows"] == initial["rows"] and restored["totals"] == initial["totals"]
    )
    resumed = await probe.resume(sid)
    assert (await resumed.chat("after")).data["subtype"] == "success"
    assert probe.context(MODEL, 2).texts("user") == ["before", "during", "after"]
    totals = (await http.request("GET", "/api/usage", params=params))["totals"]
    assert totals["llm_calls"] == totals["human_messages"] == 2
    assert totals["prompt_tokens"] == 408 and totals["cached_tokens"] == 101
    latest, first = (await _cache(probe, sid))["calls"]
    assert latest["verdict"] == "hit" and latest["expected"] == first["prompt"] == 101


async def test_tool_fork_is_charged_only_when_the_wire_declaration_changes(
    probe: Probe,
) -> None:
    probe.register(MODEL, _turn(1000), _turn(1200, 1000), _turn(1500), _turn(1800))
    session = await probe.session(model=MODEL, tools=["Bash", "Read"])
    sid = session.session_id
    # Restore two real cold snapshots without rolling back the cache ledger.
    # Eviction by itself must preserve the published prefix.
    await evict(probe, sid)
    expanded = shutil.copytree(session.session_dir, probe.workspace / "expanded")
    driver = probe.driver_required
    await driver.http.subscribe(sid, driver.client_id)
    await session.set_tools(["Read"])
    assert (await session.chat("seed")).data["subtype"] == "success"
    await session.set_tools(["Bash", "Read"])
    assert (await session.chat("still frozen")).data["subtype"] == "success"
    assert probe.context(MODEL, 1).tool_names == ["Read"]
    await evict(probe, sid)
    frozen_dir = session.session_dir.rename(probe.workspace / "frozen")
    expanded.rename(session.session_dir)
    await driver.http.subscribe(sid, driver.client_id)
    assert (await session.chat("new declarations")).data["subtype"] == "success"
    assert probe.context(MODEL, 2).tool_names == ["Bash", "Read"]
    report = await _cache(probe, sid)
    added, frozen, original = report["calls"]
    assert frozen["verdict"] == "hit" and frozen["expected"] == original["prompt"]
    (fork,) = report["forks"]
    assert fork["blame"] == "tools" and fork["avoidable"] is True
    assert fork["kind"] == "insert" and fork["detail"]["ref_ts"] == frozen["ts"]
    live = session.watch.events("llm_call_metrics")[-1].data
    assert live["cache_verdict"] == added["verdict"] == "prefix_broken"
    assert live["cache_diverged"] == fork["label"] == "tools:Bash"

    # Restoring an expired prefix gives a real diff but no avoidable loss or provider debt.
    with closing(_fault_connection(probe)) as db:
        assert (
            db.execute(
                "UPDATE cache_call SET ts_ms=0 WHERE session_id=? AND prompt<=1200",
                (sid,),
            ).rowcount
            == 2
        )
    await session.set_tools(["Read"])
    await evict(probe, sid)
    session.session_dir.rename(expanded)
    frozen_dir.rename(session.session_dir)
    await driver.http.subscribe(sid, driver.client_id)
    assert (await session.chat("old declarations")).data["subtype"] == "success"
    assert probe.context(MODEL, 3).tool_names == ["Read"]
    report = await _cache(probe, sid)
    removed, prior = report["forks"]
    assert (
        prior == fork
        and removed["kind"] == "remove"
        and removed["label"] == fork["label"]
    )
    assert removed["detail"]["ref_ts"] == added["ts"]
    assert removed["detail"]["sha_before"] == fork["detail"]["sha_after"]
    live = session.watch.events("llm_call_metrics")[-1].data
    assert live["cache_verdict"] == removed["verdict"] == "cold_expired"
    assert live["cache_diverged"] == removed["label"] and removed["blame"] == "cold"
    assert removed["avoidable"] is None and report["calls"][0]["expected"] is None
    metrics = await scrape_metrics(probe.driver_required.http)
    assert metrics.value("wing_cache_verdicts_total", verdict="cold_expired") == 1
    assert (
        metrics.value("wing_llm_cache_expected_tokens_total")
        == report["summary"]["expected_tokens"]
        == 1000
    )
    assert report["summary"]["provider_debt_rate"] == 0


async def test_rewind_with_an_unusable_cache_tip_keeps_only_verified_credit(
    probe: Probe,
) -> None:
    probe.register(
        MODEL,
        _turn(48_000),
        _turn(51_000, 48_000),
        _turn(65_000, 47_999),
        _turn(72_000),
    )
    session = await probe.session(model=MODEL)
    sid = session.session_id
    for text in ("base", "discarded"):
        assert (await session.chat(text)).data["subtype"] == "success"
    base, _, discarded, _ = probe.history(session).messages()
    # The tip still exists, but a malformed count rules its call out as a reference.
    with closing(_fault_connection(probe)) as db:
        assert (
            db.execute(
                "UPDATE cache_call SET prompt='bad' WHERE session_id=? AND prompt=51000",
                (sid,),
            ).rowcount
            == 1
        )
    assert (await session.rewind(discarded["uuid"]))["ok"]
    assert (await session.chat("replacement")).data["subtype"] == "success"
    assert probe.context(MODEL, 2).texts("user") == ["base", "replacement"]
    report = await _cache(probe, sid)
    latest, first = report["calls"]
    assert latest["verdict"] == "block_granularity"
    assert latest["expected"] == first["prompt"] == 48_000
    assert report["forks"] == [] and report["summary"]["prompt_tokens"] == 113_000

    # A lost snapshot and a new root leave neither a prefix nor evidence for blame.
    with closing(_fault_connection(probe)) as db:
        assert (
            db.execute("DELETE FROM cache_head WHERE session_id=?", (sid,)).rowcount
            == 1
        )
    assert (await session.rewind(base["uuid"]))["ok"]
    assert (await session.chat("new root")).data["subtype"] == "success"
    assert probe.context(MODEL, 3).texts("user") == ["new root"]
    report = await _cache(probe, sid)
    live = session.watch.events("llm_call_metrics")[-1].data
    assert live["cache_verdict"] == report["calls"][0]["verdict"] == "prefix_broken"
    assert live["cache_diverged"] == "" and report["forks"] == []
    assert (
        report["calls"][0]["expected"] is None
        and report["summary"]["expected_tokens"] == 48_000
    )
    # One missing token across the three usable rows still contributes to the six-place rate.
    assert report["summary"]["provider_debt_rate"] == 0.000005
    usage = await probe.driver_required.http.request(
        "GET", "/api/usage", params={"session_id": sid, "since": "all"}
    )
    assert (
        usage["totals"]["llm_calls"] == 4
        and usage["totals"]["prompt_tokens"] == 236_000
    )


async def test_origin_report_cannot_mix_totals_with_unreadable_session_catalog(
    probe: Probe,
) -> None:
    probe.register(MODEL, _turn(431))
    session = await probe.session(model=MODEL)
    assert (await session.chat("bill me")).data["subtype"] == "success"
    http = probe.driver_required.http
    params = {"group_by": "origin", "since": "all"}
    initial = await http.request("GET", "/api/usage", params=params)
    assert (
        initial["rows"][0]["prompt_tokens"] == initial["totals"]["prompt_tokens"] == 431
    )
    write_failed = (
        "wing_errors_total",
        (("component", "db"), ("kind", "write_failed")),
    )
    before = (await scrape_metrics(http)).samples.get(write_failed)
    with closing(_fault_connection(probe)) as db:
        db.execute("ALTER TABLE session_catalog RENAME TO offline_catalog")
        try:
            unavailable = await http.request("GET", "/api/usage", params=params)
            assert [(r["key"], r["prompt_tokens"]) for r in unavailable["rows"]] == [
                ("me", 0),
                ("agents", 0),
            ]
            assert not any(unavailable["totals"].values())
            after = (await scrape_metrics(http)).samples[write_failed]
            assert after.value > (before.value if before is not None else 0)
            by_model = await http.request(
                "GET", "/api/usage", params={"group_by": "model", "since": "all"}
            )
            assert by_model["totals"] == initial["totals"]
            (model,) = by_model["rows"]
            assert model["key"] == f"probe/{MODEL}"
            assert model["llm_calls"] == 1 and model["prompt_tokens"] == 431
        finally:
            db.execute("ALTER TABLE offline_catalog RENAME TO session_catalog")
    params["until"] = initial["range"]["until"]
    assert await http.request("GET", "/api/usage", params=params) == initial


async def test_gateway_leaves_a_peer_upgrade_and_its_newer_schema_untouched(
    probe: Probe,
) -> None:
    await probe.env.kill_gateway()
    with closing(read_only_connect(_db_path(probe))) as db:
        _assert_rollup_schema(db, 8, "usage_rollup", "usage_rollup_meta")
    with closing(_fault_connection(probe)) as peer:
        # Another process holds the migration lock while the gateway still sees v7.
        peer.executescript("""
            DROP TABLE usage_rollup;
            DROP TABLE usage_rollup_meta;
            PRAGMA user_version=7;
            BEGIN IMMEDIATE;
            CREATE TABLE future_usage(tokens INTEGER);
            INSERT INTO future_usage VALUES (317);
            PRAGMA user_version=100000;
        """)
        with closing(read_only_connect(_db_path(probe))) as db:
            _assert_rollup_schema(db, 7)
        await probe.restart_gateway()
        locked = await scrape_metrics(probe.driver_required.http)
        assert locked.value("wing_db_ready") == 0
        await wait_for_log(probe, "database is locked")
        peer.execute("COMMIT")

    await probe.restart_gateway()
    await wait_for_log(probe, "user_version=100000")
    probe.register(MODEL, _turn(193))
    session = await probe.session(model=MODEL)
    assert (await session.chat("keep newer data")).data["subtype"] == "success"
    http = probe.driver_required.http
    assert (await scrape_metrics(http)).value("wing_db_ready") == 0
    assert (await http.request("GET", "/api/usage"))["totals"]["llm_calls"] == 0
    with closing(read_only_connect(_db_path(probe))) as db:
        _assert_rollup_schema(db, 100000)
        future = db.execute("SELECT tokens FROM future_usage")
        assert [row[0] for row in future] == [317]
        assert db.execute("SELECT count(*) FROM audit_llm_call").fetchone()[0] == 0
