"""Public memory diagnostics and tool declarations on an isolated gateway."""

from __future__ import annotations

import asyncio
import gzip
from typing import Any

import pytest

from wing_probe import DriverHttpError, Probe, ToolCall, Turn

MEMORY = "/api/memory"
MODEL = "probe/default"
READER_MODEL = "probe/memory-trace-repair-reader"
MISSING_ID = 9_223_372_036_854_775_807

pytestmark = pytest.mark.asyncio


async def _search(probe: Probe, text: str) -> dict[str, Any]:
    return await probe.driver_required.http.request(
        "POST", f"{MEMORY}/search", body={"text": text, "sources": ["trace"]}
    )


async def _wait_for_trace(
    probe: Probe, token: str, *, paused_session: str | None = None
) -> dict[str, Any]:
    page: dict[str, Any] = {}
    try:
        async with asyncio.timeout(45):
            while True:
                page = await _search(probe, token)
                if paused_session is None and page["items"]:
                    return page
                if not page["items"] and any(
                    paused_session in warning and "已暂停" in warning
                    for warning in page.get("warnings", [])
                    if paused_session is not None
                ):
                    return page
                await asyncio.sleep(0.2)
    except TimeoutError:
        pytest.fail(f"trace {token!r} did not settle for {paused_session=}: {page}")


async def _pause_live(probe: Probe, token: str) -> tuple[str, int]:
    session = await probe.session()
    await session.chat(token)
    (hit,) = (await _wait_for_trace(probe, token))["items"]
    history = probe.env.sessions_path / session.session_id / "history.jsonl"
    original = history.read_bytes()
    changed = original.replace(token.encode(), b"--rewritten-live-trace")
    assert changed != original
    replacement = history.with_suffix(".replacement")
    replacement.write_bytes(changed)
    replacement.replace(history)
    await _wait_for_trace(probe, token, paused_session=session.session_id)
    return session.session_id, hit["id"]


async def _pause_archive(probe: Probe, token: str) -> tuple[str, int]:
    session = await probe.session()
    await session.chat(token)
    driver = probe.driver_required
    http = driver.http
    await http.unsubscribe(session.session_id, driver.client_id)
    result = await http.request(
        "POST",
        "/api/session/archive",
        body={"session_id": session.session_id, "archived": True},
    )
    assert result["archived"] and result["changed"], result
    (hit,) = (await _wait_for_trace(probe, token))["items"]
    assert hit["session_id"] == session.session_id

    archived = probe.env.sessions_path / ".archive" / session.session_id
    history = archived / "history.jsonl"
    compressed = not history.exists()
    if compressed:
        history = history.with_suffix(".jsonl.gz")
    data = history.read_bytes()
    original = gzip.decompress(data) if compressed else data
    changed = original.replace(token.encode(), b"--rewritten-trace")
    assert changed != original
    replacement = history.with_suffix(".replacement")
    replacement.write_bytes(gzip.compress(changed) if compressed else changed)
    replacement.replace(history)
    await _wait_for_trace(probe, token, paused_session=session.session_id)
    return session.session_id, hit["id"]


@pytest.mark.probe_env(models=[READER_MODEL])
async def test_paused_trace_warnings_cover_both_history_roots(probe: Probe) -> None:
    original = probe.env.config_path.read_text(encoding="utf-8")
    probe.env.config_text = f"{original}\nmemory:\n  index_history: true\n"
    await probe.restart_gateway()

    probe.register(
        MODEL,
        Turn.of(text="Archived trace evidence."),
        Turn.of(text="Current root evidence."),
    )
    foreign_token = "--foreign-axinite"
    foreign_session, foreign_id = await _pause_archive(probe, foreign_token)
    probe.env.sessions_path = probe.env.sessions_path.with_name("local-trace-history")
    await probe.restart_gateway()

    probe.register(
        READER_MODEL,
        Turn.of(tool_calls=[ToolCall("MemoryQuery", {"id": foreign_id})]),
        Turn.of(text="Checked the trace status."),
    )
    local_session, local_id = await _pause_archive(probe, "--local-axinite")
    http = probe.driver_required.http
    page = await http.request(
        "POST",
        f"{MEMORY}/list",
        body={"sources": ["trace"], "session_id": foreign_session},
    )
    hidden_responses = []
    for id in (foreign_id, local_id, MISSING_ID):
        with pytest.raises(DriverHttpError) as missing:
            await http.request("GET", f"{MEMORY}/{id}")
        assert missing.value.status == 404
        hidden_responses.append(missing.value.call.response)

    assert page["items"] == [] and "next_offset" not in page
    warnings = page["warnings"]
    store_warnings = [warning for warning in warnings if "已失效并暂停" in warning]
    assert len(store_warnings) == 1, (warnings, hidden_responses)
    (store_warning,) = store_warnings
    assert "记忆库" in store_warning and "重建轨迹索引" in store_warning
    assert any(
        "当前历史根" in warning and local_session in warning for warning in warnings
    ), warnings
    assert all(foreign_session not in warning for warning in warnings), warnings
    search_page = await _search(probe, foreign_token)
    assert search_page["items"] == [] and "next_offset" not in search_page
    assert store_warning in search_page["warnings"]
    assert await http.request(
        "POST", f"{MEMORY}/list", body={"sources": ["explicit", "dream"]}
    ) == {"items": []}

    for response in hidden_responses:
        assert response == {
            "error": "not_found",
            "detail": f"Memory not found. {store_warning}",
        }

    reader = await probe.session(model=READER_MODEL, tools=["MemoryQuery"])
    await reader.chat("Read the saved evidence by ID.")
    (result,) = reader.watch.events("tool_call_result")
    assert result.data["tool_success"] is False
    assert result.data["tool_result"] == f"Memory not found. {store_warning}"


@pytest.mark.probe_env(models=[READER_MODEL])
async def test_trace_doctor_and_repair_are_confirmed_and_scoped(probe: Probe) -> None:
    original = probe.env.config_path.read_text(encoding="utf-8")
    probe.env.config_text = f"{original}\nmemory:\n  index_history: true\n"
    await probe.restart_gateway()
    http = probe.driver_required.http

    explicit = await http.request(
        "POST", MEMORY, body={"summary": "Keep this note", "content": "explicit-safe"}
    )
    live_session, live_id = await _pause_live(probe, "--live-doctor-token")
    archived_session, archived_id = await _pause_archive(
        probe, "--archived-doctor-token"
    )

    live_status = await http.request(
        "GET", f"{MEMORY}/status?source=trace&session_id={live_session}"
    )
    archived_status = await http.request(
        "GET", f"{MEMORY}/status?source=trace&session_id={archived_session}"
    )
    assert live_status["items"][0]["state"] == "paused", live_status
    assert archived_status["items"][0]["state"] == "paused", archived_status
    assert live_status["items"][0]["source_exists"]
    assert archived_status["items"][0]["source_exists"]
    assert live_id != archived_id

    all_status = await http.request("GET", f"{MEMORY}/status?source=trace&limit=100")
    assert {item["session_id"] for item in all_status["items"]} >= {
        live_session,
        archived_session,
    }
    root = live_status["items"][0]["history_root"]
    rows_before = live_status["items"][0]["indexed_segments"]
    dry_run = await http.request(
        "POST",
        f"{MEMORY}/trace/repair",
        body={"history_root": root, "session_id": live_session},
    )
    assert dry_run["requires_confirmation"] and not dry_run["executed"]
    unchanged = await http.request(
        "GET", f"{MEMORY}/status?source=trace&session_id={live_session}"
    )
    assert unchanged["items"][0]["indexed_segments"] == rows_before

    with pytest.raises(DriverHttpError) as wrong_root:
        await http.request(
            "POST",
            f"{MEMORY}/trace/repair",
            body={
                "history_root": str(probe.env.sessions_path / "wrong-root"),
                "session_id": live_session,
                "confirm": True,
                "dry_run": False,
            },
        )
    assert wrong_root.value.status == 400
    assert wrong_root.value.call.response["error"] == "memory_trace_root_mismatch"

    confirmed = await http.request(
        "POST",
        f"{MEMORY}/trace/repair",
        body={
            "history_root": root,
            "session_id": live_session,
            "confirm": True,
            "dry_run": False,
        },
    )
    assert confirmed["executed"] and confirmed["queued"]
    assert confirmed["trace_rows_deleted"] == rows_before
    assert confirmed["cursor_deleted"]
    try:
        duplicate = await http.request(
            "POST",
            f"{MEMORY}/trace/repair",
            body={
                "history_root": root,
                "session_id": live_session,
                "confirm": True,
                "dry_run": False,
            },
        )
    except DriverHttpError as error:
        assert error.status == 503
        assert error.call.response["error"] == "memory_trace_repair_busy"
    else:
        assert duplicate["executed"] and duplicate["queued"]
    await _wait_for_trace(probe, "--rewritten-live-trace")
    repaired = await http.request(
        "GET", f"{MEMORY}/status?source=trace&session_id={live_session}"
    )
    assert repaired["items"][0]["state"] == "healthy", repaired
    assert repaired["items"][0]["source_exists"]
    assert await http.request("GET", f"{MEMORY}/{explicit['id']}") == {
        **explicit,
        "summary": "Keep this note",
        "content": "explicit-safe",
    }

    with pytest.raises(DriverHttpError) as missing:
        await http.request(
            "GET", f"{MEMORY}/status?source=trace&session_id=20260101-000000-ffffffff"
        )
    assert missing.value.status == 404
    assert missing.value.call.response["error"] == "memory_trace_source_not_found"


async def test_memory_tools_declare_their_argument_constraints(probe: Probe) -> None:
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[
                ToolCall("MemoryQuery", {"unknown": True}, id="query-extra"),
                ToolCall(
                    "MemoryWrite",
                    {"action": "delete", "id": 1, "unknown": True},
                    id="write-extra",
                ),
            ]
        ),
        Turn.of(text="Checked the argument errors."),
    )
    session = await probe.session(tools=["MemoryQuery", "MemoryWrite", "Bash"])
    await session.chat("Check the memory tool arguments.")
    schemas = {
        tool["function"]["name"]: tool["function"]["parameters"]
        for tool in probe.request(MODEL).body["tools"]
    }
    assert schemas["MemoryQuery"]["required"] == []
    assert schemas["MemoryWrite"]["required"] == ["action"]
    assert schemas["MemoryQuery"]["additionalProperties"] is False
    assert schemas["MemoryWrite"]["additionalProperties"] is False
    assert "additionalProperties" not in schemas["Bash"]
    results = session.watch.events("tool_call_result")
    assert len(results) == 2
    for result in results:
        assert result.data["tool_success"] is False
        assert "Unknown argument 'unknown'" in result.data["tool_result"]
