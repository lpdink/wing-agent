"""Trace discovery and durable cursor identity follow the configured history root."""

from __future__ import annotations

from contextlib import closing

import pytest

from wing_probe import Probe, Turn
from wing_probe.sqlite import read_only_connect

from test_memory_trace import _restart, _wait_query


@pytest.mark.asyncio
async def test_trace_restarts_through_symlink_then_parent(probe: Probe) -> None:
    root = probe.env.root
    config = probe.env.config_path.read_text(encoding="utf-8")
    actual = root / "external" / "sessions"
    leaf = actual.parent / "leaf"
    leaf.mkdir(parents=True)
    actual.mkdir()
    link = root / "link"
    link.symlink_to(leaf, target_is_directory=True)
    alias = link / ".." / actual.name
    assert alias.resolve() == actual.resolve()

    probe.env.sessions_path = alias
    await _restart(probe, config, enabled=False)
    probe.register(
        "probe/default", Turn.of(text="Recorded."), Turn.of(text="Extended.")
    )
    session = await probe.session()
    assert (await session.chat("--aliased-history")).data["result"] == "Recorded."
    await session.watch.expect("done")
    sid = session.session_id
    history = actual / sid / "history.jsonl"
    assert history.is_file()
    assert not (root / "sessions" / sid).exists()

    await _restart(probe, config, enabled=True)
    first = await _wait_query(probe, "--aliased-history", warnings=False)
    (hit,) = first["items"]
    assert hit["session_id"] == sid
    database = probe.env.wing_home / "core" / "memory" / "memory.db"
    with closing(read_only_connect(database)) as db:
        seeded = db.execute(
            "SELECT root, session_id, offset FROM trace_cursors"
        ).fetchall()
    assert [tuple(row) for row in seeded] == [
        (str(actual.resolve()), sid, history.stat().st_size)
    ]

    probe.env.sessions_path = actual
    await _restart(probe, config, enabled=True)
    assert await _wait_query(probe, "--aliased-history", warnings=False) == first
    resumed = await probe.resume(sid)
    assert (await resumed.chat("--extended-history")).data["result"] == "Extended."
    await resumed.watch.expect("done")
    second = await _wait_query(probe, "--extended-history", warnings=False)
    assert [row["session_id"] for row in second["items"]] == [sid]

    probe.env.sessions_path = alias
    await _restart(probe, config, enabled=True)
    assert await _wait_query(probe, "--aliased-history", warnings=False) == first
    assert await _wait_query(probe, "--extended-history", warnings=False) == second
    with closing(read_only_connect(database)) as db:
        cursors = db.execute(
            "SELECT root, session_id, offset, paused FROM trace_cursors"
        ).fetchall()
    assert [tuple(row) for row in cursors] == [
        (str(actual.resolve()), sid, history.stat().st_size, 0)
    ]
