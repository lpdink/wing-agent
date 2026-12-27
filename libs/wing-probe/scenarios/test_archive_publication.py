"""Recover interrupted archive, summary and fork operations through session routes."""

import gzip
import json

import pytest
from _probe_media_images import png

from wing_probe import DriverHttp, DriverHttpError, Probe, Turn

MODEL = "probe/archive-publication"
ARCHIVE = "/api/session/archive"
pytestmark = [
    pytest.mark.asyncio,
    pytest.mark.probe_env(
        models=[{"name": MODEL, "capabilities": {"vision": True}}],
        sessions={"archive": {"idle_days": 0}},
    ),
]


async def test_restore_retries_obstructions_and_replaces_old_index_entry(
    probe: Probe,
) -> None:
    probe.register(MODEL, Turn.of(text="saved"))
    session = await probe.session(model=MODEL)
    await session.chat("original title")
    sid = session.session_id
    driver = probe.driver_required
    http = driver.http
    await http.unsubscribe(sid, driver.client_id)
    live = session.session_dir
    archive = probe.env.sessions_path / ".archive" / sid
    index = archive.parent / "index.json"
    restore = {"session_id": sid, "archived": False}
    assert (await http.request("POST", ARCHIVE, body={"session_id": sid}))["changed"]
    original_index = index.read_bytes()
    assert json.loads(original_index)["sessions"][0]["name"] == "original title"
    plain = archive / "history.jsonl"
    history = plain.read_bytes()
    plain.unlink()
    packed = archive / "history.jsonl.gz"
    packed.mkdir()
    marker = packed / "keep"
    marker.write_bytes(b"unrelated")
    with pytest.raises(DriverHttpError) as failed:
        await http.request("POST", ARCHIVE, body=restore)
    assert failed.value.status == 409
    assert "could not be moved back" in failed.value.call.response["detail"]
    assert marker.read_bytes() == b"unrelated" and not live.exists()
    assert not plain.exists()
    marker.unlink()
    packed.rmdir()
    data = gzip.compress(history)
    packed.write_bytes(data)

    # An occupied basename need not resolve to a session.
    live.write_bytes(b"reserved")
    with pytest.raises(DriverHttpError) as conflict:
        await http.request("POST", ARCHIVE, body=restore)
    assert conflict.value.status == 409
    assert live.read_bytes() == b"reserved" and packed.read_bytes() == data
    assert not plain.exists()
    live.unlink()
    assert (await http.request("POST", ARCHIVE, body=restore))["changed"]
    assert (live / plain.name).read_bytes() == history and not archive.exists()

    # Simulate the restore's index update being lost before a second archive.
    await http.resume_session(sid)
    assert (await http.update_session(sid, title="revised title"))["ok"]
    index.write_bytes(original_index)
    assert (await http.request("POST", ARCHIVE, body={"session_id": sid}))["changed"]
    (entry,) = (await http.request("GET", ARCHIVE))["sessions"]
    assert entry["id"] == sid and entry["name"] == "revised title"
    assert entry["archived_at"] is not None
    assert plain.read_bytes() == history


async def test_summary_io_error_is_distinct_from_damaged_compression(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    root = probe.env.sessions_path
    healthy = root / "available"
    healthy.mkdir()
    (healthy / "metadata.json").write_text('{"session_name":"neighbor"}')
    source = root / "imported"
    source.mkdir()
    history = source / "history.jsonl"
    history.mkdir()
    with pytest.raises(DriverHttpError) as unavailable:
        await http.list_sessions()
    assert unavailable.value.status == 503
    assert (
        unavailable.value.call.response["detail"]
        == "session list temporarily unavailable"
    )
    history.rmdir()
    history.symlink_to("missing")
    (row,) = (await http.list_sessions())["sessions"]
    assert row["id"] == healthy.name
    history.unlink()
    (source / "metadata.json").write_text('{"tags":["import"]}')
    compressed = source / "history.jsonl.gz"
    compressed.write_bytes(b"bad header")
    rows = {r["id"]: r for r in (await http.list_sessions())["sessions"]}
    assert rows.keys() == {healthy.name, source.name}
    assert rows[source.name]["tags"] == ["import"] and rows[source.name]["name"] is None
    assert compressed.read_bytes() == b"bad header"
    compressed.write_bytes(
        gzip.compress(b'{"role":"user","content":"restored title"}\n')
    )
    rows = {r["id"]: r["name"] for r in (await http.list_sessions())["sessions"]}
    assert rows == {healthy.name: "neighbor", source.name: "restored title"}


async def test_fork_keeps_valid_media_but_never_installs_wrong_bytes(
    probe: Probe,
) -> None:
    probe.register(MODEL, Turn.of(text="both received"))
    parent = await probe.session(model=MODEL)
    http = probe.driver_required.http
    first, second = png(tint=12), png(tint=56)
    refs = [
        (await http.upload_media(parent.session_id, data))["media"]
        for data in (first, second)
    ]
    await parent.send("compare", media=refs)
    assert (await parent.watch.expect("turn_result")).data["result"] == "both received"
    await parent.watch.expect("done")
    damaged, intact = (ref["id"] for ref in refs)
    original = parent.session_dir / "media" / damaged
    original.write_bytes(second)
    child = await parent.fork("current")
    user, answer = child.history.messages()
    assert [user["content"], answer["content"]] == ["compare", "both received"]
    assert [m["id"] for m in user["media"]] == [damaged, intact]
    assert original.read_bytes() == second
    assert not (child.session_dir / "media" / damaged).exists()
    original.write_bytes(first)
    params = {"session_id": child.session_id, "media_id": damaged}
    with pytest.raises(DriverHttpError) as absent:
        await http.request_raw("GET", "/api/session/media", params=params)
    assert absent.value.status == 404
    _, data = await http.request_raw(
        "GET", "/api/session/media", params=dict(params, media_id=intact)
    )
    assert data == second
    assert (await http.upload_media(child.session_id, first))["media"]["id"] == damaged
    _, repaired = await http.request_raw("GET", "/api/session/media", params=params)
    assert repaired == first


async def test_partial_index_rebuild_preserves_other_snapshots(probe: Probe) -> None:
    root = probe.env.sessions_path / ".archive"
    frozen = root / "kept"
    frozen.mkdir(parents=True)
    (frozen / "metadata.json").write_text('{"session_name":"kept title"}')
    imported = root / "recovered"
    imported.mkdir()
    (imported / "metadata.json").write_text('{"tags":["keep"]}')
    data = gzip.compress(b'{"role":"user","content":"from disk"}\n')
    packed = imported / "history.jsonl.gz"
    packed.write_bytes(data)
    index = root / "index.json"
    stamp = "2026-01-03T12:00:00"
    rows = [
        {"id": "kept", "name": "kept title", "archived_at": stamp},
        {"id": "kept", "name": "duplicate"},
        {"id": "deleted"},
        {"id": "recovered", "name": "broken", "tags": [None]},
        {"id": "recovered", "name": 42},
    ]
    index.write_text(json.dumps({"sessions": rows}))
    http = probe.driver_required.http
    result = (await http.request("GET", ARCHIVE))["sessions"]
    assert sorted((r["id"], r["name"], r["archived_at"]) for r in result) == [
        ("kept", "kept title", stamp),
        ("recovered", "from disk", None),
    ]
    rebuilt = json.loads(index.read_bytes())["sessions"]
    assert sorted((r["id"], r["tags"]) for r in rebuilt) == [
        ("kept", []),
        ("recovered", ["keep"]),
    ]
    assert packed.read_bytes() == data
    assert (await http.request("GET", ARCHIVE))["sessions"] == result


async def test_memory_fork_exposes_only_media_in_the_copied_prefix(
    probe: Probe,
) -> None:
    probe.register(MODEL, Turn.of(text="first"), Turn.of(text="second"))
    parent = await probe.session(model=MODEL, backend="memory")
    http = probe.driver_required.http
    images = [png(tint=24), png(tint=83)]
    ids = []
    for text, image in zip(("include", "exclude"), images, strict=True):
        ref = (await http.upload_media(parent.session_id, image))["media"]
        ids.append(ref["id"])
        await parent.send(text, media=[ref])
        await parent.watch.expect("done")
    target = (await parent.get())["messages"][2]["uuid"]
    root = probe.env.sessions_path
    detached = root.rename(root.with_name("detached"))
    try:
        child = await parent.fork(target)
        assert {r["id"] for r in (await http.list_sessions())["sessions"]} == {
            parent.session_id,
            child.session_id,
        }
        assert not child.session_dir.exists()
    finally:
        detached.rename(root)
    assert child.response["draft"] == "exclude"
    assert [m["content"] for m in (await child.get())["messages"]] == [
        "include",
        "first",
    ]
    _, data = await http.request_raw(
        "GET",
        "/api/session/media",
        params={"session_id": child.session_id, "media_id": ids[0]},
    )
    assert data == images[0]
    with pytest.raises(DriverHttpError) as absent:
        await http.request_raw(
            "GET",
            "/api/session/media",
            params={"session_id": child.session_id, "media_id": ids[1]},
        )
    assert absent.value.status == 404


async def test_restored_uploads_retry_after_asset_directories_are_repaired(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    sid = "blocked-assets"
    source = probe.env.sessions_path / ".archive" / sid
    source.mkdir(parents=True)
    (source / "metadata.json").write_text('{"session_name":"imported"}')
    for name in ("files", "media"):
        (source / name).write_bytes(b"occupied")
    assert (
        await http.request("POST", ARCHIVE, body={"session_id": sid, "archived": False})
    )["changed"]
    image = png()
    params = {"session_id": sid, "name": "saved.png"}
    live = probe.env.session_dir(sid)
    for name in ("files", "media"):
        client = DriverHttp(probe.env.gateway_url)
        try:
            with pytest.raises(DriverHttpError) as failed:
                await client.request(
                    "POST", f"/api/session/{name}", params=params, content=image
                )
            assert failed.value.status == 500
        finally:
            await client.close()
        assert (live / name).read_bytes() == b"occupied"
        (live / name).unlink()
    file = (
        await http.request("POST", "/api/session/files", params=params, content=image)
    )["file"]
    media = (await http.upload_media(sid, image))["media"]
    assert (live / "files" / file["name"]).read_bytes() == image
    assert (live / "media" / media["id"]).read_bytes() == image
    assert (await http.request("POST", ARCHIVE, body={"session_id": sid}))["changed"]
    assert not live.exists()
    assert (source / "files" / file["name"]).read_bytes() == image
    assert (source / "media" / media["id"]).read_bytes() == image
