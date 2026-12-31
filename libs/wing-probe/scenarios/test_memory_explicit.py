"""Long-term memory round-trips through the gateway and model tools."""

from __future__ import annotations

import asyncio
import json
import sqlite3
from contextlib import closing

import pytest
from _metrics_helpers import scrape_metrics

from wing_probe import DriverHttp, DriverHttpError, Probe, ToolCall, Turn
from wing_probe.sqlite import read_only_connect

MEMORY = "/api/memory"
LIST = f"{MEMORY}/list"
SEARCH = f"{MEMORY}/search"
MODEL_A = "probe/memory-upstream-a"
MODEL_B = "probe/memory-upstream-b"
ADMIN_KEY = "probe-memory-admin"
RUNTIME_KEY = "probe-memory-tool-runtime"

pytestmark = pytest.mark.asyncio


@pytest.mark.probe_env(
    models=[{"id": "memory-a", "name": MODEL_A}, MODEL_B],
    env_overrides={"WING_MODEL_ID": "stale-id"},
)
async def test_memory_round_trip_and_frozen_tool_batch(probe: Probe) -> None:
    http = probe.driver_required.http
    human_note = {
        "summary": "Use --quartz-probe for exports",
        "content": "first line\n  QuartzBodyMarker",
    }
    human = await http.request("POST", MEMORY, body=human_note)
    assert set(human) == {"id", "source", "ts"}, human
    assert human["source"] == "explicit" and human["ts"]
    assert type(human["id"]) is int and human["id"] > 0
    query = await http.request("POST", SEARCH, body={"text": "QuartzBodyMarker"})
    assert query == {"items": [{**human, "summary": human_note["summary"]}]}

    agent_note = {
        "summary": "Use --amethyst-probe for imports",
        "content": "agent line\n  preserved indentation",
    }
    workspace_b = probe.workspace / "other"
    workspace_b.mkdir()
    command = 'cd / && printf "%s\\n" "$WING_SESSION_ID" "$WING_MODEL_ID" "$WING_MODEL_NAME" "$WING_WORKSPACE"'
    probe.register(
        MODEL_A,
        Turn.of(
            text="Checking memory.",
            tool_calls=[
                ToolCall("MemoryQuery", {"text": "--quartz-probe"}),
                ToolCall("MemoryWrite", {"action": "create", **agent_note}),
                ToolCall("Bash", {"command": command}),
            ],
        ),
    )
    probe.register(MODEL_B, Turn.of(text="checked"), Turn.of(text="ordinary chat"))
    session = await probe.session(
        model="memory-a", tools=["MemoryQuery", "MemoryWrite", "Bash"], yolo=True
    )
    with probe.provider.hold_first_content(MODEL_A) as reached:
        await session.send("Test the memory tools.")
        await asyncio.wait_for(reached.wait(), timeout=10)
        assert await http.request(
            "POST",
            "/api/session/update",
            body={
                "session_id": session.session_id,
                "model_id": MODEL_B,
                "workspace": str(workspace_b),
            },
        ) == {"ok": True}
    assert (await session.watch.expect("turn_result")).data["result"] == "checked"
    results = {
        event.data["tool_name"]: event.data
        for event in session.watch.events("tool_call_result")
    }
    assert set(results) == {"MemoryQuery", "MemoryWrite", "Bash"}, results
    assert all(data["tool_success"] is True for data in results.values()), results
    recalled = results["MemoryQuery"]["tool_result"]
    assert f"[{human['id']}]" in recalled and human_note["summary"] in recalled, (
        recalled
    )
    assert "QuartzBodyMarker" not in recalled, recalled
    bash_stdout = results["Bash"]["tool_result"].splitlines()[1:]
    assert bash_stdout == [
        session.session_id,
        "memory-a",
        MODEL_A,
        str(probe.workspace),
    ], bash_stdout
    assert (await session.info())["model"] == MODEL_B

    saved = await http.request("POST", SEARCH, body={"text": "--amethyst-probe"})
    (agent,) = saved["items"]
    assert set(agent) == {
        "id",
        "source",
        "ts",
        "session_id",
        "model_name",
        "workspace",
        "summary",
    }, agent
    assert results["MemoryWrite"]["tool_result"] == f"Created {agent['id']}"
    assert agent["source"] == "explicit" and agent["session_id"] == session.session_id
    assert agent["summary"] == agent_note["summary"]
    with closing(
        read_only_connect(probe.env.wing_home / "core/memory/memory.db")
    ) as db:
        rows = db.execute(
            "SELECT id, session_id, model_name, workspace FROM memory_documents WHERE id IN (?, ?)",
            (human["id"], agent["id"]),
        )
        assert {row["id"]: tuple(row)[1:] for row in rows} == {
            human["id"]: (None, None, None),
            agent["id"]: (session.session_id, MODEL_A, str(probe.workspace)),
        }

    ordinary = await probe.session(model=MODEL_B, tools=[])
    assert (await ordinary.chat("What do you know about exports?")).data[
        "result"
    ] == "ordinary chat"
    context = probe.context(MODEL_B, 1)
    assert context.tool_names == []
    assert all(
        value not in json.dumps(context.body)
        for value in (
            human_note["summary"],
            agent_note["summary"],
            "QuartzBodyMarker",
        )
    )

    assert not probe.check_invariants()
    await probe.restart_gateway()
    http = probe.driver_required.http
    assert await http.request("GET", f"{MEMORY}/{agent['id']}") == {
        **agent,
        "content": agent_note["content"],
    }
    assert await http.request("GET", f"{MEMORY}/{human['id']}") == {
        **human,
        **human_note,
    }


@pytest.mark.probe_env(
    auth={
        "enabled": True,
        "keys": [{"key": ADMIN_KEY}, {"key": RUNTIME_KEY, "role": "tool_runtime"}],
    },
    api_key=ADMIN_KEY,
)
async def test_memory_http_guards_and_caller_errors(probe: Probe) -> None:
    note = {
        "summary": "Use --garnet-probe",
        "content": "Evidence retained. 回忆可核对。",
    }
    for key, status in ((None, 401), ("incorrect-probe-key", 401), (RUNTIME_KEY, 403)):
        client = DriverHttp(probe.env.gateway_url, key)
        try:
            for path, body in ((MEMORY, note), (SEARCH, {"text": "--garnet-probe"})):
                with pytest.raises(DriverHttpError) as denied:
                    await client.request("POST", path, body=body)
                assert denied.value.status == status, denied.value
        finally:
            await client.close()

    browser_origin = "http://localhost:5173"
    with_no_key = DriverHttp(probe.env.gateway_url)
    try:
        for method in ("PATCH", "DELETE"):
            call, _ = await with_no_key.request_raw(
                "OPTIONS",
                f"{MEMORY}/1",
                headers={
                    "Origin": browser_origin,
                    "Access-Control-Request-Method": method,
                    "Access-Control-Request-Headers": "x-api-key, content-type",
                },
            )
            assert call.status == 200
            assert (
                call.response_headers["access-control-allow-origin"] == browser_origin
            )
            assert method in call.response_headers["access-control-allow-methods"]
            with pytest.raises(DriverHttpError) as denied:
                await with_no_key.request(
                    method, f"{MEMORY}/1", headers={"Origin": browser_origin}
                )
            assert denied.value.status == 401
    finally:
        await with_no_key.close()

    http = probe.driver_required.http
    assert await http.request("POST", SEARCH, body={"text": "--garnet-probe"}) == {
        "items": []
    }
    cases = [
        (MEMORY, {**note, "source": "trace"}, 422, "extra inputs"),
        (MEMORY, {**note, "origin": {"session_id": "writer"}}, 422, "field required"),
        (MEMORY, {**note, "summary": " "}, 400, "summary"),
        (MEMORY, {**note, "summary": "记" * 241}, 400, "summary"),
        (MEMORY, {**note, "content": "a\x00b"}, 400, "content"),
        (
            MEMORY,
            {**note, "origin": {"session_id": "bad/id", "model_name": "probe"}},
            400,
            "session_id",
        ),
        (SEARCH, {}, 422, "field required"),
        (SEARCH, {"text": "garnet", "id": 1}, 422, "extra inputs"),
        (SEARCH, {"text": " "}, 400, "nonblank"),
        (LIST, {"limit": 0}, 400, "limit"),
        (LIST, {"limit": 101}, 400, "limit"),
        (LIST, {"limit": True}, 422, "valid integer"),
        (LIST, {"offset": -1}, 400, "offset"),
        (LIST, {"sources": []}, 400, "sources"),
        (LIST, {"sources": ["unknown"]}, 400, "sources must contain"),
        (LIST, {"sources": [1]}, 422, "valid string"),
        (LIST, {"limit": None}, 422, "omit unused fields"),
        (SEARCH, {"text": "garnet", "limit": "5"}, 422, "valid integer"),
    ]
    for path, body, status, detail in cases:
        with pytest.raises(DriverHttpError) as rejected:
            await http.request("POST", path, body=body)
        error = rejected.value.call.response
        assert rejected.value.status == status, rejected.value
        assert error["error"] and detail in str(error["detail"]).lower(), error
    assert await http.request("POST", SEARCH, body={"text": "--garnet-probe"}) == {
        "items": []
    }

    origin = {
        "session_id": "http-writer",
        "model_name": "PrivateModelMarker",
        "workspace": "/private/WorkspaceMarker",
    }
    first, second = [
        await http.request("POST", MEMORY, body={**note, "origin": origin})
        for _ in range(2)
    ]
    assert first["id"] != second["id"]
    with pytest.raises(DriverHttpError) as single_han:
        await http.request("POST", SEARCH, body={"text": "忆"})
    assert single_han.value.status == 400, single_han.value
    assert single_han.value.call.response == {
        "error": "bad_request",
        "detail": "Use a more specific search term or shorten the memory query.",
    }
    two_han = await http.request("POST", SEARCH, body={"text": "回忆"})
    assert {hit["id"] for hit in two_han["items"]} == {first["id"], second["id"]}
    assert await http.request("GET", f"{MEMORY}/{first['id']}") == {**first, **note}
    queried = await http.request("POST", SEARCH, body={"text": "--garnet-probe"})
    assert {hit["id"]: hit for hit in queried["items"]} == {
        receipt["id"]: {**receipt, "summary": note["summary"]}
        for receipt in (first, second)
    }
    assert all(
        set(row) == {"id", "source", "session_id", "model_name", "workspace", "ts"}
        and row["session_id"] == "http-writer"
        for row in (first, second)
    ), (first, second)
    for marker in ("PrivateModelMarker", "WorkspaceMarker"):
        assert await http.request("POST", SEARCH, body={"text": marker}) == {
            "items": []
        }


@pytest.mark.probe_env(pre_start_dirs=["core/memory/memory.db"])
async def test_memory_store_failure_leaves_chat_available(probe: Probe) -> None:
    for path, body in (
        (MEMORY, {"summary": "note", "content": "text"}),
        (SEARCH, {"text": "note"}),
    ):
        with pytest.raises(DriverHttpError) as unavailable:
            await probe.driver_required.http.request("POST", path, body=body)
        assert unavailable.value.status == 503, unavailable.value
        assert unavailable.value.call.response["detail"], unavailable.value
    probe.register(
        "probe/default",
        Turn.of(tool_calls=[ToolCall("MemoryQuery", {})]),
        Turn.of(text="chat still works"),
    )
    session = await probe.session(tools=["MemoryQuery"])
    assert (await session.chat("Try reading memory.")).data[
        "result"
    ] == "chat still works"
    (result,) = session.watch.events("tool_call_result")
    assert result.data["tool_success"] is False
    (notice,) = session.watch.events(
        "notice", where={"message": result.data["tool_result"]}
    )
    assert notice.data["level"] == "warning"
    assert result.data["tool_result"] == "Memory storage is unavailable."


async def test_memory_writer_lock_reports_that_write_did_not_commit(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    note = {"summary": "Use --spinel-probe", "content": "Stable evidence."}
    saved = await http.request("POST", MEMORY, body=note)
    path = probe.env.wing_home / "core/memory/memory.db"
    blocked = {
        "summary": "Use --blocked-spinel",
        "content": "Waiting for the writer.",
    }
    with closing(sqlite3.connect(f"{path.as_uri()}?mode=rw", uri=True)) as db:
        db.execute("BEGIN IMMEDIATE")
        with pytest.raises(DriverHttpError) as failure:
            await http.request("POST", MEMORY, body=blocked)
        assert failure.value.status == 503, failure.value
        assert failure.value.call.response == {
            "error": "memory_busy",
            "detail": "Memory storage is busy. This write did not commit. Retry shortly.",
        }
        assert await http.request("GET", f"{MEMORY}/{saved['id']}") == {**saved, **note}
    assert await http.request("POST", SEARCH, body={"text": "--blocked-spinel"}) == {
        "items": []
    }
    retry = await http.request("POST", MEMORY, body=blocked)
    assert await http.request("GET", f"{MEMORY}/{retry['id']}") == {**retry, **blocked}


@pytest.mark.probe_env(models=[MODEL_A])
async def test_filtered_pages_and_cross_session_mutations_count_public_reads(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    writer = await probe.session(model=MODEL_A)
    origin = {
        "session_id": writer.session_id,
        "model_name": MODEL_A,
        "workspace": "/memo/Project",
    }
    original = {"summary": "Shared archive policy", "content": "cobaltoriginal"}
    duplicate = {"summary": "Redundant archive policy", "content": "quartzduplicate"}
    first = await http.request("POST", MEMORY, body={**original, "origin": origin})
    second = await http.request("POST", MEMORY, body={**duplicate, "origin": origin})
    filters = {"sources": ["explicit", "dream"], **origin}
    other = await http.request(
        "POST",
        MEMORY,
        body={**duplicate, "origin": {**origin, "workspace": "/memo/project"}},
    )
    before = await scrape_metrics(http)

    page = await http.request("POST", LIST, body={**filters, "limit": 1})
    assert page == {
        "items": [{**second, "summary": duplicate["summary"]}],
        "next_offset": 1,
    }
    assert await http.request(
        "POST", LIST, body={**filters, "limit": 1, "offset": page["next_offset"]}
    ) == {"items": [{**first, "summary": original["summary"]}]}
    assert await http.request(
        "POST", LIST, body={**filters, "limit": 100, "offset": 2}
    ) == {"items": []}
    assert await http.request(
        "POST", LIST, body={**filters, "since": second["ts"]}
    ) == {"items": [{**second, "summary": duplicate["summary"]}]}
    after_list = await scrape_metrics(http)
    assert (
        after_list.value("wing_memory_hits_total", source="explicit")
        - before.value("wing_memory_hits_total", source="explicit")
        == 3
    )

    new_content = "amethystcorrected"
    probe.register(
        MODEL_A,
        Turn.of(
            tool_calls=[
                ToolCall(
                    "MemoryQuery", {"workspacee": "/no-match"}, id="unknown-filter"
                ),
                ToolCall(
                    "MemoryQuery",
                    {"id": first["id"], "workspacee": "/no-match"},
                    id="unknown-detail",
                ),
                ToolCall(
                    "MemoryWrite",
                    {"action": "delete", "id": second["id"], "workspace": "/no-match"},
                    id="unknown-delete",
                ),
            ]
        ),
        Turn.of(text="parameters rejected"),
        Turn.of(
            tool_calls=[
                ToolCall("MemoryQuery", {**filters, "limit": 1}, id="page"),
                ToolCall("MemoryQuery", {"id": first["id"]}, id="detail"),
            ]
        ),
        Turn.of(
            tool_calls=[
                ToolCall(
                    "MemoryWrite",
                    {"action": "update", "id": first["id"], "content": new_content},
                    id="update",
                ),
                ToolCall(
                    "MemoryWrite", {"action": "delete", "id": second["id"]}, id="delete"
                ),
            ]
        ),
        Turn.of(text="archived"),
    )
    reader = await probe.session(model=MODEL_A, tools=["MemoryQuery", "MemoryWrite"])
    assert reader.session_id != writer.session_id
    assert (await reader.chat("Try arguments outside the tool schema.")).data[
        "result"
    ] == "parameters rejected"
    for tool_call_id in ("unknown-filter", "unknown-detail", "unknown-delete"):
        (rejected,) = reader.watch.events(
            "tool_call_result", where={"tool_call_id": tool_call_id}
        )
        assert rejected.data["tool_success"] is False
        assert "Unknown argument 'workspace" in rejected.data["tool_result"]
    assert await http.request("GET", f"{MEMORY}/{second['id']}") == {
        **second,
        **duplicate,
    }
    assert (await reader.chat("Find and maintain the archive policy.")).data[
        "result"
    ] == "archived"
    results = {
        call.data["tool_call_id"]: call.data
        for call in reader.watch.events("tool_call_result")
    }
    assert all(
        results[key]["tool_success"] for key in ("page", "detail", "update", "delete")
    ), results
    assert results["page"]["tool_result"].splitlines() == [
        "1 条 · next_offset=1",
        f"[{second['id']}] explicit {second['ts'][:10]}  {duplicate['summary']}",
    ]
    assert f"session_id={writer.session_id}" in results["detail"]["tool_result"]
    assert results["detail"]["tool_result"].endswith(original["content"])
    assert results["update"]["tool_result"] == f"Updated {first['id']}"
    assert results["delete"]["tool_result"] == f"Deleted {second['id']}"

    first_path = f"{MEMORY}/{first['id']}"
    new_summary = "Revised archive policy"
    updated = await http.request("PATCH", first_path, body={"summary": new_summary})
    assert updated == {**first, "updated_at": updated["updated_at"]}
    assert await http.request("GET", first_path) == {
        **updated,
        "summary": new_summary,
        "content": new_content,
    }
    assert await http.request("DELETE", f"{MEMORY}/{other['id']}") == {
        "id": other["id"]
    }
    for method in ("GET", "DELETE"):
        with pytest.raises(DriverHttpError) as missing:
            await http.request(method, f"{MEMORY}/{second['id']}")
        assert missing.value.status == 404
    for term in (original["content"], duplicate["content"]):
        assert await http.request("POST", SEARCH, body={**filters, "text": term}) == {
            "items": []
        }
    new_hits = await http.request("POST", SEARCH, body={**filters, "text": new_content})
    (hit,) = new_hits["items"]
    assert hit == {**updated, "summary": new_summary}
    after = await scrape_metrics(http)
    for source, hits, reads in (("explicit", 5, 3), ("dream", 0, 0), ("trace", 0, 0)):
        for name, delta in (
            ("wing_memory_hits_total", hits),
            ("wing_memory_reads_total", reads),
        ):
            assert (
                after.value(name, source=source) - before.value(name, source=source)
                == delta
            )


async def test_old_database_reports_recovery_through_http_and_builtin(
    probe: Probe,
) -> None:
    path = probe.env.wing_home / "core/memory/memory.db"
    path.parent.mkdir(parents=True, exist_ok=True)
    with closing(sqlite3.connect(path)) as db:
        db.execute(
            "CREATE TABLE memory_documents (rowid INTEGER PRIMARY KEY, id TEXT NOT NULL UNIQUE)"
        )
        db.execute("INSERT INTO memory_documents(id) VALUES ('m_old_note')")
        db.commit()
    http = probe.driver_required.http
    with pytest.raises(DriverHttpError) as incompatible:
        await http.request("POST", LIST, body={})
    assert incompatible.value.status == 503
    assert incompatible.value.call.response["error"] == "memory_schema_error"
    detail = incompatible.value.call.response["detail"]
    assert "Stop the gateway, back up the entire memory database directory" in detail
    assert "move the old database and its sidecars" in detail

    probe.register(
        "probe/default",
        Turn.of(tool_calls=[ToolCall("MemoryQuery", {}, id="old-library")]),
        Turn.of(text="recovery displayed"),
    )
    session = await probe.session(tools=["MemoryQuery"])
    assert (await session.chat("List saved notes.")).data[
        "result"
    ] == "recovery displayed"
    (result,) = session.watch.events("tool_call_result")
    assert result.data["tool_success"] is False
    assert result.data["tool_result"] == detail
    (notice,) = session.watch.events("notice", where={"message": detail})
    assert notice.data["level"] == "warning"
    with closing(read_only_connect(path)) as db:
        assert [row["id"] for row in db.execute("SELECT id FROM memory_documents")] == [
            "m_old_note"
        ]
