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
        archived = await http.request(
            "POST", "/api/session/archive", body={"session_id": sid}
        )
        assert archived["archived"] is False
        assert archived["detail"] == "nothing to archive"
        await probe.restart_gateway()
        row = require_session_row(await probe.driver_required.http.list_sessions(), sid)
        assert row["name"] == "Empty with title"
        assert row["status"] == "inactive"


async def test_file_claim_alias_adopts_the_existing_memory_session(
    probe: Probe,
) -> None:
    probe.register(SOURCE_MODEL, Turn.of(text="in memory"))
    driver = probe.driver_required
    http = driver.http
    sid = "Memory-Alias"
    probe.env.session_dir(sid).mkdir()
    alias = sid.lower()
    if not probe.env.session_dir(alias).is_dir():
        pytest.skip("requires a case-insensitive filesystem")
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
    assert created["backend"] == "memory"
    session = await driver.attach(sid)
    assert (await session.chat("original title")).data["result"] == "in memory"
    before = (await session.get())["messages"]
    adopted = await http.request(
        "POST",
        "/api/session/create",
        body={
            "session_id": alias,
            "backend": "file",
            "parent_session_id": "ignored-parent",
            "tags": ["adopted"],
        },
    )
    assert adopted["session_id"] == sid
    assert adopted["backend"] == "memory"
    assert adopted["parent_session_id"] == "memory-parent"
    row = require_session_row(await http.list_sessions(), sid)
    assert row["name"] == "original title"
    assert row["tags"] == ["memory-tag", "adopted"]
    assert (await session.get())["messages"] == before
    assert probe.history(sid).metadata() is None
