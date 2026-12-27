"""Session metadata across failed writes, adoption and cold recovery."""

import pytest
from _session_helpers import evict, require_session_row

from wing_probe import DriverHttpError, Probe, Turn

MODEL = "probe/metadata"
NEXT = "probe/metadata-next"
pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL, NEXT])]


async def test_tag_write_failure_preserves_hot_and_cold_tags(probe: Probe) -> None:
    probe.register(MODEL, Turn.of(text="saved"))
    session = await probe.session(model=MODEL)
    await session.chat("original title")
    sid = session.session_id
    http = probe.driver_required.http
    path = session.session_dir / "metadata.json"
    initial = await http.request(
        "POST", "/api/session/tag", body={"session_id": sid, "add": ["keep", "old"]}
    )
    change = {"session_id": sid, "remove": ["old"], "add": ["new"]}
    for status in ("idle", "inactive"):
        if status == "inactive":
            await evict(probe, sid)
        saved = path.rename(path.with_suffix(".saved"))
        path.mkdir()
        try:
            # A server error can close the writer's connection.
            with pytest.raises(DriverHttpError) as rejected:
                await http.request(
                    "POST",
                    "/api/session/tag",
                    body=change,
                    headers={"Connection": "close"},
                )
            assert rejected.value.status == 500
        finally:
            path.rmdir()
            saved.rename(path)
        read = await http.request("POST", "/api/session/tag", body={"session_id": sid})
        row = require_session_row(await http.list_sessions(), sid)
        assert row["status"] == status
        assert read["tags"] == row["tags"] == ["keep", "old"]
        assert read["tag_meta"] == row["tag_meta"] == initial["tag_meta"]

    with pytest.raises(DriverHttpError) as invalid:
        await http.request(
            "POST", "/api/session/tag", body=change | {"remove": ["old", "bad tag"]}
        )
    assert (
        invalid.value.status == 400
        and "bad tag" in invalid.value.call.response["detail"]
    )
    committed = await http.request("POST", "/api/session/tag", body=change)
    assert committed["added"] == ["new"] and committed["removed"] == ["old"]
    assert committed["tag_meta"]["keep"] == initial["tag_meta"]["keep"]
    assert set(committed["tag_meta"]) == {"keep", "new"}
    assert require_session_row(await http.list_sessions(), sid)["status"] == "inactive"
    resumed = await probe.resume(sid)
    info = await resumed.info()
    assert info["tags"] == ["keep", "new"] and info["tag_meta"] == committed["tag_meta"]
    assert info["session_name"] == "original title" and info["usage"]["turns"] == 1


async def test_invalid_adoption_tags_block_model_switch_on_both_stores(
    probe: Probe,
) -> None:
    probe.register(MODEL, Turn.of(text="old file"), Turn.of(text="old memory"))
    probe.register(NEXT, Turn.of(text="new file"), Turn.of(text="new memory"))
    http = probe.driver_required.http
    file = await probe.session(model=MODEL, backend="file")
    memory = await probe.session(model=MODEL, backend="memory")
    for backend, session in (("file", file), ("memory", memory)):
        sid = session.session_id
        adopt = {"session_id": sid, "agent": {"model_id": NEXT}}
        with pytest.raises(DriverHttpError) as invalid:
            await http.request(
                "POST",
                "/api/session/create",
                body=adopt | {"tags": ["ready", "bad tag"]},
            )
        assert (
            invalid.value.status == 400
            and "bad tag" in invalid.value.call.response["detail"]
        )
        info = await session.info()
        assert info["model_id"] == MODEL and info["tags"] == []
        assert (await session.chat(backend)).data["result"] == f"old {backend}"

        adopted = await http.request(
            "POST", "/api/session/create", body=adopt | {"tags": ["ready"]}
        )
        assert adopted["session_id"] == sid and adopted["backend"] == backend
        assert (await session.chat("continue")).data["result"] == f"new {backend}"
        row = require_session_row(await http.list_sessions(), sid)
        assert row["model_id"] == NEXT and row["tags"] == ["ready"]
        assert set(row["tag_meta"]) == {"ready"}
        assert row["tag_meta"] == (await session.info())["tag_meta"]
        assert session.session_dir.exists() == (backend == "file")

    persisted = await file.info()
    await probe.restart_gateway()
    (row,) = (await probe.driver_required.http.list_sessions())["sessions"]
    assert row["id"] == file.session_id and row["status"] == "inactive"
    assert row["tag_meta"] == persisted["tag_meta"]
    assert row["model_id"] == NEXT and row["tags"] == ["ready"]


async def test_history_without_metadata_can_be_renamed_after_resume(
    probe: Probe,
) -> None:
    probe.register(MODEL, Turn.of(text="first reply"), Turn.of(text="restored"))
    session = await probe.session(model=MODEL)
    await session.chat("first request")
    sid = session.session_id
    http = probe.driver_required.http
    await http.update_session(sid, title="lost title")
    await evict(probe, sid)
    (session.session_dir / "metadata.json").unlink()

    with pytest.raises(DriverHttpError) as cold:
        await http.update_session(sid, title="rejected")
    assert cold.value.status == 404

    # Clearing the last tag must not resurrect it or hide the history.
    await http.request(
        "POST", "/api/session/tag", body={"session_id": sid, "add": ["repair"]}
    )
    cleared = await http.request(
        "POST", "/api/session/tag", body={"session_id": sid, "remove": ["repair"]}
    )
    assert cleared["removed"] == ["repair"]
    row = require_session_row(await http.list_sessions(), sid)
    assert row["status"] == "inactive" and row["name"] == "first request"
    assert row["tags"] == [] and row["tag_meta"] == {}

    await http.resume_session(sid)
    await http.update_session(sid, title="recovered", model_id=MODEL)
    await evict(probe, sid)
    row = require_session_row(await http.list_sessions(), sid)
    assert row["name"] == "recovered" and row["model_id"] == MODEL
    await http.resume_session(sid)
    await http.subscribe(sid, probe.driver_required.client_id)
    assert (await session.chat("continue")).data["result"] == "restored"
    assert [m.content for m in probe.context(MODEL, 1).messages] == [
        "first request",
        "first reply",
        "continue",
    ]
