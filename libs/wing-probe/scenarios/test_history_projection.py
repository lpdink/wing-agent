"""Compare restored history, subscription replay and the next model input."""

import json

import pytest
from _compact_metrics import register_compaction_script
from _log_helpers import is_python_gateway, wait_for_log
from _probe_media_images import png
from _session_helpers import evict, midjoin_snapshot

from wing_probe import (
    DriverHttpError,
    PENDING_KEY,
    Probe,
    ToolCall,
    Turn,
    Usage,
    wait_pending,
)

pytestmark = [pytest.mark.asyncio, pytest.mark.timeout(120)]

DEFAULT = "probe/default"
REWIND = "probe/rewind-stale-candidate"
VISION = "probe/image-summary"


def _seed(probe: Probe, sid: str, rows: list[dict]) -> None:
    directory = probe.env.session_dir(sid)
    directory.mkdir()
    (directory / "metadata.json").write_text("{}", encoding="utf-8")
    (directory / "history.jsonl").write_text(
        "".join(json.dumps(row) + "\n" for row in rows), encoding="utf-8"
    )


async def test_broken_parent_separates_replay_but_fork_recovers_the_suffix(
    probe: Probe,
) -> None:
    probe.register(DEFAULT, Turn.of(text="fresh reply", usage=Usage(prompt_tokens=137)))
    sid = "broken-ancestor"
    origin = "worker\xad\U000e0001"
    text = "remaining\rline\u200b\U000e0001"
    rows = [
        dict(role="user", uuid="old", content="detached"),
        dict(
            role="assistant",
            uuid="broken",
            parent_uuid="old",
            content_blocks=[{"type": "thinking", "signature": 42}],
        ),
        dict(
            role="user",
            uuid="kept",
            parent_uuid="broken",
            content=text,
            sender="wake",
            origin_session_id=origin,
            usage_boundary_uuid="missing",
        ),
        dict(
            role="assistant",
            uuid="reply",
            parent_uuid="kept",
            content_blocks=[{"type": "text", "text": "partial"}],
            usage={"prompt_tokens": 9999},
        ),
        dict(
            role="event",
            type="interrupted",
            uuid="stop",
            parent_uuid="reply",
            dropped_request_ids=["queued"],
            created_at="2026-01-05T01:02:03z",
        ),
        dict(
            role="event",
            type="turn_result",
            uuid="late",
            parent_uuid="stop",
            is_error=True,
            duration_ms=73,
        ),
        dict(role="user", uuid="draft", parent_uuid="late", content="again"),
        # Old logs can contain metrics, which are never replayed as facts.
        dict(
            role="event",
            type="llm_call_metrics",
            uuid="metrics",
            parent_uuid="draft",
            prompt_tokens=9999,
            completion_tokens=1,
            cached_tokens=0,
            first_chunk_rt_ms="2.5",
            tokens_per_sec=10,
        ),
        dict(
            role="event",
            type="error",
            uuid="error",
            parent_uuid="metrics",
            message="old error",
        ),
    ]
    _seed(probe, sid, rows)
    http = probe.driver_required.http
    await http.resume_session(sid)
    with pytest.raises(DriverHttpError) as rejected:
        await http.rewind_session(sid, "kept")
    assert rejected.value.status == 400
    async with midjoin_snapshot(probe, sid) as replay:
        assert [m["uuid"] for m in replay["messages"]] == ["kept", "reply", "draft"]
        assert [e["type"] for e in replay["events"]] == ["interrupted", "error"]
        assert replay["events"][0]["dropped_request_ids"] == ["queued"]
        assert replay["events"][0]["created_at"] == "2026-01-05T01:02:03Z"
        assert "turn_result" not in replay["messages"][1]
    stats = (await http.get_session_info(sid))["context_stats"]
    # Python TokenCounter.estimate_message scores each Message.__repr__ in replay order.
    assert stats["total_tokens"] == 16 + 10 + 8
    fork = await http.fork_session(sid, "draft")
    assert fork["draft"] == "again"
    child = await probe.driver_required.attach(fork["session_id"])
    sync = (await child.watch.expect("sync_session")).data
    assert [m["content"] for m in sync["messages"]] == [text, "partial"]
    assert sync["messages"][0]["origin_session_id"] == origin
    assert "turn_result" not in sync["messages"][1]
    assert [e["type"] for e in sync["events"]] == ["interrupted"]
    old, kept, _, stop, late = child.history.records
    assert old["content"] == "detached" and "parent_uuid" not in kept
    assert kept["usage_boundary_uuid"] == late["uuid"]
    assert stop["uuid"] != "stop"
    assert sync["events"][0]["uuid"] == stop["uuid"]
    assert (await child.chat(fork["draft"])).data["result"] == "fresh reply"
    assert [m.content for m in probe.last_request(DEFAULT).context().messages] == [
        "[wing] comes from wing session: worker\\xad\\U000e0001\n\n" + text,
        "partial",
        "again",
    ]
    assert (await child.info())["context_stats"]["total_tokens"] == 137


async def test_rewind_restores_flat_call_facts_without_promoting_invalid_records(
    probe: Probe,
) -> None:
    sid = "older-flat-history"
    call = dict(
        id="read", name="Read", arguments={"path": "note.md", "pattern": "\t\f\b\x01"}
    )
    rows = [
        dict(
            role="user",
            uuid="first",
            content="inspect",
            tool_calls=[dict(call, arguments_error="")],
        ),
        dict(
            role="user",
            uuid="bad",
            parent_uuid="first",
            content="invalid",
            tool_calls=[dict(call, arguments="{}")],
        ),
        dict(role="user", uuid="target", parent_uuid="first", content="draft"),
    ]
    _seed(probe, sid, rows)
    parent = await probe.resume(sid)
    child = await parent.fork("current")
    assert [r["content"] for r in child.history.records] == ["inspect", "draft"]
    messages = (await child.watch.expect("sync_session")).data["messages"]
    assert messages[0]["tool_calls"] == [call]
    # Python TokenCounter.estimate_message includes the escaped Read arguments in Message.__repr__.
    assert (await child.info())["context_stats"]["total_tokens"] == 29 + 8
    assert (await child.rewind(messages[1]["uuid"]))["draft"] == "draft"
    (restored,) = (await child.watch.expect("sync_session")).data["messages"]
    assert restored["uuid"] != messages[0]["uuid"]
    assert restored["tool_calls"] == [call]
    await evict(probe, child.session_id)
    await probe.resume(child.session_id)
    assert (await child.get())["messages"] == [restored]


@pytest.mark.probe_env(
    models=[REWIND], context_window_tokens=1000, keep_recent_tokens=400
)
async def test_rewind_warns_when_stale_summary_cannot_be_invalidated(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> None:
    register_compaction_script(
        probe,
        monkeypatch,
        REWIND,
        [
            Turn.of(text=f"reply {n}", usage=Usage(prompt_tokens=tokens))
            for n, tokens in enumerate((300, 900, 1200, 1100, 200), 1)
        ],
        Turn.of(text="<summary>discard this branch</summary>"),
        Turn.of(text="<summary>new branch only</summary>"),
    )
    session = await probe.session(model=REWIND)
    for text in ("first", "second", "third"):
        await session.chat(text)
    candidate = await wait_pending(probe, session)
    path = session.history.aux_path(PENDING_KEY)
    saved = path.rename(path.with_suffix(".saved"))
    path.mkdir()
    try:
        assert (await session.rewind(candidate["end_uuid"]))["draft"] == "second"
        assert (await session.chat("replacement")).data["result"] == "reply 4"
        assert [m.content for m in probe.last_request(REWIND).context().messages] == [
            "first",
            "reply 1",
            "replacement",
        ]
        notices = session.watch.events("notice")
        assert [e.data["level"] for e in notices] == ["warning"]
        session.watch.assert_never("session_history_refreshed")
    finally:
        path.rmdir()
        saved.rename(path)
    assert (await session.chat("follow up")).data["result"] == "reply 5"
    fresh = await wait_pending(probe, session)
    assert fresh["compact_content"].startswith("[Compact] new branch only")
    assert fresh["end_uuid"] == session.history.messages()[2]["uuid"]
    assert fresh["end_uuid"] != candidate["end_uuid"]
    assert len(session.watch.events("notice")) == 1
    session.watch.assert_never(["error", "session_history_refreshed"])


@pytest.mark.probe_env(models=[{"name": VISION, "capabilities": {"vision": True}}])
async def test_image_only_compaction_projects_resources_again_after_eviction(
    probe: Probe,
) -> None:
    probe.register(
        VISION,
        Turn.of(text="seen"),
        Turn.of(text="<summary>one picture</summary>"),
        Turn.of(text="continued"),
    )
    http = probe.driver_required.http
    current = await http.request("GET", "/api/settings/get")
    document = current["values"]
    document["agents"][0]["skills"] = ["bundles/**"]
    assert (
        await http.request(
            "POST",
            "/api/settings/set",
            body={"base": current["fingerprint"], "document": document},
        )
    )["ok"]
    directory = probe.workspace / "bundles" / "docs"
    directory.mkdir(parents=True)
    skill = directory / "SKILL.md"
    skill.write_text("---\nname: docs\ndescription: 42\n---\n", encoding="utf-8")
    (directory / ".hidden").write_text(
        "---\nname: hidden\ndescription: yes\n---\n", encoding="utf-8"
    )
    (directory / "draft.md").write_text(
        "---\nname: draft\ndescription: off\n---\n", encoding="utf-8"
    )
    session = await probe.session(model=VISION, append_system_prompt="keep this")
    ref = (await http.upload_media(session.session_id, png()))["media"]
    await session.send("", media=[ref])
    await session.watch.expect("done")
    before = await session.info()
    assert before["skills"] == ["docs"]
    assert "## docs\n42\n" in before["system_prompt"]
    skill.write_text("---\nname: docs\ndescription: yes\n---\n", encoding="utf-8")
    assert (await session.compact())["ok"]
    request = probe.last_request(VISION).context()
    assert request.system == before["system_prompt"]
    assert request.messages[0].content == "[image message]"
    assert "image_url" not in json.dumps(request.body)
    await evict(probe, session.session_id)
    await probe.resume(session.session_id)
    await http.subscribe(session.session_id, session.driver.client_id)
    after = await session.info()
    assert after["system_prompt"] == before["system_prompt"].replace(
        "## docs\n42\n", "## docs\nTrue\n"
    )
    assert (await session.chat("next")).data["result"] == "continued"
    resumed = probe.last_request(VISION).context()
    assert resumed.system == after["system_prompt"]
    assert [m.content for m in resumed.messages] == ["[Compact] one picture", "next"]


@pytest.mark.probe_env(
    models=[DEFAULT], context_window_tokens=300, keep_recent_tokens=140
)
async def test_cold_candidate_applies_with_input_only_on_its_original_branch(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> None:
    register_compaction_script(
        probe,
        monkeypatch,
        DEFAULT,
        [
            Turn.of(text=text)
            for text in ("first", "second", "after", "child reply", "final")
        ],
        Turn.of(text="<summary>source summary</summary>"),
        Turn.of(text="<summary>branch summary</summary>"),
    )
    parent = await probe.session(model=DEFAULT)
    prefix = "first " * 50
    tail = "recent " * 40
    await parent.chat(prefix)
    await parent.chat(tail)
    pending = await wait_pending(probe, parent)
    assert (await parent.info())["context_stats"]["total_tokens"] < 300
    child = await parent.fork("current")
    assert child.history.aux(PENDING_KEY) is None
    await evict(probe, parent.session_id)
    await probe.resume(parent.session_id)
    await parent.driver.http.subscribe(parent.session_id, parent.driver.client_id)
    path = parent.history.aux_path(PENDING_KEY)
    # Block cleanup after the summary has been loaded, without disturbing the log.
    path.unlink()
    path.mkdir()
    try:
        addition = "continue " * 50
        request = await parent.send(addition)
        commit = await parent.watch.expect(
            "user_message_committed", where={"origin_request_ids": [request]}
        )
        refreshed = (await parent.watch.expect("session_history_refreshed")).data[
            "messages"
        ]
        assert refreshed[-1]["uuid"] == commit.data["message_uuid"]
        assert [m["content"] for m in refreshed] == [
            pending["compact_content"],
            tail,
            "second",
            addition,
        ]
        await parent.watch.expect("done", where={"request_id": request})
        assert [m.content for m in probe.last_request(DEFAULT).context().messages] == [
            m["content"] for m in refreshed
        ]
    finally:
        path.rmdir()
    assert [m["content"] for m in (await child.get())["messages"]] == [
        prefix,
        "first",
        tail,
        "second",
    ]
    # A discard marker left by a failed unlink must free the slot on resume.
    await evict(probe, child.session_id)
    aux = child.history.aux_path(PENDING_KEY)
    aux.write_text(json.dumps({"discarded": "retired-candidate"}), encoding="utf-8")
    await probe.resume(child.session_id)
    await child.driver.http.subscribe(child.session_id, child.driver.client_id)
    assert not aux.exists()
    # The new candidate can still be applied in memory if its save fails.
    aux.mkdir()
    try:
        await child.chat("on child")
        if is_python_gateway(probe):
            await wait_for_log(probe, f"{child.session_id}/{aux.name}")
        else:
            logs = await wait_for_log(
                probe, f'"session_id"="{child.session_id}" "operation"="save_pending"'
            )
            for session, operation in (
                (parent, "delete_pending"),
                (child, "save_pending"),
            ):
                expected = f'"session_id"="{session.session_id}" "operation"="{operation}" "kind"="storage_error"'
                assert logs.count(expected) == 1
                assert f"{session.session_id}/{aux.name}" not in logs
    finally:
        aux.rmdir()
    assert (await child.chat(addition)).data["result"] == "final"
    summary, user, reply, latest = probe.last_request(DEFAULT).context().messages
    assert summary.content and summary.content.startswith("[Compact] branch summary")
    assert [m.content for m in (user, reply, latest)] == [
        "on child",
        "child reply",
        addition,
    ]
    assert probe.requests.count(DEFAULT) == 7


async def test_bad_tool_retries_cannot_replace_the_confirmed_read_in_a_summary(
    probe: Probe,
) -> None:
    probe.register(
        DEFAULT,
        Turn.of(tool_calls=[ToolCall("Read", {"path": "note.md"}, id="lookup")]),
        Turn.of(text="read complete"),
        Turn.of(text="<summary>retained read</summary>"),
    )
    (probe.workspace / "note.md").write_text("original note", encoding="utf-8")
    source = await probe.session(model=DEFAULT, tools=["Read"], yolo=True)
    assert (await source.chat("inspect note")).data["result"] == "read complete"
    await source.watch.expect("done")
    rows = source.history.records
    use = next(r for r in rows if r["role"] == "assistant")
    result = next(r for r in rows if r["role"] == "tool")
    # Unreadable duplicate IDs must not override the original pair during load or fork.
    block = next(b for b in use["content_blocks"] if b["type"] == "tool_use")
    stale = dict(block, input={"path": "wrong.md"}, input_error=42)
    sid = "damaged-tool-retries"
    _seed(
        probe,
        sid,
        [
            *rows,
            dict(use, content_blocks=[stale]),
            dict(result, content="stale result", tool_success="unknown"),
        ],
    )
    http = probe.driver_required.http
    await http.resume_session(sid)
    async with midjoin_snapshot(probe, sid) as replay:
        assert replay["messages"][1]["tool_calls"][0]["arguments"] == {
            "path": "note.md"
        }
        assert replay["messages"][2]["tool_success"] is True
    fork = await http.fork_session(sid, "current")
    child = await probe.driver_required.attach(fork["session_id"])
    assert len(child.history.records) == len(rows)
    assert (await child.compact())["ok"]
    (tool,) = probe.last_request(DEFAULT).context().messages_of("tool")
    assert tool.content and "original note" in tool.content
    (summary,) = child.history.messages()
    assert summary["content"].endswith("<read-files>\nnote.md\n</read-files>")
