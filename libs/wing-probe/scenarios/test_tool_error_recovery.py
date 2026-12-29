"""Tool failures must reach the next model request without poisoning a retry."""

from __future__ import annotations

import asyncio
import errno
import os

import pytest

from wing_probe import Probe, Session, ToolCall, ToolHost, Turn

MODEL = "probe/tool-error-recovery"
pytestmark = [
    pytest.mark.asyncio,
    pytest.mark.timeout(120),
    pytest.mark.probe_env(models=[MODEL]),
]


def _result(session: Session, call_id: str, *, success: bool) -> str:
    (event,) = session.watch.events("tool_call_result", where={"tool_call_id": call_id})
    assert event.data["tool_success"] is success, event.data
    return str(event.data["tool_result"])


def _assert_retry_context(probe: Probe, expected: dict[str, str]) -> None:
    messages = probe.context(MODEL, 1).messages_of("tool")
    assert len(messages) == len(expected), messages
    assert {m.tool_call_id: m.content for m in messages} == expected


async def test_remote_error_is_isolated_from_parallel_call_and_retry(
    probe: Probe,
) -> None:
    in_flight = asyncio.Barrier(2)

    async def lookup(key: str) -> str:
        if key != "fixed":
            await asyncio.wait_for(in_flight.wait(), timeout=10)
        if key == "missing":
            raise ValueError()
        return f"value:{key}"

    host = ToolHost("records", probe.env.gateway_url, started_at=probe.env.started_at)
    host.add_tool(
        "lookup", lookup, llm_name="Fetch", params=[{"name": "key", "type": "string"}]
    )
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[
                ToolCall("Fetch", {"key": "missing"}, id="bad"),
                ToolCall("Fetch", {"key": "known"}, id="good"),
            ]
        ),
        Turn.of(tool_calls=[ToolCall("Fetch", {"key": "fixed"}, id="retry")]),
        Turn.of(text="recovered"),
    )
    try:
        await host.start()
        session = await probe.session(model=MODEL, tools=["records.lookup"], yolo=True)
        assert (await session.chat("fetch both records")).data["subtype"] == "success"
        expected = {
            "bad": "remote tool error",
            "good": "value:known",
            "retry": "value:fixed",
        }
        for call_id, text in expected.items():
            assert _result(session, call_id, success=call_id != "bad") == text
        _assert_retry_context(probe, {"bad": expected["bad"], "good": expected["good"]})
        assert len(host.calls) == len(host.sent_results) == 3
        by_key = {
            call.arguments["key"]: call.call_id for call in host.calls_named("lookup")
        }
        assert {
            frame["call_id"]: (frame["is_error"], frame["result"])
            for frame in host.sent_results
        } == {
            by_key["missing"]: (True, ""),
            by_key["known"]: (False, "value:known"),
            by_key["fixed"]: (False, "value:fixed"),
        }
        assert {
            m["tool_call_id"]: m["content"]
            for m in session.history.messages()
            if m["role"] == "tool"
        } == expected
        messages = probe.context(MODEL, 2).messages_of("tool")
        assert {m.tool_call_id: m.content for m in messages} == expected
        session.history.assert_tool_pairing()
        session.watch.assert_never("error")
    finally:
        await host.close()


@pytest.mark.probe_env(
    models=[MODEL], env_overrides={"RIPGREP_CONFIG_PATH": os.devnull}
)
async def test_grep_bad_limits_and_zero_window_allow_a_bounded_retry(
    probe: Probe,
) -> None:
    (probe.workspace / "report.txt").write_text(
        "match one\nmatch two\n", encoding="utf-8"
    )
    query = {"pattern": "match", "path": "report.txt", "output_mode": "content"}
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[
                ToolCall("Grep", {**query, "head_limit": limit}, id=key)
                for key, limit in [("null", None), ("text", "all"), ("zero", 0)]
            ]
        ),
        Turn.of(tool_calls=[ToolCall("Grep", {**query, "head_limit": 1}, id="retry")]),
        Turn.of(text="done"),
    )
    session = await probe.session(model=MODEL, tools=["Grep"])
    assert (await session.chat("search with a limit")).data["subtype"] == "success"
    expected = {
        "text": "grep: head_limit must be an integer, got 'all'",
        "null": "grep: head_limit must be an integer, got None",
        "zero": "\n[... truncated at 0 results]",
    }
    for key, text in expected.items():
        assert _result(session, key, success=key == "zero") == text
    _assert_retry_context(probe, expected)
    assert (
        _result(session, "retry", success=True)
        == "report.txt:1:match one\n[... truncated at 1 results]"
    )
    session.history.assert_tool_pairing()
    session.watch.assert_never("error")


async def test_fifo_edit_miss_leaves_pipe_intact_and_regular_edit_can_follow(
    probe: Probe,
) -> None:
    pipe = probe.workspace / "incoming"
    os.mkfifo(pipe)
    note = probe.workspace / "note"
    note.write_text("before", encoding="utf-8")
    args = {"old_string": "before", "new_string": "after"}
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall("Edit", {**args, "path": "incoming"}, id="pipe")]),
        Turn.of(tool_calls=[ToolCall("Edit", {**args, "path": "note"}, id="retry")]),
        Turn.of(text="done"),
    )
    session = await probe.session(model=MODEL, tools=["Edit"])

    async def feed_reader() -> None:
        # A nonblocking open succeeds only when the gateway has opened its read end.
        async with asyncio.timeout(15):
            delay = 0.001
            while True:
                try:
                    fd = os.open(pipe, os.O_WRONLY | os.O_NONBLOCK)
                except OSError as exc:
                    if exc.errno != errno.ENXIO:
                        raise
                    await asyncio.sleep(delay)
                    delay = min(delay * 2, 0.1)
                else:
                    with os.fdopen(fd, "wb") as stream:
                        stream.write(b"no match\n")
                    return

    async with asyncio.TaskGroup() as tasks:
        tasks.create_task(feed_reader())
        result = await session.chat("edit stream then note")
        assert result.data["subtype"] == "success", result.data
    failure = _result(session, "pipe", success=False)
    assert (
        failure == "edit: old_string not found in 1 lines\nfile starts with:\nno match"
    )
    _assert_retry_context(probe, {"pipe": failure})
    assert pipe.is_fifo()
    assert _result(session, "retry", success=True).startswith("edit: ok @ line 1")
    (diff,) = session.watch.events("diff_content")
    assert diff.data["tool_call_id"] == "retry"
    assert diff.data["old_text"] == "before" and diff.data["new_text"] == "after"
    assert note.read_text(encoding="utf-8") == "after"
    session.watch.assert_never("error")


async def test_bash_reasks_for_quoted_log_read_after_rejected_redirect(
    probe: Probe,
) -> None:
    raw = b"prefix\xe0\x80\x80\npartial\xf0\x9f\x92"
    (probe.workspace / "记录.log").write_bytes(raw)
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[
                ToolCall("Bash", {"command": "cat '记录.log' > copy"}, id="redirect")
            ]
        ),
        Turn.of(
            tool_calls=[ToolCall("Bash", {"command": 'cat "记录.log"'}, id="read")]
        ),
        Turn.of(text="done"),
    )
    session = await probe.session(model=MODEL, tools=["Bash"], yolo=False)
    await session.send("read the log without making a copy")
    ask = await session.watch.expect("ask", within=15)
    assert ask.data["tool_call_id"] == "redirect"
    assert "cat '记录.log' > copy" in ask.data["questions"][0]["question"]
    probe.files.assert_missing("copy")
    await session.answer(ask, "n")
    read = await session.watch.expect("ask", within=15)
    assert read.data["tool_call_id"] == "read"
    assert 'cat "记录.log"' in read.data["questions"][0]["question"]
    probe.files.assert_missing("copy")
    await session.answer(read, "y")
    finished = await session.watch.expect("turn_result", within=20)
    assert finished.data["subtype"] == "success", finished.data
    assert len(session.watch.events("ask")) == 2
    rejected = _result(session, "redirect", success=False)
    assert rejected == "❌ Command rejected by user."
    _assert_retry_context(probe, {"redirect": rejected})
    probe.files.assert_missing("copy")
    output = _result(session, "read", success=True)
    assert output.partition("\n")[2] == raw.decode("utf-8", errors="replace")
    assert probe.context(MODEL, 2).texts("tool")[-1] == output
    session.watch.assert_never("error")


async def test_interrupt_discards_both_bash_spills_before_retry(probe: Probe) -> None:
    spills = probe.env.wing_home / "core" / "tmp"
    (probe.workspace / "large").write_bytes(b"x" * 128_000)
    hold = probe.workspace / "hold"
    # The shell may outlive the gateway and its timeout if the probe fails early.
    command = (
        "cat large; cat large >&2; i=0; "
        'while [ -f hold ] && [ "$i" -lt 400 ]; '
        "do i=$((i+1)); sleep 0.05; done"
    )
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[
                ToolCall("Bash", {"command": command, "timeout": 30}, id="blocked")
            ]
        ),
        Turn.of(
            tool_calls=[ToolCall("Bash", {"command": "printf resumed"}, id="retry")]
        ),
        Turn.of(text="done"),
    )
    session = await probe.session(model=MODEL, tools=["Bash"], yolo=True)
    hold.touch()
    try:
        await session.send("capture the streams")
        await session.watch.expect("tool_call", within=15)
        async with asyncio.timeout(15):
            delay = 0.001
            while len(list(spills.glob("wing_truncated_*.txt"))) < 2:
                await asyncio.sleep(delay)
                delay = min(delay * 2, 0.1)
        assert (await session.interrupt())["ok"] is True
        await session.watch.expect("interrupted", within=15)
    finally:
        hold.unlink(missing_ok=True)
    assert (
        _result(session, "blocked", success=False) == "Tool call interrupted by user."
    )
    async with asyncio.timeout(15):
        delay = 0.001
        while (await session.info())["status"] != "idle":
            await asyncio.sleep(delay)
            delay = min(delay * 2, 0.1)
    assert not list(spills.glob("wing_truncated_*.txt"))
    assert (await session.chat("try again")).data["subtype"] == "success"
    assert _result(session, "retry", success=True).endswith("\nresumed")
    assert probe.context(MODEL, 1).texts("tool") == ["Tool call interrupted by user."]
    session.history.assert_tool_pairing()
    session.watch.assert_never("error")


async def test_bad_option_group_is_model_visible_before_a_corrected_question(
    probe: Probe,
) -> None:
    question = {"question": "Which region?", "options": ["East", "West"]}
    malformed = {**question, "options": [question["options"]]}
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[
                ToolCall("AskUserQuestion", {"questions": [malformed]}, id="nested")
            ]
        ),
        Turn.of(
            tool_calls=[
                ToolCall("AskUserQuestion", {"questions": [question]}, id="fixed")
            ]
        ),
        Turn.of(text="done"),
    )
    session = await probe.session(model=MODEL, tools=["AskUserQuestion"])
    await session.send("choose a region")
    ask = await session.watch.expect("ask", within=15)
    assert ask.data["tool_call_id"] == "fixed"
    failure = _result(session, "nested", success=False)
    assert failure == "Question 'q1' has a malformed option: ['East', 'West']"
    assert probe.context(MODEL, 1).texts("tool") == [failure]
    await session.answer(ask, "West")
    finished = await session.watch.expect("turn_result", within=20)
    assert finished.data["subtype"] == "success", finished.data
    assert _result(session, "fixed", success=True) == "West"
    assert len(session.watch.events("ask")) == 1
    session.watch.assert_never("error")


async def test_rejected_edit_preserves_all_matches_for_retry(probe: Probe) -> None:
    args = {"path": "report", "old_string": "draft", "new_string": "final"}
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Write",
                    {"path": "report", "content": "draft\ndraft\n"},
                    id="create",
                )
            ]
        ),
        Turn.of(
            tool_calls=[ToolCall("Edit", {**args, "replace_all": None}, id="broken")]
        ),
        Turn.of(
            tool_calls=[ToolCall("Edit", {**args, "replace_all": True}, id="retry")]
        ),
        Turn.of(text="finished"),
    )
    session = await probe.session(model=MODEL, tools=["Write", "Edit"])
    result = await session.chat("finalize both entries")
    assert result.data["subtype"] == "success", result.data
    created = _result(session, "create", success=True)
    failure = _result(session, "broken", success=False)
    assert (
        failure == "Error executing tool 'Edit': invalid null argument: 'replace_all'"
    )
    assert probe.context(MODEL, 2).texts("tool") == [created, failure]
    assert _result(session, "retry", success=True).startswith(
        "edit: ok (2 replacements)"
    )
    assert [e.data["tool_call_id"] for e in session.watch.events("diff_content")] == [
        "create",
        "retry",
        "retry",
    ]
    probe.files.assert_content("report", equals="final\nfinal\n")
    session.history.assert_tool_pairing()
    session.watch.assert_never("error")
