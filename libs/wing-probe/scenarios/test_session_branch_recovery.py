"""Check live session transitions against replay and the next model request."""

import json

import pytest
from _compact_metrics import register_compaction_script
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

SWITCH = "probe/switch-waiting"
FORK = "probe/rewind-memory-fork"
COMPACT = "probe/compact-apply-recovery"
DISCARD = "probe/compact-discard-retry"
RESOURCES = "probe/fork-context-resources"
RECOVER = "probe/fork-valid-prefix"

pytestmark = [pytest.mark.asyncio, pytest.mark.timeout(120)]


@pytest.mark.probe_env(models=[SWITCH])
async def test_template_switch_settles_ask_before_reusing_queued_id(
    probe: Probe,
) -> None:
    question = {
        "id": "color",
        "header": "Color",
        "question": "Which color?",
        "options": [{"label": "red"}],
    }
    probe.register(
        SWITCH,
        Turn.of(tool_calls=[ToolCall("AskUserQuestion", {"questions": [question]})]),
    )
    probe.register("probe/default", Turn.of(text="new answer"))
    session = await probe.session(
        model=SWITCH, append_system_prompt="keep this instruction"
    )
    sid = session.session_id
    await session.send("ask first")
    ask = await session.watch.expect("ask")
    queued = await session.send("abandoned")
    await session.watch.expect(
        "user_message_queued", where={"origin_request_id": queued}
    )
    async with midjoin_snapshot(probe, sid) as waiting:
        assert waiting["status"] == "waiting"
        assert [m["origin_request_id"] for m in waiting["pending_user_messages"]] == [
            queued
        ]

    assert (await session.driver.http.update_session(sid, agent="default"))["ok"]
    settled = await session.watch.expect("ask_settled")
    assert settled.data["state"] == "interrupted"
    assert settled.data["tool_call_id"] == ask.data["tool_call_id"]
    interrupted = await session.watch.expect("interrupted")
    assert interrupted.data["dropped_request_ids"] == [queued]
    await session.watch.expect("session_state_changed", where={"agent": "default"})
    async with midjoin_snapshot(probe, sid) as idle:
        assert idle["status"] == "idle"
        assert idle["pending_user_messages"] == []
        assert [
            e["type"]
            for e in idle["events"]
            if e["type"] in {"ask", "ask_settled", "interrupted"}
        ] == ["ask_settled", "interrupted"]

    await session.driver.websocket.send_request(sid, "retry once", request_id=queued)
    assert (await session.watch.expect("turn_result")).data["result"] == "new answer"
    await session.watch.expect("done")
    assert [
        m["content"] for m in session.history.messages() if m["role"] == "user"
    ] == ["ask first", "retry once"]
    session.history.assert_tool_pairing()
    request = probe.last_request("probe/default").context()
    assert request.texts("user") == ["ask first", "retry once"]
    assert request.system and "keep this instruction" in request.system
    session.watch.assert_never("error")


@pytest.mark.probe_env(models=[FORK])
async def test_memory_fork_rewind_delivers_filtered_snapshot_before_new_input(
    probe: Probe,
) -> None:
    probe.register(
        FORK, Turn.of(text="one"), Turn.of(text="two"), Turn.of(text="branch reply")
    )
    parent = await probe.session(model=FORK, backend="memory")
    await parent.chat("alpha")
    await parent.chat("beta")
    original = (await parent.get())["messages"]
    child = await parent.fork("current")
    copied = (await child.get())["messages"]
    assert [m["content"] for m in copied] == ["alpha", "one", "beta", "two"]
    assert {m["uuid"] for m in copied}.isdisjoint(m["uuid"] for m in original)
    await child.watch.expect("context_stats")
    resubscribe_start = child.watch.cursor
    await child.driver.http.request(
        "POST",
        "/api/session/subscribe",
        body={
            "session_id": child.session_id,
            "replay": False,
            "kinds": ["sync_session", "branch_targets", "turn_result"],
        },
        headers={"X-Client-Id": child.driver.client_id},
    )
    initialized = await child.watch.expect("context_stats")
    assert not child.timeline.events("sync_session", since=resubscribe_start)
    assert (await child.rewind(copied[2]["uuid"]))["draft"] == "beta"
    sync = await child.watch.expect("sync_session")
    assert sync.data["draft"] == "beta"
    assert [m["content"] for m in sync.data["messages"]] == ["alpha", "one"]
    targets = await child.watch.expect("branch_targets")
    assert [t["uuid"] for t in targets.data["targets"]] == [
        copied[0]["uuid"],
        "current",
    ]
    assert (await child.chat("replacement")).data["result"] == "branch reply"
    assert [
        event.type for event in child.watch.events() if event.index > initialized.index
    ] == ["sync_session", "branch_targets", "turn_result"]
    assert [m.content for m in probe.last_request(FORK).context().messages] == [
        "alpha",
        "one",
        "replacement",
    ]
    assert (await parent.get())["messages"] == original


@pytest.mark.probe_env(
    models=[COMPACT], context_window_tokens=1000, keep_recent_tokens=400
)
async def test_applied_summary_survives_leftover_pending_file(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> None:
    register_compaction_script(
        probe,
        monkeypatch,
        COMPACT,
        [
            Turn.of(text=f"answer {n}", usage=Usage(prompt_tokens=tokens))
            for n, tokens in enumerate((300, 900, 1200, 200, 300), 1)
        ],
        Turn.of(text="<summary>retained facts</summary>"),
    )
    session = await probe.session(model=COMPACT)
    for text in ("alpha", "beta", "gamma"):
        await session.chat(text)
    pending = await wait_pending(probe, session)
    path = session.history.aux_path(PENDING_KEY)
    saved = path.read_bytes()
    assert (await session.chat("delta")).data["result"] == "answer 4"
    await session.watch.expect("done")
    assert not path.exists()
    before = session.history.messages()
    assert before[0]["content"] == pending["compact_content"]
    assert before[0]["unzip_last_uuid"] == pending["end_uuid"]
    requests_before = probe.requests.count(COMPACT)
    assert requests_before == 5
    await evict(probe, session.session_id)
    # Simulate a crash after the replacement batch committed but before aux cleanup.
    path.write_bytes(saved)
    resumed = await probe.resume(session.session_id)
    await resumed.driver.http.subscribe(resumed.session_id, resumed.driver.client_id)
    sync = await resumed.watch.expect("sync_session")
    assert [m["uuid"] for m in sync.data["messages"]] == [m["uuid"] for m in before]
    assert not path.exists()
    assert (await resumed.chat("epsilon")).data["result"] == "answer 5"
    after = resumed.history.messages()
    assert after[:-2] == before
    assert [m["content"] for m in after[-2:]] == ["epsilon", "answer 5"]
    assert [m.content for m in probe.last_request(COMPACT).context().messages] == [
        m["content"] for m in after[:-1]
    ]
    assert probe.requests.count(COMPACT) - requests_before == 1
    assert sum(not request.stream for request in probe.requests_for(COMPACT)) == 1


@pytest.mark.probe_env(
    models=[DISCARD], context_window_tokens=1000, keep_recent_tokens=400
)
async def test_manual_summary_requires_confirmed_discard_before_retry(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> None:
    register_compaction_script(
        probe,
        monkeypatch,
        DISCARD,
        [
            Turn.of(text=f"answer {n}", usage=Usage(prompt_tokens=tokens))
            for n, tokens in enumerate((300, 900, 1200, 200), 1)
        ],
        Turn.of(text="<summary>old candidate</summary>"),
        Turn.of(text="<summary>new manual result</summary>"),
    )
    session = await probe.session(model=DISCARD)
    for text in ("alpha", "beta", "gamma"):
        await session.chat(text)
    await wait_pending(probe, session)
    before = session.history
    path = before.aux_path(PENDING_KEY)
    # A directory blocks both unlink and atomic replacement, even as root.
    saved = path.rename(path.with_suffix(".saved"))
    path.mkdir()
    try:
        with pytest.raises(DriverHttpError) as failed:
            await session.compact()
        assert failed.value.status == 409
        assert "could not confirm pending compaction discard" in str(failed.value)
        assert session.history.active_chain() == before.active_chain()
        assert probe.requests.count(DISCARD) == 4
        session.watch.assert_never("compact_done")
    finally:
        path.rmdir()
        saved.rename(path)
    assert (await session.compact())["ok"]
    await session.watch.expect("compact_done")
    assert not path.exists()
    assert (await session.chat("delta")).data["result"] == "answer 4"
    context = probe.last_request(DISCARD).context()
    summary, user = context.messages
    assert summary.content and summary.content.startswith("[Compact] new manual result")
    assert "old candidate" not in summary.content
    assert user.content == "delta"
    assert len(session.watch.events("compact_done")) == 1


@pytest.mark.probe_env(models=[RESOURCES])
async def test_fork_loads_repaired_workspace_context_without_changing_parent(
    probe: Probe,
) -> None:
    probe.register(
        RESOURCES, Turn.of(text="first"), Turn.of(text="child"), Turn.of(text="parent")
    )
    http = probe.driver_required.http
    current = await http.request("GET", "/api/settings/get")
    document = current["values"]
    document["agents"][0].update(skills=["skills/[!_]*/SKILL.md"], rules=["rules/*.md"])
    saved = await http.request(
        "POST",
        "/api/settings/set",
        body={"base": current["fingerprint"], "document": document},
    )
    assert saved["ok"], saved
    rules = probe.workspace / "rules"
    rules.mkdir()
    (rules / "active.md").write_text("shared instruction", encoding="utf-8")
    (rules / ".private.md").write_text("private rule", encoding="utf-8")
    for name in ("draft", "_disabled"):
        directory = probe.workspace / "skills" / name
        directory.mkdir(parents=True)
        (directory / "SKILL.md").write_text(
            f"---\nname: {name}\ndescription: internal\n---\n", encoding="utf-8"
        )
    draft = probe.workspace / "skills" / "draft" / "SKILL.md"
    draft.write_bytes(b"\xff")
    session = await probe.session(
        model=RESOURCES, append_system_prompt="session prefix"
    )
    await session.chat("alpha")
    initial = probe.last_request(RESOURCES).context().system
    assert (
        initial
        and "session prefix" in initial
        and initial.endswith("shared instruction")
    )
    assert "private rule" not in initial and "internal" not in initial
    assert (await session.info())["skills"] == []

    draft.write_text("---\nname: draft\ndescription: 2.5\n---\n", encoding="utf-8")
    child = await session.fork("current")
    assert (await child.info())["skills"] == ["draft"]
    await child.chat("on branch")
    branch = probe.last_request(RESOURCES).context()
    assert branch.system and branch.system.startswith(initial + "\n\n# Agent Skills")
    assert "## draft\n2.5\n" in branch.system
    assert branch.texts("user") == ["alpha", "on branch"]
    await session.chat("on parent")
    parent = probe.last_request(RESOURCES).context()
    assert parent.system == initial
    assert parent.texts("user") == ["alpha", "on parent"]


@pytest.mark.probe_env(models=[RECOVER])
async def test_cold_fork_keeps_readable_turn_and_interrupt_after_damaged_tail(
    probe: Probe,
) -> None:
    probe.register(
        RECOVER,
        Turn.of(text="reply", usage=Usage(prompt_tokens=125)),
        Turn.of(text="continued"),
    )
    original = await probe.session(model=RECOVER)
    await original.chat("question")
    await original.watch.expect("done")
    await original.interrupt()
    await original.watch.expect("interrupted")
    source = "recover-readable-prefix"
    directory = probe.env.session_dir(source)
    directory.mkdir()
    (directory / "metadata.json").write_bytes(
        (original.session_dir / "metadata.json").read_bytes()
    )
    rows = original.history.records
    assistant = next(row for row in rows if row["role"] == "assistant")
    assistant["usage"].update(prompt_tokens=125, first_chunk_rt_ms=1.25)
    terminal = next(row for row in rows if row.get("type") == "turn_result")
    terminal.update(duration_ms=42, is_error=False)
    interrupted = rows[-1]
    assert interrupted["type"] == "interrupted"
    interrupted.update(created_at=1700000000000, session_id=source)
    damaged = [
        dict(assistant, uuid="bad-usage", usage={"stop_reason": []}),
        dict(assistant, uuid="bool-count", usage={"prompt_tokens": True}),
        dict(assistant, uuid="string-count", usage={"prompt_tokens": "125.0"}),
        dict(assistant, uuid="decimal-count", usage={"prompt_tokens": 125.0}),
        dict(assistant, uuid="string-time", usage={"first_chunk_rt_ms": "1.25"}),
        dict(terminal, uuid="string-duration", duration_ms="42.0"),
        dict(terminal, uuid="string-error", is_error="false"),
        dict(interrupted, uuid="bad-drop", dropped_request_ids=[None]),
    ]
    (directory / "history.jsonl").write_text(
        "".join(json.dumps(row) + "\n" for row in [*rows, *damaged]), encoding="utf-8"
    )
    before = (directory / "history.jsonl").read_bytes()
    http = probe.driver_required.http
    await http.resume_session(source)
    fork = await http.fork_session(source, "current")
    child = await probe.driver_required.attach(fork["session_id"])
    sync = (await child.watch.expect("sync_session")).data
    assert [m["content"] for m in sync["messages"]] == ["question", "reply"]
    assert sync["messages"][-1]["turn_result"] == {"is_error": False, "duration_ms": 42}
    (interrupt,) = sync["events"]
    assert interrupt["type"] == "interrupted"
    assert interrupt["created_at"] == "2023-11-14T22:13:20Z"
    assert interrupt["dropped_request_ids"] == []
    assert (directory / "history.jsonl").read_bytes() == before
    assert len(child.history.records) == len(rows)
    assert (await child.info())["context_stats"]["total_tokens"] == 125
    assert (await child.chat("follow up")).data["result"] == "continued"
    assert [m.content for m in probe.last_request(RECOVER).context().messages] == [
        "question",
        "reply",
        "follow up",
    ]
