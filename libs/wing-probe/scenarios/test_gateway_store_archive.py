"""Storage boundaries through the public session routes and a fake Provider."""

from __future__ import annotations

import asyncio
import gzip
import hashlib
import json
from urllib.parse import urlencode, urlsplit

import pytest

from wing_probe import DriverHttpError, Probe, Turn

MODEL = "probe/store-archive"
pytestmark = [
    pytest.mark.asyncio,
    pytest.mark.probe_env(models=[MODEL], sessions={"archive": {"idle_days": 0}}),
]


async def test_corrupt_archive_is_listed_and_repair_can_resume_history(
    probe: Probe,
) -> None:
    probe.register(MODEL, Turn.of(text="before backup"), Turn.of(text="after repair"))
    session = await probe.session(model=MODEL)
    await session.chat("cold history title")
    driver = probe.driver_required
    sid = session.session_id
    await driver.http.unsubscribe(sid, driver.client_id)

    live = probe.env.session_dir(sid)
    archive = probe.env.sessions_path / ".archive" / sid
    original = (live / "history.jsonl").read_bytes()
    archived = await driver.http.request(
        "POST", "/api/session/archive", body={"session_id": sid}
    )
    assert archived["changed"] is True

    metadata_path = archive / "metadata.json"
    metadata = json.loads(metadata_path.read_bytes())
    metadata.pop("session_name", None)
    metadata_path.write_text(json.dumps(metadata), encoding="utf-8")
    good_gzip = gzip.compress(original)
    damaged_header = bytearray(good_gzip)
    damaged_header[0] ^= 1
    gzip_path = archive / "history.jsonl.gz"
    gzip_path.write_bytes(damaged_header)
    (archive / "history.jsonl").unlink()
    index = archive.parent / "index.json"
    index.unlink()
    await probe.restart_gateway()
    driver = probe.driver_required

    (row,) = (await driver.http.request("GET", "/api/session/archive"))["sessions"]
    assert row["id"] == sid and row["name"] is None
    damaged_crc = bytearray(good_gzip)
    damaged_crc[-8] ^= 1
    gzip_path.write_bytes(damaged_crc)
    restore = {"session_id": sid, "archived": False}
    with pytest.raises(DriverHttpError) as excinfo:
        await driver.http.request("POST", "/api/session/archive", body=restore)
    assert excinfo.value.status == 409
    detail = excinfo.value.call.response["detail"]
    assert str(gzip_path) in detail and "repair or remove" in detail
    assert not live.exists()
    assert not (archive / "history.jsonl").exists()
    assert gzip_path.read_bytes() == damaged_crc

    gzip_path.write_bytes(good_gzip)
    index.unlink()
    (row,) = (await driver.http.request("GET", "/api/session/archive"))["sessions"]
    assert row["name"] == "cold history title" and row["archived_at"] is None
    restored = await driver.http.request("POST", "/api/session/archive", body=restore)
    assert restored["changed"] is True
    assert (live / "history.jsonl").read_bytes() == original
    assert not (live / gzip_path.name).exists()
    resumed = await driver.attach(sid)
    await resumed.chat("continue after repair")
    assert (live / "history.jsonl").read_bytes().startswith(original)


async def test_archive_can_move_while_file_upload_waits_for_its_body(
    probe: Probe,
) -> None:
    driver = probe.driver_required
    created = await driver.http.request(
        "POST",
        "/api/session/create",
        body={"agent": {"model_id": MODEL, "tools": ["Read"]}},
    )
    sid = created["session_id"]
    await driver.http.request(
        "POST", "/api/session/update", body={"session_id": sid, "title": "upload race"}
    )
    live = probe.env.session_dir(sid)
    snapshot_name = "tool-window-a.json"
    snapshot = (live / snapshot_name).read_bytes()
    pointer = "a" + hashlib.sha256(snapshot).hexdigest()
    assert json.loads((live / "metadata.json").read_bytes())["tool_snapshot"] == pointer
    endpoint = urlsplit(probe.env.gateway_url)
    reader, writer = await asyncio.open_connection(endpoint.hostname, endpoint.port)
    query = urlencode({"session_id": sid, "name": "racing.txt"})
    try:
        writer.write(
            (
                f"POST /api/session/files?{query} HTTP/1.1\r\n"
                f"Host: {endpoint.netloc}\r\n"
                "Content-Length: 4\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n"
            ).encode()
        )
        await writer.drain()
        interim = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), 5)
        assert interim.split(b" ", 2)[1] == b"100", interim
        archived = await driver.http.request(
            "POST", "/api/session/archive", body={"session_id": sid}
        )
        assert archived["changed"] is True
        writer.write(b"late")
        await writer.drain()
        response = await asyncio.wait_for(reader.read(), 5)
    finally:
        writer.close()
        await writer.wait_closed()
    assert response.split(b" ", 2)[1] == b"404", response
    assert b"session_archived" in response
    assert not probe.env.session_dir(sid).exists()
    archive = probe.env.sessions_path / ".archive" / sid
    assert sorted(path.name for path in archive.iterdir()) == [
        "metadata.json",
        snapshot_name,
    ]
    assert (archive / snapshot_name).read_bytes() == snapshot
    assert (
        json.loads((archive / "metadata.json").read_bytes())["tool_snapshot"] == pointer
    )
    restored = await driver.http.request(
        "POST", "/api/session/archive", body={"session_id": sid, "archived": False}
    )
    assert restored["changed"] is True and not archive.exists()
    assert sorted(path.name for path in live.iterdir()) == [
        "metadata.json",
        snapshot_name,
    ]
    assert (live / snapshot_name).read_bytes() == snapshot
    session = await probe.resume(sid)
    assert (await session.info())["tool_refs"] == ["Read"]
    probe.register(MODEL, Turn.of(text="restored"))
    await session.chat("after restore")
    assert probe.context(MODEL, 0).tool_names == ["Read"]
