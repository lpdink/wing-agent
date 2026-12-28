"""Public requests must not silently broaden the target of a read or mutation."""

import asyncio

import pytest

from wing_probe import DriverHttp, DriverHttpError, Probe, Turn, Usage

pytestmark = pytest.mark.asyncio


async def _reject_session_control(http: DriverHttp, action: str, body: dict) -> None:
    with pytest.raises(DriverHttpError) as rejected:
        await http.request("POST", f"/api/session/{action}", body=body)
    error = rejected.value
    assert error.status == 422, error.call.render()
    assert error.call.response["error"] == "validation_error", error.call.render()


async def test_memory_edits_cannot_retarget_a_note_or_replace_its_origin(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    root = "/api/memory"
    origin = {"session_id": "reviewer", "model_name": "probe/default"}
    note = {"summary": "review", "content": "private evidence"}
    saved = await http.request("POST", root, body={**note, "origin": origin})
    path = f"{root}/{saved['id']}"
    # A client that round-trips an integer through floating point must fail closed.
    with pytest.raises(DriverHttpError) as fractional:
        await http.request("DELETE", f"{path}.0")
    assert fractional.value.status == 422
    with pytest.raises(DriverHttpError) as overflow:
        await http.request("PATCH", f"{root}/{2**63}", body={"summary": "lost"})
    assert overflow.value.status == 400
    assert "positive integer" in overflow.value.call.response["detail"]
    with pytest.raises(DriverHttpError) as forged:
        await http.request(
            "PATCH",
            path,
            body={"summary": "replaced", "origin": {**origin, "session_id": "other"}},
        )
    assert forged.value.status == 422
    with pytest.raises(DriverHttpError) as truncated:
        await http.request(
            "PATCH",
            path,
            content=b'{"content":"partial"',
            headers={"content-type": "application/json"},
        )
    assert truncated.value.status == 422
    with pytest.raises(DriverHttpError) as unfiltered:
        await http.request("POST", f"{root}/list", body={"text": "unrelated"})
    assert unfiltered.value.status == 422
    assert "items" not in unfiltered.value.call.response
    assert await http.request("GET", path) == {**saved, **note, **origin}
    edited = await http.request("PATCH", path, body={"summary": "verified"})
    assert await http.request("POST", f"{root}/list", body=origin) == {
        "items": [{**edited, **origin, "summary": "verified"}]
    }


async def test_cold_session_rejects_malformed_resume_and_retains_its_history(
    probe: Probe,
) -> None:
    probe.register("probe/default", Turn.of(text="recorded"), Turn.of(text="resumed"))
    session = await probe.session(tools=["Read"])
    sid = session.session_id
    driver = probe.driver_required
    http = driver.http
    await session.chat("retain these notes")
    await session.watch.expect("done")
    before = (await session.get())["messages"]
    target = {"session_id": sid}
    # A branch picker may submit the full row in place of the selected UUID.
    anchor = (await session.branches())["targets"][0]
    await _reject_session_control(
        http, "fork", {"source_session_id": sid, "target_uuid": anchor}
    )
    await _reject_session_control(http, "rewind", {**target, "target_uuid": anchor})
    await _reject_session_control(http, "compact", {**target, "instruction": anchor})
    assert probe.requests.count("probe/default") == 1
    assert (await session.get())["messages"] == before

    await _reject_session_control(
        http, "update", {**target, "title": "discard", "tools": [False]}
    )
    await http.unsubscribe(sid, driver.client_id)
    assert (await http.release_session(sid))["released"] is True
    await _reject_session_control(http, "resume", {**target, "agent": {"tools": [{}]}})
    await _reject_session_control(http, "resume", {"agent": {"tools": []}})
    bad_name = "draft'\"\\\r\n\t\u202e\U000e0001.txt"
    with pytest.raises(DriverHttpError) as upload:
        await http.request(
            "POST",
            "/api/session/files",
            params={**target, "name": bad_name},
            content=b"discard",
        )
    assert upload.value.status == 400
    detail = upload.value.call.response["detail"]
    assert detail.startswith(
        r"""invalid file name: "draft'\"\\\r\n\t\u202e\U000e0001.txt" """
    ), detail
    assert set("\r\n\t\u202e\U000e0001").isdisjoint(detail)
    assert not (session.session_dir / "files").exists()
    (row,) = (await http.list_sessions())["sessions"]
    assert row["id"] == sid and row["status"] == "inactive"
    assert row["name"] == "retain these notes"
    frozen = await http.request(
        "POST", "/api/session/archive", body={**target, "archived": True}
    )
    assert frozen["changed"] is True
    with pytest.raises(DriverHttpError) as archived:
        await http.fork_session(sid, "current")
    assert archived.value.status == 404
    assert "session_id" not in archived.value.call.response
    assert not (await http.list_sessions())["sessions"]
    await http.request(
        "POST", "/api/session/archive", body={**target, "archived": False}
    )
    await http.request("POST", "/api/session/resume", body=target)
    assert (await session.get())["messages"] == before
    assert (await session.info())["tools"] == ["Read"]
    await http.subscribe(sid, driver.client_id)
    assert (await session.chat("continue")).data["result"] == "resumed"


async def test_invalid_scope_cannot_expand_session_usage_or_cancel_a_wake(
    probe: Probe,
) -> None:
    probe.register(
        "probe/default",
        Turn.of(text="child reply", usage=Usage(prompt_tokens=31, completion_tokens=4)),
    )
    parent = await probe.session()
    http = probe.driver_required.http
    created = await http.request(
        "POST",
        "/api/session/create",
        body={
            "parent_session_id": parent.session_id,
            "workspace": str(probe.workspace),
        },
    )
    child = await probe.driver_required.attach(created["session_id"])
    # A parent and child selected together are not a valid single-session address.
    selection = {"session_id": [parent.session_id, child.session_id]}
    with probe.provider.hold_first_content("probe/default") as started:
        await child.send("child work")
        await asyncio.wait_for(started.wait(), timeout=10)
        await _reject_session_control(http, "interrupt", selection)
        assert (await child.info())["status"] == "working"
    assert (await child.watch.expect("turn_result")).data["result"] == "child reply"
    await child.watch.expect("done")
    await http.unsubscribe(child.session_id, probe.driver_required.client_id)
    await _reject_session_control(http, "release", selection)
    assert (await child.info())["status"] == "idle"
    scope = {"group_by": "session", "session_id": parent.session_id, "since": "all"}
    with pytest.raises(DriverHttpError) as invalid_tree:
        await http.request("GET", "/api/usage", params={**scope, "tree": "all"})
    assert invalid_tree.value.status == 422
    assert "rows" not in invalid_tree.value.call.response
    with pytest.raises(DriverHttpError) as invalid_limit:
        await http.request(
            "GET", "/api/usage", params={**scope, "tree": True, "limit": 0}
        )
    assert invalid_limit.value.status == 422
    assert "rows" not in invalid_limit.value.call.response
    own = await http.request("GET", "/api/usage", params={**scope, "tree": False})
    tree = await http.request("GET", "/api/usage", params={**scope, "tree": True})
    assert own["totals"]["llm_calls"] == 0
    assert tree["totals"]["llm_calls"] == 1
    assert tree["totals"]["prompt_tokens"] == 31
    assert child.session_id in {row["key"] for row in tree["rows"]}

    wake = (
        await http.create_wake(
            kind="timer",
            target_session_id=child.session_id,
            spec="in:1h",
            prompt="child reminder",
        )
    )["wake"]
    with pytest.raises(DriverHttpError) as missing_id:
        await http.request(
            "POST", "/api/wake/cancel", body={"session_id": child.session_id}
        )
    assert missing_id.value.status == 422
    assert (await http.list_wakes())["wakes"] == [wake]
    assert (await http.cancel_wake(wake["id"]))["canceled"] is True
    with pytest.raises(DriverHttpError) as ambiguous:
        await http.request("GET", "/api/wake/list?all=yes&all=unknown")
    assert ambiguous.value.status == 422
    assert "wakes" not in ambiguous.value.call.response
    assert (await http.list_wakes())["wakes"] == []
    (finished,) = (await http.list_wakes(all=True))["wakes"]
    assert finished["id"] == wake["id"] and finished["state"] == "canceled"
