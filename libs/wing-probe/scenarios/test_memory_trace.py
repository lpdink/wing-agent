"""Trace projection through the public memory API on a real gateway."""

from __future__ import annotations

import asyncio
import gzip
import json
import os
import shlex
from contextlib import closing
from datetime import datetime
from pathlib import Path
from typing import Any
from uuid import uuid4

import pytest

from wing_probe import DriverHttpError, Probe, Session, ToolCall, Turn
from wing_probe.sqlite import read_only_connect

MEMORY = "/api/memory"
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


async def _search(probe: Probe, text: str, **filters: Any) -> dict[str, Any]:
    return await probe.driver_required.http.request(
        "POST", f"{MEMORY}/search", body={"text": text, **filters}
    )


async def _list(probe: Probe, **filters: Any) -> dict[str, Any]:
    return await probe.driver_required.http.request(
        "POST", f"{MEMORY}/list", body=filters
    )


async def _get(probe: Probe, id: int) -> dict[str, Any]:
    return await probe.driver_required.http.request("GET", f"{MEMORY}/{id}")


async def _wait_query(
    probe: Probe, text: str, *, warnings: bool | str, visible: bool = True
) -> dict[str, Any]:
    result: dict[str, Any] = {}
    try:
        async with asyncio.timeout(45):
            while True:
                result = await _search(probe, text)
                shown = result.get("warnings", [])
                matches = (
                    any(warnings in warning for warning in shown)
                    if isinstance(warnings, str)
                    else bool(shown) == warnings
                )
                if bool(result["items"]) == visible and matches:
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
async def test_trace_backfills_archived_history_and_keeps_the_snapshot_when_disabled(
    probe: Probe,
) -> None:
    note = {
        "summary": f"Reuse {MEMORY_TOKEN}",
        "content": "Explicit evidence from a person.",
    }
    saved = await probe.driver_required.http.request("POST", MEMORY, body=note)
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
                ToolCall(
                    "MemoryWrite",
                    {
                        "action": "create",
                        "summary": "savedheliodor",
                        "content": "Fixture note",
                    },
                    id="written",
                ),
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
    archived = await _archive(probe, archive)
    write_result_uuid = str(uuid4())
    history = archived / "history.jsonl"
    parent = json.loads(history.read_text(encoding="utf-8").splitlines()[-1])["uuid"]
    write_call_uuid = str(uuid4())
    old_rows = (
        {
            "role": "assistant",
            "uuid": write_call_uuid,
            "parent_uuid": parent,
            "content_blocks": [
                {
                    "type": "tool_use",
                    "id": "old-write",
                    "name": "MemoryWrite",
                    "input": {},
                }
            ],
        },
        {
            "role": "tool",
            "uuid": write_result_uuid,
            "parent_uuid": write_call_uuid,
            "tool_call_id": "old-write",
            "tool_success": True,
            "content": "Saved oldreceiptberyl",
        },
    )
    with history.open("a", encoding="utf-8") as file:
        for row in old_rows:
            file.write(json.dumps(row) + "\n")
    _compressed_history(archived)

    live = await probe.session(tools=["Bash", "MemoryQuery", "MemoryWrite"], yolo=True)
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
        and f"[{saved['id']}]" in event.data["tool_result"]
        for event in live.watch.events("tool_call_result")
    )
    assert await _search(probe, ARCHIVED_TOKEN) == {"items": []}
    assert await _search(probe, LIVE_TOKEN) == {"items": []}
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
    details = {}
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
            "workspace",
        } | ({"model_name"} if token in (ASSISTANT_TOKEN, TOOL_TOKEN) else set()), hit
        assert hit["session_id"] == session.session_id and hit["source"] == "trace", hit
        assert hit["message_uuid"] == message["uuid"] and hit["ts"] == message["ts"], (
            hit
        )
        detail = await _get(probe, hit["id"])
        assert set(detail) == (set(hit) - {"summary"}) | {"content", "segment"}, detail
        assert token in detail["content"], detail
        if token == TOOL_TOKEN:
            assert (
                "Bash · 失败" in detail["content"] and "exit 7" in detail["content"]
            ), detail
            assert "parallel-success" not in detail["content"], detail
        assert detail["segment"] == 1
        assert type(hit["id"]) is int and hit["id"] > 0
        indexed[token] = hit["id"]
        details[token] = detail
    for method, body in (("PATCH", {"content": "changed"}), ("DELETE", None)):
        with pytest.raises(DriverHttpError) as rejected:
            await probe.driver_required.http.request(
                method, f"{MEMORY}/{indexed[LIVE_TOKEN]}", body=body
            )
        assert rejected.value.status == 409
        assert rejected.value.call.response["error"] == "memory_trace_read_only"
    assert await _get(probe, indexed[LIVE_TOKEN]) == details[LIVE_TOKEN]
    assert await _search(probe, "changed", sources=["trace"]) == {"items": []}

    matching = {
        "sources": ["trace"],
        "session_id": live.session_id,
        "workspace": str(probe.workspace),
        "model_name": MODEL,
    }
    full = await _list(probe, **matching, limit=100)
    assert indexed[ASSISTANT_TOKEN] in {hit["id"] for hit in full["items"]}
    assert indexed[TOOL_TOKEN] in {hit["id"] for hit in full["items"]}
    assert indexed[LIVE_TOKEN] not in {hit["id"] for hit in full["items"]}
    first = await _list(probe, **matching, limit=1)
    assert first == {"items": full["items"][:1], "next_offset": 1}
    remainder = await _list(probe, **matching, offset=first["next_offset"])
    assert remainder == {"items": full["items"][1:]}
    assert await _list(probe, **(matching | {"workspace": str(next_workspace)})) == {
        "items": []
    }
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

    assert await _search(probe, THINKING_TOKEN) == {"items": []}
    written = next(
        event.data
        for event in live.watch.events("tool_call_result")
        if event.data["tool_call_id"] == "written"
    )
    assert written["tool_success"], written
    for row in messages:
        if row.get("tool_call_id") in {"written", "recalled"}:
            assert await _list(
                probe,
                sources=["trace"],
                session_id=live.session_id,
                message_uuid=row["uuid"],
            ) == {"items": []}
    assert await _list(
        probe,
        session_id=archive.session_id,
        message_uuid=write_result_uuid,
        sources=["trace"],
    ) == {"items": []}
    assert await _search(probe, "oldreceiptberyl", sources=["trace"]) == {"items": []}
    (written_note,) = (await _search(probe, "savedheliodor", sources=["explicit"]))[
        "items"
    ]
    assert written_note["session_id"] == live.session_id
    (remembered,) = (await _search(probe, MEMORY_TOKEN))["items"]
    assert remembered["id"] == saved["id"] and remembered["source"] == "explicit"
    memory = await probe.session(backend="memory")
    await memory.chat("--process-only-heliodor")
    active = await probe.resume(live.session_id)
    await active.chat("--new-heliodor")
    await _wait_query(probe, "--new-heliodor", warnings=False)
    assert await _search(probe, "--process-only-heliodor") == {"items": []}
    assert not probe.check_invariants([probe.history(active)])

    await _restart(probe, config, enabled=False)
    for token, memory_id in indexed.items():
        page = await _search(probe, token)
        assert [item["id"] for item in page["items"]] == [memory_id]
        assert any("采集已关闭" in warning for warning in page["warnings"])
        detail = await _get(probe, memory_id)
        warnings = detail.pop("warnings")
        assert warnings == page["warnings"]
        assert detail == details[token]
    assert await _get(probe, saved["id"]) == {**saved, **note}
    explicit = await _search(probe, MEMORY_TOKEN, sources=["explicit"])
    assert "warnings" not in explicit
    assert [hit["id"] for hit in explicit["items"]] == [saved["id"]]
    active = await probe.resume(live.session_id)
    await active.chat("--paused-heliodor")
    paused = await _search(probe, "--paused-heliodor")
    assert not paused["items"] and any(
        "采集已关闭" in warning for warning in paused["warnings"]
    )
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
        assert [hit["id"] for hit in (await _search(probe, token))["items"]] == [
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
    partial = await _wait_query(probe, "--independent-sphene", warnings="将重试")
    assert all(
        isinstance(warning, str) and warning.strip() for warning in partial["warnings"]
    ), partial
    assert any("将重试" in warning for warning in partial["warnings"]), partial
    missing = await _search(probe, "--recoverable-sphene")
    assert missing["items"] == [] and missing["warnings"], missing
    reader = await probe.session(tools=["MemoryQuery"])
    await reader.chat("Read the available evidence.")
    (event,) = reader.watch.events("tool_call_result")
    assert event.data["tool_success"] is True, event.data
    assert f"[{partial['items'][0]['id']}]" in event.data["tool_result"], event.data
    assert all(
        warning in event.data["tool_result"] for warning in missing["warnings"]
    ), event.data
    for warning in missing["warnings"]:
        (notice,) = reader.watch.events("notice", where={"message": warning})
        assert notice.data["level"] == "warning"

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
    probe.register(
        MODEL,
        Turn.of(text="Healthy evidence."),
        Turn.of(text="Recorded archive evidence."),
    )
    live = await probe.session()
    await live.chat("Healthy source")
    session = await probe.session()
    await session.chat(original)
    archive = _compressed_history(await _archive(probe, session))
    healthy = archive.read_bytes()
    sessions_root = probe.env.sessions_path
    changed = gzip.decompress(healthy).replace(original.encode(), modified.encode())
    assert changed != gzip.decompress(healthy)

    await _restart(probe, config, enabled=True)
    indexed = await _wait_query(probe, original, warnings=False)
    (hit,) = indexed["items"]
    assert (await _list(probe, sources=["trace"], limit=1))["items"][0][
        "session_id"
    ] == session.session_id
    (healthy_first,) = (await _list(probe, session_id=live.session_id, limit=1))[
        "items"
    ]
    replacement = archive.with_suffix(".replacement")
    replacement.write_bytes(gzip.compress(changed))
    replacement.replace(archive)
    try:
        paused = await _wait_query(probe, original, warnings="已暂停", visible=False)
        assert any(
            "已暂停" in warning and session.session_id in warning
            for warning in paused["warnings"]
        ), paused
        assert (await _search(probe, modified))["items"] == []
        page = await _list(probe, session_id=session.session_id, limit=1)
        assert not page["items"] and "next_offset" not in page
        assert any("已暂停" in warning for warning in page["warnings"])
        mixed = await _list(probe, sources=["trace"], limit=1)
        assert mixed["items"] == [healthy_first] and mixed["next_offset"] == 1
        assert any("已暂停" in warning for warning in mixed["warnings"])
        with pytest.raises(DriverHttpError) as hidden:
            await _get(probe, hit["id"])
        assert hidden.value.status == 404
        await _restart(probe, config, enabled=False)
        stopped = await _search(probe, original)
        assert not stopped["items"]
        assert any("采集已关闭" in warning for warning in stopped["warnings"])
        assert any("已失效并暂停" in warning for warning in stopped["warnings"])

        probe.env.sessions_path = sessions_root.with_name("other-trace-history")
        await _restart(probe, config, enabled=True)
        other_root = await _wait_query(probe, original, warnings="暂停", visible=False)
        assert any("暂停" in warning for warning in other_root["warnings"])
        listing = await _list(probe, sources=["trace"], session_id=session.session_id)
        assert not listing["items"] and any(
            "暂停" in warning for warning in listing["warnings"]
        )
        assert await _list(probe, sources=["explicit", "dream"]) == {"items": []}
    finally:
        probe.env.sessions_path = sessions_root
        replacement.write_bytes(healthy)
        replacement.replace(archive)
        await _restart(probe, config, enabled=True)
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
    receipt = await probe.driver_required.http.request("POST", MEMORY, body=note)
    command = shlex.join([str(cli), "memory", "get", str(receipt["id"]), "--json"])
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
    assert json.loads(cli_output) == {**receipt, **note}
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
    detail = await _get(probe, trace["id"])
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


async def test_trace_keeps_rewound_and_compacted_evidence_after_archive_restore(
    probe: Probe,
) -> None:
    before = "vanishedheliodor"
    compact = "compactionheliodor"
    long_body = (before + " " + "x" * 8000 + "\n") * 3
    probe.register(
        MODEL,
        Turn.of(text="Initial answer."),
        Turn.of(text="Answer from the discarded branch."),
        Turn.of(text=f"<summary>{compact}</summary>"),
        Turn.of(text="Restored session answer."),
    )
    config = _config(probe)
    session = await probe.session()
    await session.chat("Baseline")
    await session.chat(long_body)
    target = probe.history(session).messages()[2]
    assert target["content"] == long_body
    assert (await session.rewind(target["uuid"]))["ok"]
    assert (await session.compact())["ok"]
    assert all(
        row["uuid"] != target["uuid"] for row in probe.history(session).messages()
    )
    _compressed_history(await _archive(probe, session))

    await _restart(probe, config, enabled=True)
    await _wait_query(probe, before, warnings=False)
    page = await _search(
        probe, before, session_id=session.session_id, message_uuid=target["uuid"]
    )
    details = [await _get(probe, hit["id"]) for hit in page["items"]]
    details.sort(key=lambda detail: detail["segment"])
    assert [detail["segment"] for detail in details] == [1, 2, 3]
    assert (
        "".join(detail["content"].partition("\n")[2] for detail in details) == long_body
    )
    assert await _search(probe, compact, sources=["trace"]) == {"items": []}

    restored = await probe.driver_required.http.request(
        "POST",
        "/api/session/archive",
        body={"session_id": session.session_id, "archived": False},
    )
    assert restored["changed"] and not restored["archived"]
    active = await probe.resume(session.session_id)
    await active.chat("restoredheliodor")
    await _wait_query(probe, "restoredheliodor", warnings=False)
    assert (
        await _search(
            probe, before, session_id=session.session_id, message_uuid=target["uuid"]
        )
        == page
    )


@pytest.mark.parametrize("compressed", [False, True], ids=["plain", "gzip"])
async def test_trace_preserves_unterminated_archive_when_chat_resumes(
    probe: Probe, compressed: bool
) -> None:
    before = "unterminatedheliodor"
    after = "afterrestoreheliodor"
    probe.register(MODEL, Turn.of(text=before), Turn.of(text="Resumed answer."))
    config = _config(probe)
    session = await probe.session()
    await session.chat("Original question.")
    archived = await _archive(probe, session)
    history = archived / "history.jsonl"
    prefix = history.read_bytes().removesuffix(b"\n")
    history.write_bytes(prefix)
    if compressed:
        _compressed_history(archived)

    await _restart(probe, config, enabled=True)
    original = await _wait_query(probe, before, warnings=False)
    (hit,) = original["items"]
    assert (await _get(probe, hit["id"]))["content"] == f"Assistant\n{before}"

    restored = await probe.driver_required.http.request(
        "POST",
        "/api/session/archive",
        body={"session_id": session.session_id, "archived": False},
    )
    assert restored["changed"] and not restored["archived"]
    live_history = probe.env.session_dir(session.session_id) / history.name
    assert live_history.read_bytes() == prefix
    resumed = await probe.resume(session.session_id)
    await resumed.chat(after)
    await _wait_query(probe, after, warnings=False)
    assert await _search(probe, before) == original
    assert live_history.read_bytes().startswith(prefix + b"\n")
    assert any(
        row.get("content") == after for row in probe.history(resumed).message_records()
    )


async def test_trace_excludes_rewind_copies_but_keeps_real_repeated_input(
    probe: Probe,
) -> None:
    user = "repeatedheliodor"
    assistant = "originalreplyheliodor"
    next_reply = "replyafterrewindheliodor"
    probe.register(
        MODEL,
        Turn.of(text=assistant),
        Turn.of(text="Discarded branch answer."),
        Turn.of(text=next_reply),
    )
    config = _config(probe)
    session = await probe.session()
    await session.chat(user)
    await session.chat("Discarded branch question.")
    _, first_reply, discarded, _ = probe.history(session).messages()

    await _restart(probe, config, enabled=True)
    original_user = await _wait_query(probe, user, warnings=False)
    original_reply = await _search(probe, assistant)
    assert len(original_user["items"]) == len(original_reply["items"]) == 1
    active = await probe.resume(session.session_id)
    assert (await active.rewind(discarded["uuid"]))["ok"]
    copied_reply = probe.history(active).messages()[-1]
    assert copied_reply["uuid"] != first_reply["uuid"]
    assert copied_reply["content"] == first_reply["content"]
    assert (await active.rewind(copied_reply["uuid"]))["ok"]
    assistant_copy, user_copy = probe.history(active).message_records()[-2:]
    assert [assistant_copy["role"], user_copy["role"]] == ["assistant", "user"]
    since_rewind = datetime.fromisoformat(assistant_copy["ts"]).astimezone().isoformat()

    await active.chat(user)
    repeated = probe.history(active).messages()[-2]
    await _wait_query(probe, next_reply, warnings=False)
    assert await _search(probe, assistant) == original_reply
    assert await _search(probe, assistant, since=since_rewind) == {"items": []}
    assert await _search(probe, user, until=since_rewind) == original_user
    recent = await _search(probe, user, since=since_rewind)
    (hit,) = recent["items"]
    assert hit["message_uuid"] == repeated["uuid"] != user_copy["uuid"]
    assert hit["id"] != original_user["items"][0]["id"]
    assert "warnings" not in recent
