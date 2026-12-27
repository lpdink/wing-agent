"""Check tool results against the files actually changed and the next model request."""

from __future__ import annotations

import asyncio
import errno
import os

import pytest

from wing_probe import Probe, Session, ToolCall, Turn

MODEL = "probe/tool-policy-changes"
pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]


def _result(session: Session, call_id: str, *, success: bool) -> str:
    (event,) = session.watch.events("tool_call_result", where={"tool_call_id": call_id})
    assert event.data["tool_success"] is success, event.data
    return str(event.data["tool_result"])


async def test_bash_stops_at_broken_rule_then_honors_repair_and_revocation(
    probe: Probe,
) -> None:
    read_logs = r"""(?ax) \A (?:head|tail)\b [ \t]+ -n [ \t]+ [1-9]\d{0,2}
        [ \t]+ logs/[\w-]+\.log \Z  # one log, at most 999 lines
    """
    # Stage only matching relative paths. The tightened policy excludes draft files.
    copy_rule = r"^cp examples/((?:[\w-]+/)*[\w.-]+\.(?ai:ini|json)) build/\1$"
    published_only = (
        r"^cp examples/((?:[\w-]+/)*[\w.-]+(?<!\.draft)\.(?ai:ini|json)) build/\1$"
    )
    http = probe.driver_required.http

    async def set_rules(*rules: str) -> None:
        current = await http.request("GET", "/api/settings/get")
        document = current["values"]
        document["safe_command_patterns"] = list(rules)
        saved = await http.request(
            "POST",
            "/api/settings/set",
            body={"base": current["fingerprint"], "document": document},
        )
        assert saved["ok"] is True, saved

    logs = probe.workspace / "logs"
    logs.mkdir()
    (logs / "build-1.log").write_text("start\nready\n", encoding="utf-8")
    samples = probe.workspace / "examples/api"
    samples.mkdir(parents=True)
    (samples / "demo.draft.INI").write_bytes(b"draft")
    (samples / "demo.INI").write_bytes(b"published")
    build = probe.workspace / "build/api"
    build.mkdir(parents=True)
    draft = build / "demo.draft.INI"
    copy = "cp examples/api/demo.draft.INI build/api/demo.draft.INI"
    # Keep the destination the same length so the backreference must compare names.
    mismatch = "cp examples/api/demo.INI build/api/data.INI"

    def bash(call_id: str, command: str) -> Turn:
        return Turn.of(tool_calls=[ToolCall("Bash", {"command": command}, id=call_id)])

    probe.register(
        MODEL,
        bash("log", "tail -n 1 logs/build-1.log"),
        bash("broken", copy),
        Turn.of(text="check the rules"),
        bash("fixed", copy),
        Turn.of(text="staged"),
        bash("published", "cp examples/api/demo.INI build/api/demo.INI"),
        bash("mismatch", mismatch),
        bash("revoked", copy),
        Turn.of(text="declined"),
    )
    session = await probe.session(model=MODEL, tools=["Bash"], yolo=False)
    await set_rules(read_logs, r"^git (?:status|diff))$", copy_rule)
    result = await session.chat("inspect and stage", within=15)
    assert result.data["subtype"] == "success", result.data
    assert _result(session, "log", success=True).endswith("\nready\n")
    failure = _result(session, "broken", success=False)
    assert "unbalanced parenthesis" in failure
    assert probe.last_request(MODEL).context().texts("tool")[-1] == failure
    assert not draft.exists()

    await set_rules(read_logs, copy_rule)
    assert (await session.chat("stage again", within=15)).data["subtype"] == "success"
    assert _result(session, "fixed", success=True).startswith("[exit code: 0")
    assert draft.read_bytes() == b"draft"
    draft.unlink()

    await set_rules(read_logs, published_only)
    await session.send("stage both versions and an extra copy")
    ask = await session.watch.expect("ask", within=15)
    assert ask.data["tool_call_id"] == "mismatch"
    assert mismatch in ask.data["questions"][0]["question"]
    assert _result(session, "published", success=True).startswith("[exit code: 0")
    assert (build / "demo.INI").read_bytes() == b"published"
    assert not (build / "data.INI").exists()
    await session.answer(ask, "n")

    ask = await session.watch.expect("ask", within=15)
    assert ask.data["tool_call_id"] == "revoked"
    assert copy in ask.data["questions"][0]["question"]
    rejected = "❌ Command rejected by user."
    assert _result(session, "mismatch", success=False) == rejected
    assert not (build / "data.INI").exists()
    assert not draft.exists()
    await session.answer(ask, "n")
    finished = await session.watch.expect("turn_result", within=15)
    assert finished.data["subtype"] == "success", finished.data
    assert _result(session, "revoked", success=False) == rejected
    receipts = probe.last_request(MODEL).context().messages_of("tool")[-2:]
    assert [(m.tool_call_id, m.content) for m in receipts] == [
        ("mismatch", rejected),
        ("revoked", rejected),
    ]
    assert len(session.watch.events("ask")) == 2
    assert not draft.exists()
    assert not (build / "data.INI").exists()
    assert (build / "demo.INI").read_bytes() == b"published"
    session.watch.assert_never("error")


async def test_grep_regex_must_be_converted_to_exact_text_before_edit(
    probe: Probe,
) -> None:
    target = probe.workspace / "deps.txt"
    original = "# 开发\nwidget[dev]==1.0\nwidget==1.0\n"
    target.write_text(original, encoding="utf-8")
    alias = probe.workspace / "requirements.txt"
    alias.symlink_to(target.name)
    pattern = r"^widget\[dev\]==1\.0$"
    query = {"path": alias.name, "pattern": pattern, "output_mode": "content"}
    match = {"path": alias.name, "old_string": "widget[dev]==1.0"}
    edit = {**match, "new_string": "widget[dev]==1.1"}
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall("Grep", query, id="find")]),
        Turn.of(tool_calls=[ToolCall("Edit", match, id="incomplete")]),
        Turn.of(
            tool_calls=[ToolCall("Edit", {**edit, "old_string": pattern}, id="regex")]
        ),
        Turn.of(text="use literal text"),
        Turn.of(tool_calls=[ToolCall("Edit", edit, id="literal")]),
        Turn.of(text="updated"),
    )
    session = await probe.session(model=MODEL, tools=["Grep", "Edit"])
    result = await session.chat("upgrade the dev dependency")
    assert result.data["subtype"] == "success", result.data
    assert (
        _result(session, "find", success=True) == "requirements.txt:2:widget[dev]==1.0"
    )
    incomplete = _result(session, "incomplete", success=False)
    assert "new_string" in incomplete
    failure = _result(session, "regex", success=False)
    assert (
        failure
        == f"edit: old_string not found in 3 lines\nfile starts with:\n{original.rstrip()}"
    )
    assert probe.last_request(MODEL).context().texts("tool")[-2:] == [
        incomplete,
        failure,
    ]
    assert target.read_bytes() == original.encode()
    session.watch.assert_never("diff_content")

    assert (await session.chat("use the exact line")).data["subtype"] == "success"
    assert _result(session, "literal", success=True).startswith("edit: ok @ line 2\n")
    updated = "# 开发\nwidget[dev]==1.1\nwidget==1.0\n"
    assert str(alias.readlink()) == target.name
    assert target.read_bytes() == updated.encode()
    (diff,) = session.watch.events("diff_content")
    assert diff.data["tool_call_id"] == "literal" and diff.data["path"] == str(alias)
    assert diff.data["old_text"] == original.rstrip()
    assert diff.data["new_text"] == updated.rstrip()
    session.watch.assert_never("error")


async def test_edit_delivers_replacement_to_fifo_consumer_in_place(
    probe: Probe,
) -> None:
    pipe = probe.workspace / "updates"
    os.mkfifo(pipe)
    original = pipe.stat()
    edit = {"path": pipe.name, "old_string": "debug", "new_string": "release"}
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall("Edit", edit, id="stream")]),
        Turn.of(text="sent"),
    )
    session = await probe.session(model=MODEL, tools=["Edit"])
    await session.send("update the build mode")
    async with asyncio.timeout(15):
        delay = 0.001
        while True:
            try:
                writer = os.open(pipe, os.O_WRONLY | os.O_NONBLOCK)
                break
            except OSError as exc:
                if exc.errno != errno.ENXIO:
                    raise
                await asyncio.sleep(delay)
                delay = min(delay * 2, 0.1)

    # The tool is reading. Attach the consumer before closing the input to signal EOF.
    try:
        payload = b"mode=debug\n"
        assert os.write(writer, payload) == len(payload)
        reader = os.open(pipe, os.O_RDONLY | os.O_NONBLOCK)
    finally:
        os.close(writer)
    try:
        finished = await session.watch.expect("turn_result", within=15)
        assert finished.data["subtype"] == "success", finished.data
        assert os.read(reader, 128) == b"mode=release\n"
        assert os.read(reader, 1) == b""
    finally:
        os.close(reader)
    assert pipe.is_fifo() and os.path.samestat(original, pipe.stat())
    assert _result(session, "stream", success=True).startswith("edit: ok @ line 1")
    (diff,) = session.watch.events("diff_content")
    assert diff.data["tool_call_id"] == "stream"
    assert (
        diff.data["old_text"] == "mode=debug"
        and diff.data["new_text"] == "mode=release"
    )
    session.watch.assert_never("error")


async def test_bash_reports_unsaved_preview_then_recovers_full_output(
    probe: Probe,
) -> None:
    payload = "开始" + "行" * 110_000 + "结束"
    (probe.workspace / "report").write_text(payload, encoding="utf-8")
    command = {"command": "cat report >&2; exit 7"}
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall("Bash", command, id="blocked")]),
        Turn.of(text="cannot save"),
        Turn.of(tool_calls=[ToolCall("Bash", command, id="retry")]),
        Turn.of(text="saved"),
    )
    session = await probe.session(model=MODEL, tools=["Bash"], yolo=False)

    async def run_report(call_id: str) -> str:
        await session.send("inspect the failed build")
        ask = await session.watch.expect("ask", within=15)
        assert ask.data["tool_call_id"] == call_id
        await session.answer(ask, "y")
        result = await session.watch.expect("turn_result", within=15)
        assert result.data["subtype"] == "success", result.data
        return _result(session, call_id, success=False)

    spills = probe.env.wing_home / "core" / "tmp"
    previous = (
        spills.rename(probe.env.root / "previous-tmp") if spills.exists() else None
    )
    try:
        spills.write_bytes(b"occupied")
        preview = await run_report("blocked")
        assert spills.read_bytes() == b"occupied"
    finally:
        spills.unlink(missing_ok=True)
        if previous is not None:
            previous.rename(spills)
    assert preview.startswith("[exit code: 7 |")
    assert len(preview) < 2000 and "full result saved to" not in preview
    assert "\n[stderr] 开始" in preview and preview.endswith("结束")
    assert (
        f"original length: {len(payload)} chars, full result could not be saved to disk."
        in preview
    )
    assert probe.last_request(MODEL).context().texts("tool") == [preview]

    existing = set(spills.glob("wing_truncated_*.txt"))
    retry = await run_report("retry")
    (saved,) = set(spills.glob("wing_truncated_*.txt")) - existing
    assert retry.startswith("[exit code: 7 |")
    assert f"full result saved to: {saved}." in retry
    assert probe.last_request(MODEL).context().texts("tool")[-1] == retry
    assert saved.read_bytes() == payload.encode()
    session.watch.assert_never("error")
