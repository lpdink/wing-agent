"""Trace projection through the public memory API on a real gateway."""

from __future__ import annotations

import asyncio
import gzip
import json
import os
import shlex
from contextlib import closing
from pathlib import Path
from typing import Any
from uuid import uuid4

import pytest

from wing_probe import DriverHttpError, Probe, Session, ToolCall, Turn
from wing_probe.sqlite import read_only_connect

QUERY = "/api/memory/query"
MODEL = "probe/default"
NEXT_MODEL = "probe/trace-next"
ARCHIVED_TOKEN = "--archived-heliodor"
LIVE_TOKEN = "--live-heliodor"
ASSISTANT_TOKEN = "--visible-heliodor"
TOOL_TOKEN = "--failed-heliodor"
THINKING_TOKEN = "--thinking-heliodor"
MEMORY_TOKEN = "--recalled-heliodor"
MEMORY_DB = "core/memory/memory.db"

pytestmark = pytest.mark.asyncio


async def _query(probe: Probe, **selector: str) -> dict[str, Any]:
    return await probe.driver_required.http.request("POST", QUERY, body=selector)


async def _wait_query(
    probe: Probe, text: str, *, warnings: bool | str
) -> dict[str, Any]:
    result: dict[str, Any] = {}
    try:
        async with asyncio.timeout(45):
            while True:
                result = await _query(probe, text=text)
                shown = result.get("warnings", [])
                matches = (
                    any(warnings in warning for warning in shown)
                    if isinstance(warnings, str)
                    else bool(shown) == warnings
                )
                if result["items"] and matches:
                    return result
                await asyncio.sleep(0.2)
    except TimeoutError:
        pytest.fail(f"trace {text!r} did not settle with warnings={warnings}: {result}")


async def _archive(probe: Probe, session: Session) -> Path:
    driver = probe.driver_required
    await driver.http.unsubscribe(session.session_id, driver.client_id)
    response = await driver.http.request(
        "POST",
        "/api/session/archive",
        body={"session_id": session.session_id, "archived": True},
    )
    assert response["archived"] and response["changed"], response
    return probe.env.sessions_path / ".archive" / session.session_id


def _compressed_history(archived: Path) -> Path:
    history = archived / "history.jsonl"
    compressed = archived / "history.jsonl.gz"
    if history.exists():
        compressed.write_bytes(gzip.compress(history.read_bytes()))
        history.unlink()
    return compressed


def _seed_backfill(probe: Probe, count: int) -> None:
    root = probe.env.session_dir("memory-backfill-heliodor")
    root.mkdir()
    (root / "metadata.json").write_text(
        '{"session_name":"Trace backlog"}', encoding="utf-8"
    )
    parent = None
    with (root / "history.jsonl").open("w", encoding="utf-8") as history:
        for index in range(count):
            identifier = str(uuid4())
            record = {
                "role": "user",
                "sender": "user",
                "uuid": identifier,
                "parent_uuid": parent,
                "content": f"--backfill-heliodor-{index}",
            }
            history.write(json.dumps(record) + "\n")
            parent = identifier


def _config(probe: Probe) -> str:
    return probe.env.config_path.read_text(encoding="utf-8")


async def _restart(probe: Probe, config: str, *, enabled: bool) -> None:
    probe.env.config_text = (
        f"{config}\nmemory:\n  index_history: {str(enabled).lower()}\n"
    )
    await probe.restart_gateway()


@pytest.mark.probe_env(models=[NEXT_MODEL])
async def test_trace_backfills_archived_history_catches_up_and_hides_when_disabled(
    probe: Probe,
) -> None:
    note = {
        "summary": f"Reuse {MEMORY_TOKEN}",
        "content": "Explicit evidence from a person.",
    }
    saved = await probe.driver_required.http.request(
        "POST", "/api/memory/save", body=note
    )
    probe.register(
        MODEL,
        Turn.of(text="Archived evidence recorded."),
        Turn.of(
            text=f"Here is {ASSISTANT_TOKEN}",
            thinking=f"Private reasoning {THINKING_TOKEN}",
            tool_calls=[
                ToolCall(
                    "Bash",
                    {"command": f"printf '%s\\n' {TOOL_TOKEN} >&2; exit 7"},
                    id="failed",
                ),
                ToolCall(
                    "Bash", {"command": "printf '%s' parallel-success"}, id="success"
                ),
                ToolCall("MemoryQuery", {"text": MEMORY_TOKEN}, id="recalled"),
            ],
        ),
        Turn.of(text="Finished checking the fixture."),
        Turn.of(text="Stored in a process-only session."),
    )
    probe.register(
        NEXT_MODEL,
        Turn.of(text="Verified incremental catchup."),
        Turn.of(text="Recorded while indexing was off."),
    )
    config = _config(probe)
    archive = await probe.session()
    await archive.chat(f"Archived user input {ARCHIVED_TOKEN}")
    archived_user = probe.history(archive).messages()[0]
    assert not probe.check_invariants()
    _compressed_history(await _archive(probe, archive))

    live = await probe.session(tools=["Bash", "MemoryQuery"], yolo=True)
    assert (await live.chat(f"Live user input {LIVE_TOKEN}")).data[
        "subtype"
    ] == "success"
    view = probe.history(live)
    messages = view.messages()
    live_user, visible_assistant = messages[:2]
    failed_tool = next(
        message for message in messages if message.get("tool_call_id") == "failed"
    )
    assert failed_tool["tool_success"] is False, view.describe()
    assert THINKING_TOKEN in json.dumps(visible_assistant), visible_assistant
    assert any(
        event.data["tool_call_id"] == "recalled"
        and saved["id"] in event.data["tool_result"]
        for event in live.watch.events("tool_call_result")
    )
    assert await _query(probe, text=ARCHIVED_TOKEN) == {"items": []}
    assert await _query(probe, text=LIVE_TOKEN) == {"items": []}
    assert not probe.check_invariants([view])
    next_workspace = probe.workspace / "later"
    next_workspace.mkdir()
    await probe.driver_required.http.request(
        "POST",
        "/api/session/update",
        body={
            "session_id": live.session_id,
            "model_id": NEXT_MODEL,
            "workspace": str(next_workspace),
        },
    )

    _seed_backfill(probe, 96)
    await _restart(probe, config, enabled=True)
    partial = await _wait_query(probe, "--backfill-heliodor-0", warnings=True)
    assert "轨迹索引尚未追平" in partial["warnings"], partial
    tail = await _wait_query(probe, "--backfill-heliodor-95", warnings=False)
    assert "warnings" not in tail, tail
    indexed = {}
    for token, session, message in (
        (ARCHIVED_TOKEN, archive, archived_user),
        (LIVE_TOKEN, live, live_user),
        (ASSISTANT_TOKEN, live, visible_assistant),
        (TOOL_TOKEN, live, failed_tool),
    ):
        result = await _wait_query(probe, token, warnings=False)
        (hit,) = result["items"]
        assert set(hit) == {
            "id",
            "source",
            "session_id",
            "message_uuid",
            "ts",
            "summary",
        }, hit
        assert hit["session_id"] == session.session_id and hit["source"] == "trace", hit
        assert hit["message_uuid"] == message["uuid"] and hit["ts"] == message["ts"], (
            hit
        )
        (detail,) = (await _query(probe, id=hit["id"]))["items"]
        assert set(detail) == (set(hit) - {"summary"}) | {"content"}, detail
        assert token in detail["content"], detail
        if token == TOOL_TOKEN:
            assert (
                "Bash · 失败" in detail["content"] and "exit 7" in detail["content"]
            ), detail
            assert "parallel-success" not in detail["content"], detail
        indexed[token] = hit["id"]
    with closing(read_only_connect(probe.env.wing_home / MEMORY_DB)) as db:
        rows = db.execute(
            "SELECT id, model_name, workspace FROM memory_documents WHERE id IN (?, ?, ?, ?)",
            tuple(indexed.values()),
        )
        assert {row["id"]: tuple(row)[1:] for row in rows} == {
            indexed[ARCHIVED_TOKEN]: (None, str(probe.workspace)),
            indexed[LIVE_TOKEN]: (None, str(probe.workspace)),
            indexed[ASSISTANT_TOKEN]: (MODEL, str(probe.workspace)),
            indexed[TOOL_TOKEN]: (MODEL, str(probe.workspace)),
        }

    assert await _query(probe, text=THINKING_TOKEN) == {"items": []}
    (remembered,) = (await _query(probe, text=MEMORY_TOKEN))["items"]
    assert remembered["id"] == saved["id"] and remembered["source"] == "explicit"
    memory = await probe.session(backend="memory")
    await memory.chat("--process-only-heliodor")
    active = await probe.resume(live.session_id)
    await active.chat("--new-heliodor")
    await _wait_query(probe, "--new-heliodor", warnings=False)
    assert await _query(probe, text="--process-only-heliodor") == {"items": []}
    assert not probe.check_invariants([probe.history(active)])

    await _restart(probe, config, enabled=False)
    for token, memory_id in indexed.items():
        assert await _query(probe, text=token) == {"items": []}
        with pytest.raises(DriverHttpError) as hidden:
            await _query(probe, id=memory_id)
        assert hidden.value.status == 404, hidden.value
    assert await _query(probe, id=saved["id"]) == {"items": [{**saved, **note}]}
    active = await probe.resume(live.session_id)
    await active.chat("--paused-heliodor")
    assert await _query(probe, text="--paused-heliodor") == {"items": []}
    paused_history = probe.history(active)
    assert not probe.check_invariants([paused_history])
    (paused_user,) = [
        message
        for message in paused_history.messages()
        if message.get("content") == "--paused-heliodor"
    ]
    # An enabled indexer would have a five-second scheduling opportunity.
    await asyncio.sleep(6)
    with closing(read_only_connect(probe.env.wing_home / MEMORY_DB)) as db:
        assert (
            db.execute(
                "SELECT id FROM memory_documents WHERE source = 'trace' AND message_uuid = ?",
                (paused_user["uuid"],),
            ).fetchone()
            is None
        )

    await _restart(probe, config, enabled=True)
    resumed = await _wait_query(probe, "--paused-heliodor", warnings=False)
    (resumed_hit,) = resumed["items"]
    assert resumed_hit["message_uuid"] == paused_user["uuid"], resumed_hit
    for token, memory_id in indexed.items():
        assert [hit["id"] for hit in (await _query(probe, text=token))["items"]] == [
            memory_id
        ]


async def test_trace_warns_while_one_archive_is_unreadable_and_recovers(
    probe: Probe,
) -> None:
    config = _config(probe)
    probe.register(
        MODEL,
        Turn.of(text="archive reply"),
        Turn.of(text="live reply"),
        Turn.of(tool_calls=[ToolCall("MemoryQuery", {"text": "--independent-sphene"})]),
        Turn.of(text="partial result checked"),
    )
    archive = await probe.session()
    await archive.chat("--recoverable-sphene")
    archive_path = await _archive(probe, archive)
    history_gz = _compressed_history(archive_path)
    healthy_bytes = history_gz.read_bytes()
    history_gz.write_bytes(b"invalid gzip header")
    live = await probe.session()
    await live.chat("--independent-sphene")
    assert not probe.check_invariants([probe.history(live)])

    await _restart(probe, config, enabled=True)
    partial = await _wait_query(probe, "--independent-sphene", warnings=True)
    assert all(
        isinstance(warning, str) and warning.strip() for warning in partial["warnings"]
    ), partial
    assert any("将重试" in warning for warning in partial["warnings"]), partial
    missing = await _query(probe, text="--recoverable-sphene")
    assert missing["items"] == [] and missing["warnings"], missing
    reader = await probe.session(tools=["MemoryQuery"])
    await reader.chat("Read the available evidence.")
    (event,) = reader.watch.events("tool_call_result")
    assert event.data["tool_success"] is True, event.data
    assert partial["items"][0]["id"] in event.data["tool_result"], event.data
    assert all(
        warning in event.data["tool_result"] for warning in missing["warnings"]
    ), event.data

    replacement = history_gz.with_suffix(".repair")
    replacement.write_bytes(healthy_bytes)
    replacement.replace(history_gz)
    recovered = await _wait_query(probe, "--recoverable-sphene", warnings=False)
    assert "warnings" not in recovered, recovered
    assert [item["session_id"] for item in recovered["items"]] == [archive.session_id]


async def test_trace_reports_a_replaced_archive_and_recovers_original_prefix(
    probe: Probe,
) -> None:
    original = "--original-sphene"
    modified = "--modified-sphene"
    config = _config(probe)
    probe.register(MODEL, Turn.of(text="Recorded archive evidence."))
    session = await probe.session()
    await session.chat(original)
    archive = _compressed_history(await _archive(probe, session))
    healthy = archive.read_bytes()
    changed = gzip.decompress(healthy).replace(original.encode(), modified.encode())
    assert changed != gzip.decompress(healthy)

    await _restart(probe, config, enabled=True)
    indexed = await _wait_query(probe, original, warnings=False)
    (hit,) = indexed["items"]
    replacement = archive.with_suffix(".replacement")
    replacement.write_bytes(gzip.compress(changed))
    replacement.replace(archive)
    try:
        paused = await _wait_query(probe, original, warnings="已暂停")
        assert any(
            "已暂停" in warning and session.session_id in warning
            for warning in paused["warnings"]
        ), paused
        assert (await _query(probe, text=modified))["items"] == []
    finally:
        replacement.write_bytes(healthy)
        replacement.replace(archive)
    recovered = await _wait_query(probe, original, warnings=False)
    assert recovered["items"] == [hit]


@pytest.mark.skipif(
    "WING_BIN" not in os.environ, reason="WING_BIN must point to a built Rust wing CLI"
)
async def test_trace_keeps_bash_memory_cli_output_but_skips_the_memory_tool(
    probe: Probe,
) -> None:
    cli = Path(os.environ["WING_BIN"]).resolve(strict=True)
    note = {
        "summary": "Synthetic recall evidence",
        "content": "Exact body contains --bash-recall-sphene.",
    }
    receipt = await probe.driver_required.http.request(
        "POST", "/api/memory/save", body=note
    )
    command = shlex.join([str(cli), "memory", "query", "--id", receipt["id"], "--json"])
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[
                ToolCall("Bash", {"command": command}, id="cli-query"),
                ToolCall("MemoryQuery", {"id": receipt["id"]}, id="builtin-query"),
            ]
        ),
        Turn.of(text="Both queries completed."),
    )
    session = await probe.session(tools=["Bash", "MemoryQuery"], yolo=True)
    assert (await session.chat("Read the saved fixture through both tools.")).data[
        "subtype"
    ] == "success"
    events = {
        event.data["tool_call_id"]: event.data
        for event in session.watch.events("tool_call_result")
    }
    assert set(events) == {"cli-query", "builtin-query"}, events
    assert all(event["tool_success"] is True for event in events.values()), events
    cli_output = events["cli-query"]["tool_result"].split("\n", 1)[1]
    assert json.loads(cli_output) == {"items": [{**receipt, **note}]}
    assert note["content"] in events["builtin-query"]["tool_result"]
    view = probe.history(session)
    (bash_row,) = [
        row for row in view.messages() if row.get("tool_call_id") == "cli-query"
    ]
    assert not probe.check_invariants([view])

    await _restart(probe, _config(probe), enabled=True)
    result = await _wait_query(probe, "--bash-recall-sphene", warnings=False)
    assert len(result["items"]) == 2, result
    (explicit,) = [hit for hit in result["items"] if hit["source"] == "explicit"]
    (trace,) = [hit for hit in result["items"] if hit["source"] == "trace"]
    assert explicit["id"] == receipt["id"]
    assert (
        trace["session_id"] == session.session_id
        and trace["message_uuid"] == bash_row["uuid"]
    ), trace
    (detail,) = (await _query(probe, id=trace["id"]))["items"]
    assert command in detail["content"] and note["content"] in detail["content"], detail


async def test_trace_warnings_cover_later_directory_growth(probe: Probe) -> None:
    config = _config(probe)
    probe.register(MODEL, Turn.of(text="Covered."), Turn.of(text="New evidence."))
    known = await probe.session()
    await known.chat("--known-apatite")
    await _restart(probe, config, enabled=True)
    await _wait_query(probe, "--known-apatite", warnings=False)

    for index in range(34):
        probe.env.session_dir(f"coverage-apatite-{index}").mkdir()
    later = await probe.session()
    await later.chat("--later-apatite")
    await _wait_query(probe, "--known-apatite", warnings="轨迹索引尚未追平")
    (hit,) = (await _wait_query(probe, "--later-apatite", warnings=False))["items"]
    assert hit["session_id"] == later.session_id
