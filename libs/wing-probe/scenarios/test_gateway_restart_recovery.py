"""Gateway startup must preserve session ownership and recover missing usage data."""

from __future__ import annotations

import asyncio
import json
import sqlite3
from contextlib import closing

import pytest
from _log_helpers import wait_for_log
from _metrics_helpers import scrape_metrics

import wing_probe.env as probe_env
from wing_probe import (
    DriverHttpError,
    Probe,
    Turn,
    Usage,
    read_only_connect,
)

MODEL = "probe/restart-recovery"
pytestmark = pytest.mark.asyncio


@pytest.mark.probe_env(models=[MODEL], env_overrides={"WING_SESSIONS_PATH": "sessions"})
async def test_restart_after_bind_conflict_reclaims_both_locks(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> None:
    probe.register(MODEL, Turn.of(text="first"), Turn.of(text="continued"))
    session = await probe.session(model=MODEL)
    assert (await session.chat("before restart")).data["result"] == "first"
    await session.watch.expect("done")
    history = probe.env.session_dir(session.session_id) / "history.jsonl"
    original = history.read_bytes()

    # The fake provider holds this port across the real gateway restart.
    occupied = probe.provider.port
    original_reserve_port = probe_env.reserve_port
    first = True

    def choose_port(host: str) -> int:
        nonlocal first
        if first:
            first = False
            return occupied
        return original_reserve_port(host)

    offset = probe.env.log_path.stat().st_size
    with monkeypatch.context() as patch:
        patch.setattr(probe_env, "reserve_port", choose_port)
        await probe.restart_gateway()
    # The failed process has exited and flushed its console before the retry.
    await wait_for_log(
        probe, f"端口 {occupied} 已被占用", console=True, offset=offset, within=0
    )
    process = probe.env.process
    assert process is not None and probe.env.port != occupied
    for lock in (
        probe.env.wing_home / "core" / "gateway.lock",
        probe.env.sessions_path / ".gateway.lock",
    ):
        owner = json.loads(lock.read_bytes())
        assert (owner["pid"], owner["port"]) == (process.pid, probe.env.port)
    assert history.read_bytes() == original
    resumed = await probe.resume(session.session_id)
    assert (await resumed.chat("after restart")).data["result"] == "continued"
    await resumed.watch.expect("done")
    expected = [
        ("user", "before restart"),
        ("assistant", "first"),
        ("user", "after restart"),
    ]
    request = probe.context(MODEL, 1)
    assert [(m.role, m.content) for m in request.messages] == expected
    updated = history.read_bytes()
    assert updated.startswith(original) and len(updated) > len(original)
    assert [(m["role"], m["content"]) for m in resumed.history.messages()] == [
        *expected,
        ("assistant", "continued"),
    ]


async def _wait_for_catalog(probe: Probe) -> None:
    http = probe.driver_required.http
    series = (
        "wing_background_job_last_success_timestamp_seconds",
        (("job", "session-catalog"),),
    )
    async with asyncio.timeout(10):
        while True:
            sample = (await scrape_metrics(http)).samples.get(series)
            if sample is not None and sample.value > 0:
                return
            await asyncio.sleep(0.05)


@pytest.mark.probe_env(models=[MODEL])
async def test_restart_recovers_archived_child_in_usage_tree(probe: Probe) -> None:
    probe.register(MODEL, Turn.of(text="child reply", usage=Usage(47, 5)))
    parent = await probe.session(model=MODEL)
    driver = probe.driver_required
    database = probe.env.wing_home / "core" / "wing.db"
    await _wait_for_catalog(probe)
    with closing(sqlite3.connect(database, isolation_level=None)) as blocker:
        blocker.execute("BEGIN IMMEDIATE")
        created = await driver.http.request(
            "POST",
            "/api/session/create",
            body={
                "parent_session_id": parent.session_id,
                "workspace": str(probe.workspace),
                "agent": {"model_id": MODEL},
            },
        )
        sid = created["session_id"]
        blocker.execute("ROLLBACK")

    child = await driver.attach(sid)
    assert (await child.chat("record usage")).data["result"] == "child reply"
    await child.watch.expect("done")
    await driver.http.unsubscribe(sid, driver.client_id)
    receipt = await driver.http.request(
        "POST", "/api/session/archive", body={"session_id": sid}
    )
    assert receipt["changed"] is True
    with closing(read_only_connect(database)) as db:
        assert not db.execute(
            "SELECT 1 FROM session_catalog WHERE session_id = ?", (sid,)
        ).fetchone()

    await probe.restart_gateway()
    http = probe.driver_required.http
    await _wait_for_catalog(probe)
    report = await http.request(
        "GET",
        "/api/usage",
        params={
            "group_by": "session",
            "session_id": parent.session_id,
            "tree": True,
            "since": "all",
        },
    )
    assert report["totals"]["prompt_tokens"] == 47, report
    assert (sid, parent.session_id) in [
        (row["key"], row["parent_session_id"]) for row in report["rows"]
    ]
    with pytest.raises(DriverHttpError) as archived:
        await http.get_branches(sid)
    assert archived.value.status == 404
    assert archived.value.call.response["error"] == "session_archived"
    assert not probe.env.session_dir(sid).exists()
    assert [
        row["id"]
        for row in (await http.request("GET", "/api/session/archive"))["sessions"]
    ] == [sid]
