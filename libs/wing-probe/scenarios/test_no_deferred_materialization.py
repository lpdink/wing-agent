"""使用空会话验证标签持久化和 wake 登记的存储边界。"""

import pytest
from _metrics_helpers import scrape_metrics
from _session_helpers import require_session_row

from wing_probe import Probe, Turn

SOURCE_MODEL = "probe/durable-source"
TARGET_MODEL = "probe/durable-target"

pytestmark = [
    pytest.mark.asyncio,
    pytest.mark.probe_env(models=[SOURCE_MODEL, TARGET_MODEL]),
]


async def test_empty_sessions_are_durable_before_tagging_and_wake(probe: Probe) -> None:
    probe.register(SOURCE_MODEL, Turn.of(text="source done"))
    probe.register(TARGET_MODEL, Turn.of(text="target got wake"))
    http = probe.driver_required.http
    source = "wake-source"
    target = "wake-target"
    for sid, model in ((source, SOURCE_MODEL), (target, TARGET_MODEL)):
        created = await http.request(
            "POST",
            "/api/session/create",
            body={"session_id": sid, "agent": {"model_id": model}},
        )
        assert created["session_id"] == sid
        metadata = probe.history(sid).metadata()
        assert metadata is not None and metadata["model_id"] == model
        assert not (probe.env.session_dir(sid) / "history.jsonl").exists()
    assert (await scrape_metrics(http)).value("wing_sessions_live", status="idle") == 2
    assert (await http.list_sessions())["sessions"] == []

    tagged = await http.request(
        "POST", "/api/session/tag", body={"session_id": target, "add": ["wake-target"]}
    )
    row = require_session_row(await http.list_sessions(), target)
    disk = probe.history(target).metadata()
    assert disk is not None
    assert row["created_at"] == disk["creation"]["created_at"]
    assert row["last_interaction"] is None
    assert tagged["tags"] == row["tags"] == disk["tags"] == ["wake-target"]
    assert tagged["tag_meta"] == row["tag_meta"] == disk["tag_meta"]
    assert "wake-target" in disk["tag_meta"]

    metadata_paths = [
        probe.env.session_dir(sid) / "metadata.json" for sid in (source, target)
    ]
    before = [path.stat().st_ino for path in metadata_paths]
    wake = (
        await http.create_wake(
            kind="session",
            source_session_id=source,
            target_session_id=target,
            on_events="done",
        )
    )["wake"]
    assert wake["state"] == "active"
    assert [path.stat().st_ino for path in metadata_paths] == before
    assert all(not (path.parent / "history.jsonl").exists() for path in metadata_paths)

    await probe.restart_gateway()
    http = probe.driver_required.http
    assert (await scrape_metrics(http)).value("wing_sessions_live", status="idle") == 0
    row = require_session_row(await http.list_sessions(), target)
    assert row["status"] == "inactive"
    assert row["created_at"] == disk["creation"]["created_at"]
    assert row["last_interaction"] is None
    assert row["tags"] == disk["tags"] and row["tag_meta"] == disk["tag_meta"]
    assert (await http.list_wakes())["wakes"] == [wake]

    caller = await probe.resume(source)
    receiver = await probe.resume(target)
    assert (await caller.chat("start the source")).data["subtype"] == "success"
    event = await receiver.watch.expect("user_message_accepted", within=20)
    assert (event.data["sender"], event.data["origin_session_id"]) == ("wake", source)
    assert (await receiver.watch.expect("turn_result", within=20)).data["result"] == (
        "target got wake"
    )


@pytest.mark.parametrize("backend", ["file", "memory"])
async def test_named_empty_session_stays_visible_after_removing_its_last_tag(
    probe: Probe, backend: str
) -> None:
    http = probe.driver_required.http
    created = await http.request(
        "POST", "/api/session/create", body={"backend": backend, "tags": ["temporary"]}
    )
    sid = created["session_id"]
    await http.request(
        "POST",
        "/api/session/update",
        body={"session_id": sid, "title": "Empty with title"},
    )
    tagged = await http.request(
        "POST",
        "/api/session/tag",
        body={"session_id": sid, "remove": ["temporary"]},
    )
    assert tagged["tags"] == []
    for params in ({}, {"status": "idle"}):
        row = require_session_row(
            await http.request("GET", "/api/session/list", params=params), sid
        )
        assert row["name"] == "Empty with title"
        assert row["tags"] == []
    assert not (probe.env.session_dir(sid) / "history.jsonl").exists()

    if backend == "file":
        await probe.restart_gateway()
        row = require_session_row(await probe.driver_required.http.list_sessions(), sid)
        assert row["name"] == "Empty with title"
        assert row["status"] == "inactive"


async def test_file_claim_respects_memory_session_aliasing(probe: Probe) -> None:
    probe.register(SOURCE_MODEL, Turn.of(text="in memory"))
    driver = probe.driver_required
    http = driver.http
    sid = "Memory-Alias"
    session_dir = probe.env.session_dir(sid)
    session_dir.mkdir()
    alias = sid.lower()
    alias_dir = probe.env.session_dir(alias)
    aliases = alias_dir.is_dir()
    if aliases:
        assert alias_dir.samefile(session_dir)
    created = await http.request(
        "POST",
        "/api/session/create",
        body={
            "session_id": sid,
            "backend": "memory",
            "parent_session_id": "memory-parent",
            "tags": ["memory-tag"],
            "agent": {"model_id": SOURCE_MODEL},
        },
    )
    assert created["session_id"] == sid
    assert created["backend"] == "memory"
    session = await driver.attach(sid)
    assert (await session.chat("original title")).data["result"] == "in memory"
    before = (await session.get())["messages"]
    claimed = await http.request(
        "POST",
        "/api/session/create",
        body={
            "session_id": alias,
            "backend": "file",
            "parent_session_id": "file-parent",
            "tags": ["adopted"],
        },
    )
    listing = await http.list_sessions()
    row = require_session_row(listing, sid)
    assert row["name"] == "original title"
    if aliases:
        assert claimed["session_id"] == sid
        assert claimed["backend"] == "memory"
        assert claimed["parent_session_id"] == "memory-parent"
        assert row["tags"] == ["memory-tag", "adopted"]
        assert [entry["id"] for entry in listing["sessions"]] == [sid]
    else:
        assert claimed["session_id"] == alias
        assert claimed["backend"] == "file"
        assert claimed["parent_session_id"] == "file-parent"
        assert row["tags"] == ["memory-tag"]
        assert not alias_dir.samefile(session_dir)
        assert require_session_row(listing, alias)["tags"] == ["adopted"]
        metadata = probe.history(alias).metadata()
        assert metadata is not None
        assert metadata["parent_session_id"] == "file-parent"
        assert metadata["tags"] == ["adopted"]
        assert not probe.history(alias).path.exists()
        separate = await driver.attach(alias)
        assert (await separate.watch.expect("sync_session")).data["messages"] == []
    assert (await session.get())["messages"] == before
    assert probe.history(sid).metadata() is None
    assert probe.requests.count() == 1
