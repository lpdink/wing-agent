"""Archive directory facts across failed index publication and cold compression."""

from __future__ import annotations

import asyncio
import gzip
import json

import pytest
from _metrics_helpers import scrape_metrics

from wing_probe import Probe, Turn

MODEL = "probe/archive-recovery"
ARCHIVE = "/api/session/archive"
pytestmark = [
    pytest.mark.asyncio,
    pytest.mark.probe_env(models=[MODEL], sessions={"archive": {"idle_days": 0}}),
]


async def test_archive_index_rebuild_after_blocked_publication(probe: Probe) -> None:
    probe.register(MODEL, Turn.of(text="original"), Turn.of(text="continued"))
    session = await probe.session(model=MODEL)
    await session.chat("keep this conversation")
    sid = session.session_id
    driver = probe.driver_required
    await driver.http.unsubscribe(sid, driver.client_id)
    root = probe.env.sessions_path / ".archive"
    index = root / "index.json"
    index.mkdir(parents=True)
    live = session.session_dir
    history = (live / "history.jsonl").read_bytes()
    result = await driver.http.request("POST", ARCHIVE, body={"session_id": sid})
    assert result["changed"] and not live.exists()
    assert index.is_dir() and (root / sid / "history.jsonl").read_bytes() == history
    assert (await driver.http.list_sessions())["sessions"] == []
    (entry,) = (await driver.http.request("GET", ARCHIVE))["sessions"]
    assert entry["id"] == sid and entry["archived_at"] is None

    index.rmdir()
    await probe.restart_gateway()
    http = probe.driver_required.http
    assert (await http.request("GET", ARCHIVE))["sessions"] == [entry]
    (rebuilt,) = json.loads(index.read_bytes())["sessions"]
    assert rebuilt["id"] == sid and rebuilt["name"] == "keep this conversation"
    restored = await http.request(
        "POST", ARCHIVE, body={"session_id": sid, "archived": False}
    )
    assert restored["changed"] and (live / "history.jsonl").read_bytes() == history
    assert (await http.request("GET", ARCHIVE))["sessions"] == []
    resumed = await probe.resume(sid)
    assert (await resumed.chat("continue")).data["result"] == "continued"
    assert [m.content for m in probe.context(MODEL, 1).messages] == [
        "keep this conversation",
        "original",
        "continue",
    ]


async def test_archive_job_heals_only_matching_copies_and_preserves_restore(
    probe: Probe,
) -> None:
    probe.register(MODEL, Turn.of(text="saved"))
    session = await probe.session(model=MODEL)
    await session.chat("large archive\n" + "x" * 12000)
    sid = session.session_id
    driver = probe.driver_required
    await driver.http.unsubscribe(sid, driver.client_id)
    history = (session.session_dir / "history.jsonl").read_bytes()
    await driver.http.request("POST", ARCHIVE, body={"session_id": sid})
    (before,) = (await driver.http.request("GET", ARCHIVE))["sessions"]
    assert before["archived_at"] is not None

    # Start the job with a complete batch, including interrupted and damaged copies.
    await probe.env.kill_gateway()
    root = probe.env.sessions_path / ".archive"
    plain = b'{"role":"user","content":"plain wins"}\n'
    packed = gzip.compress(plain)
    copies = {
        "same": packed,
        "different": gzip.compress(b"{}\n"),
        "damaged": packed[:-4],
    }
    for name, data in copies.items():
        directory = root / name
        directory.mkdir()
        (directory / "history.jsonl").write_bytes(plain)
        (directory / "history.jsonl.gz").write_bytes(data)
    small = root / "small" / "history.jsonl"
    small.parent.mkdir()
    small.write_bytes(plain)
    await probe.restart_gateway()
    http = probe.driver_required.http
    series = (
        "wing_background_job_last_success_timestamp_seconds",
        (("job", "archive-compress"),),
    )
    async with asyncio.timeout(60):
        while series not in (await scrape_metrics(http)).samples:
            await asyncio.sleep(0.5)

    assert (
        small.read_bytes() == plain and not (small.parent / "history.jsonl.gz").exists()
    )
    assert not (root / sid / "history.jsonl").exists()
    assert gzip.decompress((root / sid / "history.jsonl.gz").read_bytes()) == history
    assert not (root / "same" / "history.jsonl").exists()
    assert (root / "same" / "history.jsonl.gz").read_bytes() == packed
    entries = {
        row["id"]: row for row in (await http.request("GET", ARCHIVE))["sessions"]
    }
    assert entries[sid] == before
    for name in ("same", "different", "damaged"):
        assert entries[name]["name"] == "plain wins"
        assert entries[name]["archived_at"] is None
    for name in ("different", "damaged"):
        assert (root / name / "history.jsonl").read_bytes() == plain
        assert (root / name / "history.jsonl.gz").read_bytes() == copies[name]
    (root / sid / "history.jsonl.tmp.interrupted").write_bytes(b"partial")
    for name, expected in ((sid, history), ("damaged", plain)):
        result = await http.request(
            "POST", ARCHIVE, body={"session_id": name, "archived": False}
        )
        assert result["changed"]
        live = probe.env.session_dir(name)
        assert (live / "history.jsonl").read_bytes() == expected
        assert not (live / "history.jsonl.gz").exists()
        assert not (live / "history.jsonl.tmp.interrupted").exists()
