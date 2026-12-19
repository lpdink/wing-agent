"""Long-term memory round-trips through the gateway and model tools."""

from __future__ import annotations

import asyncio
import json
import sqlite3
from contextlib import closing

import pytest

from wing_probe import DriverHttp, DriverHttpError, Probe, ToolCall, Turn
from wing_probe.sqlite import read_only_connect

SAVE = "/api/memory/save"
QUERY = "/api/memory/query"
MODEL_A = "probe/memory-upstream-a"
MODEL_B = "probe/memory-upstream-b"
ADMIN_KEY = "probe-memory-admin"
RUNTIME_KEY = "probe-memory-tool-runtime"

pytestmark = pytest.mark.asyncio


@pytest.mark.probe_env(models=[{"id": "memory-a", "name": MODEL_A}, MODEL_B])
async def test_memory_round_trip_and_frozen_tool_batch(probe: Probe) -> None:
    http = probe.driver_required.http
    human_note = {
        "summary": "Use --quartz-probe for exports",
        "content": "first line\n  QuartzBodyMarker",
    }
    human = await http.request("POST", SAVE, body=human_note)
    assert set(human) == {"id", "source", "ts"}, human
    assert human["source"] == "explicit" and human["ts"]
    query = await http.request("POST", QUERY, body={"text": "QuartzBodyMarker"})
    assert query == {"items": [{**human, "summary": human_note["summary"]}]}

    agent_note = {
        "summary": "Use --amethyst-probe for imports",
        "content": "agent line\n  preserved indentation",
    }
    workspace_b = probe.workspace / "other"
    workspace_b.mkdir()
    command = 'cd / && printf "%s\\n%s\\n%s\\n" "$WING_SESSION_ID" "$WING_MODEL_NAME" "$WING_WORKSPACE"'
    probe.register(
        MODEL_A,
        Turn.of(
            text="Checking memory.",
            tool_calls=[
                ToolCall("MemoryQuery", {"text": "--quartz-probe"}),
                ToolCall("MemorySave", agent_note),
                ToolCall("Bash", {"command": command}),
            ],
        ),
    )
    probe.register(MODEL_B, Turn.of(text="checked"), Turn.of(text="ordinary chat"))
    session = await probe.session(
        model="memory-a", tools=["MemoryQuery", "MemorySave", "Bash"], yolo=True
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
    assert set(results) == {"MemoryQuery", "MemorySave", "Bash"}, results
    assert all(data["tool_success"] is True for data in results.values()), results
    recalled = results["MemoryQuery"]["tool_result"]
    assert human["id"] in recalled and human_note["summary"] in recalled, recalled
    assert "QuartzBodyMarker" not in recalled, recalled
    bash_stdout = results["Bash"]["tool_result"].splitlines()[1:]
    assert bash_stdout == [session.session_id, MODEL_A, str(probe.workspace)], (
        bash_stdout
    )
    assert (await session.info())["model"] == MODEL_B

    saved = await http.request("POST", QUERY, body={"text": "--amethyst-probe"})
    (agent,) = saved["items"]
    assert set(agent) == {"id", "source", "ts", "session_id", "summary"}, agent
    assert agent["id"] in results["MemorySave"]["tool_result"]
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
            human["id"],
            agent["id"],
            human_note["summary"],
            agent_note["summary"],
            "QuartzBodyMarker",
        )
    )

    assert not probe.check_invariants()
    await probe.restart_gateway()
    http = probe.driver_required.http
    assert await http.request("POST", QUERY, body={"id": agent["id"]}) == {
        "items": [{**agent, "content": agent_note["content"]}]
    }
    assert await http.request("POST", QUERY, body={"id": human["id"]}) == {
        "items": [{**human, **human_note}]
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
            for path, body in ((SAVE, note), (QUERY, {"text": "--garnet-probe"})):
                with pytest.raises(DriverHttpError) as denied:
                    await client.request("POST", path, body=body)
                assert denied.value.status == status, denied.value
        finally:
            await client.close()

    http = probe.driver_required.http
    assert await http.request("POST", QUERY, body={"text": "--garnet-probe"}) == {
        "items": []
    }
    cases = [
        (SAVE, {**note, "source": "trace"}, 422, "extra inputs"),
        (SAVE, {**note, "origin": {"session_id": "writer"}}, 422, "field required"),
        (SAVE, {**note, "summary": " "}, 400, "summary"),
        (SAVE, {**note, "summary": "记" * 241}, 400, "summary"),
        (SAVE, {**note, "content": "a\x00b"}, 400, "content"),
        (
            SAVE,
            {**note, "origin": {"session_id": "bad/id", "model_name": "probe"}},
            400,
            "session_id",
        ),
        (QUERY, {}, 400, "either text or id"),
        (QUERY, {"text": "garnet", "id": "m_unknown"}, 400, "either text or id"),
        (QUERY, {"text": "garnet", "limit": "5"}, 422, "valid integer"),
        (QUERY, {"text": "garnet", "limit": 11}, 400, "limit"),
        (QUERY, {"id": "m_unknown"}, 404, "not found"),
    ]
    for path, body, status, detail in cases:
        with pytest.raises(DriverHttpError) as rejected:
            await http.request("POST", path, body=body)
        error = rejected.value.call.response
        assert rejected.value.status == status, rejected.value
        assert error["error"] and detail in str(error["detail"]).lower(), error
    assert await http.request("POST", QUERY, body={"text": "--garnet-probe"}) == {
        "items": []
    }

    origin = {
        "session_id": "http-writer",
        "model_name": "PrivateModelMarker",
        "workspace": "/private/WorkspaceMarker",
    }
    first, second = [
        await http.request("POST", SAVE, body={**note, "origin": origin})
        for _ in range(2)
    ]
    assert first["id"] != second["id"]
    with pytest.raises(DriverHttpError) as single_han:
        await http.request("POST", QUERY, body={"text": "忆"})
    assert single_han.value.status == 400, single_han.value
    assert single_han.value.call.response == {
        "error": "bad_request",
        "detail": "Use a more specific search term or shorten the memory query.",
    }
    two_han = await http.request("POST", QUERY, body={"text": "回忆"})
    assert {hit["id"] for hit in two_han["items"]} == {first["id"], second["id"]}
    assert await http.request("POST", QUERY, body={"id": first["id"]}) == {
        "items": [{**first, **note}]
    }
    queried = await http.request("POST", QUERY, body={"text": "--garnet-probe"})
    assert {hit["id"]: hit for hit in queried["items"]} == {
        receipt["id"]: {**receipt, "summary": note["summary"]}
        for receipt in (first, second)
    }
    assert all(
        set(row) == {"id", "source", "session_id", "ts"}
        and row["session_id"] == "http-writer"
        for row in (first, second)
    ), (first, second)
    for marker in ("PrivateModelMarker", "WorkspaceMarker"):
        assert await http.request("POST", QUERY, body={"text": marker}) == {"items": []}


@pytest.mark.probe_env(pre_start_dirs=["core/memory/memory.db"])
async def test_memory_store_failure_leaves_chat_available(probe: Probe) -> None:
    for path, body in (
        (SAVE, {"summary": "note", "content": "text"}),
        (QUERY, {"text": "note"}),
    ):
        with pytest.raises(DriverHttpError) as unavailable:
            await probe.driver_required.http.request("POST", path, body=body)
        assert unavailable.value.status == 503, unavailable.value
        assert unavailable.value.call.response["detail"], unavailable.value
    probe.register("probe/default", Turn.of(text="chat still works"))
    session = await probe.session()
    assert (await session.chat("normal turn")).data["result"] == "chat still works"


async def test_memory_writer_lock_reports_that_save_did_not_commit(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    note = {"summary": "Use --spinel-probe", "content": "Stable evidence."}
    saved = await http.request("POST", SAVE, body=note)
    path = probe.env.wing_home / "core/memory/memory.db"
    blocked = {
        "summary": "Use --blocked-spinel",
        "content": "Waiting for the writer.",
    }
    with closing(sqlite3.connect(f"{path.as_uri()}?mode=rw", uri=True)) as db:
        db.execute("BEGIN IMMEDIATE")
        with pytest.raises(DriverHttpError) as failure:
            await http.request("POST", SAVE, body=blocked)
        assert failure.value.status == 503, failure.value
        assert failure.value.call.response == {
            "error": "memory_busy",
            "detail": "Memory storage is busy. This save did not commit. Retry shortly.",
        }
        assert await http.request("POST", QUERY, body={"id": saved["id"]}) == {
            "items": [{**saved, **note}]
        }
    assert await http.request("POST", QUERY, body={"text": "--blocked-spinel"}) == {
        "items": []
    }
    retry = await http.request("POST", SAVE, body=blocked)
    assert await http.request("POST", QUERY, body={"id": retry["id"]}) == {
        "items": [{**retry, **blocked}]
    }
