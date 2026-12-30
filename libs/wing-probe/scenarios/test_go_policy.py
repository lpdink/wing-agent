"""Bash decisions and unknown legacy settings observed from a running gateway."""

from __future__ import annotations

import json

import pytest
import yaml

from wing_probe import Probe, ToolCall, Turn

MODEL = "probe/go-policy"
pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]
RETIRED = {
    "safe_command_patterns": [".*", "[private-rule"],
    "hooks": ["~private-invalid-user/*.py", "private-handler*.py"],
}


def _assert_clean(text: str) -> None:
    assert "已失效" not in text
    assert "safe_command_patterns" not in text and "hooks" not in text
    assert "private-" not in text


async def test_retired_settings_survive_restart_reload_and_save(probe: Probe) -> None:
    path = probe.env.config_path
    document = yaml.safe_load(path.read_text(encoding="utf-8"))
    document.update(RETIRED)
    document["future"] = {"private-extra": [None, "on", 9223372036854775809]}
    provider = document["providers"][0]
    provider["api_key"] = "private-policy-key"
    provider["extra_body"] = {"generation": {"z": 9223372036854775809, "a": [3, 2, 1]}}
    document["log"]["level"] = "ERROR"
    marker = probe.env.root / "hook-ran"
    (probe.env.root / "private-handler.py").write_text(
        f"from pathlib import Path\nPath({str(marker)!r}).touch()\n", encoding="utf-8"
    )
    probe.env.config_text = yaml.safe_dump(document, sort_keys=False)
    await probe.restart_gateway()
    _assert_clean(probe.env.log_path.read_text(encoding="utf-8"))
    http = probe.driver_required.http
    schema = await http.request("GET", "/api/settings/schema")
    current = await http.request("GET", "/api/settings/get")
    assert not current["setup_mode"] and current["problems"] == []
    assert "private-" not in json.dumps(current)
    for key in RETIRED:
        assert key not in json.dumps(schema) and key not in current["values"]
    assert current["values"]["providers"][0]["api_key"] is None
    assert current["secrets"]["providers[0].api_key"]["state"] == "set"
    assert "future" not in current["values"]
    reload = await http.request("POST", "/api/system/reload")
    assert reload["ok"] is True
    steps = {item["name"]: item["detail"] for item in reload["results"]}
    assert steps["config.yaml"] is None
    _assert_clean(json.dumps(reload, ensure_ascii=False))

    values = current["values"]
    values.update({"safe_command_patterns": [], "hooks": ["private-new"], "yolo": True})
    saved = await http.request(
        "POST",
        "/api/settings/set",
        body={"document": values, "base": current["fingerprint"]},
    )
    assert saved["ok"] and saved["reload"]["ok"]
    assert saved["changed"] == ["yolo"] and saved["restart_required"] == []
    assert saved["warnings"] == []
    _assert_clean(json.dumps(saved, ensure_ascii=False))
    written = yaml.safe_load(path.read_text(encoding="utf-8"))
    assert written == document | {"yolo": True}
    assert list(written["providers"][0]["extra_body"]["generation"]) == ["z", "a"]
    assert (
        path.with_suffix(".yaml.bak").read_text(encoding="utf-8")
        == probe.env.config_text
    )
    assert not marker.exists()

    probe.register(MODEL, _bash("direct", "printf yes > direct"), Turn.of(text="done"))
    session = await probe.session(model=MODEL, tools=["Bash"])
    assert (await session.chat("run", within=15)).data["result"] == "done"
    session.watch.assert_never("ask")
    probe.files.assert_content("direct", equals="yes")
    request = probe.last_request(MODEL)
    assert request.headers["authorization"] == "Bearer private-policy-key"
    assert request.body["generation"] == provider["extra_body"]["generation"]
    assert not marker.exists()


def _bash(call_id: str, command: str) -> Turn:
    return Turn.of(tool_calls=[ToolCall("Bash", {"command": command}, id=call_id)])


async def test_each_bash_call_requires_its_own_decision(probe: Probe) -> None:
    path = probe.env.config_path
    document = yaml.safe_load(path.read_text(encoding="utf-8"))
    document.update(RETIRED, yolo=True)
    path.write_text(yaml.safe_dump(document, sort_keys=False), encoding="utf-8")
    reload = await probe.driver_required.http.request("POST", "/api/system/reload")
    assert reload["ok"] is True
    assert reload["results"][0]["detail"] is None
    _assert_clean(json.dumps(reload, ensure_ascii=False))
    command = "printf A >> result;\nprintf B >> result"
    calls = ["once", "denied", "unanswered", "cancelled"]
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[ToolCall("Bash", {"command": command}, id=k) for k in calls]
        ),
        _bash("again", command),
        _bash("elevate", "printf C >> result"),
        _bash("direct", "printf D >> result"),
        Turn.of(text="done"),
    )
    session = await probe.session(model=MODEL, tools=["Bash"], yolo=False)
    await session.send("run in parallel")
    watch = session.watch
    for _ in calls:
        ask = await watch.expect("ask", within=15)
        (question,) = ask.data["questions"]
        assert question["header"] == "Dangerous command"
        assert command in question["question"]
        assert [option["label"] for option in question["options"]] == ["y", "n", "yolo"]
    assert {event.data["tool_call_id"] for event in watch.events("ask")} == set(calls)
    probe.files.assert_missing("result")
    await session.answer("once", "y")
    retry = await watch.expect("ask", within=15)
    assert retry.data["tool_call_id"] == "once"
    probe.files.assert_missing("result")
    for call_id, answer in (
        ("cancelled", "__wing_ask_cancelled__"),
        ("denied", "Dangerous command: n"),
        ("unanswered", "Dangerous command: \x1f(user did not answer)\x1c"),
    ):
        await session.answer(call_id, answer)
        event = await watch.expect("tool_call_result", within=15)
        assert event.data["tool_call_id"] == call_id
        assert event.data["tool_success"] is False
        assert event.data["tool_result"] == "❌ Command rejected by user."
        probe.files.assert_missing("result")
    await session.answer("once", "first line\u2028\x1fDangerous command: \u3000Y\x1f")
    assert (await watch.expect("ask", within=15)).data["tool_call_id"] == "again"
    probe.files.assert_content("result", equals="AB")
    await session.answer("again", "Dangerous command: n")
    assert (await watch.expect("ask", within=15)).data["tool_call_id"] == "elevate"
    await session.answer("elevate", "Dangerous command: \x1fYoLo\x1c")
    assert (await watch.expect("turn_result", within=15)).data["result"] == "done"
    probe.files.assert_content("result", equals="ABCD")
    assert len(watch.events("ask")) == len(calls) + 3
    assert [
        e.data["tool_call_id"]
        for e in watch.events("tool_execution_timing")
        if e.data["timing"]["running"]
    ] == ["once", "elevate", "direct"]
    session.history.assert_tool_pairing()
    watch.assert_never("error")


async def test_interrupted_approval_never_spawns_bash(probe: Probe) -> None:
    probe.register(MODEL, _bash("waiting", "printf unexpected > interrupted"))
    session = await probe.session(model=MODEL, tools=["Bash"], yolo=False)
    await session.send("wait")
    assert (await session.watch.expect("ask", within=15)).data[
        "tool_call_id"
    ] == "waiting"
    assert (await session.interrupt())["ok"] is True
    await session.watch.expect("interrupted", within=15)
    (settled,) = session.watch.events("ask_settled")
    assert settled.data["state"] == "interrupted"
    session.watch.assert_never("tool_execution_timing")
    probe.files.assert_missing("interrupted")


async def test_numeric_inputs_do_not_change_permissions_or_question_ids(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    current = await http.request("GET", "/api/settings/get")
    original = probe.env.config_path.read_bytes()
    values = current["values"]
    values["agents"][0]["yolo"] = "exact-decimal"
    payload = json.dumps({"base": current["fingerprint"], "document": values}).replace(
        '"exact-decimal"', "1.00000000000000001"
    )
    rejected = await http.request(
        "POST",
        "/api/settings/set",
        content=payload.encode(),
        headers={"content-type": "application/json"},
    )
    assert rejected["ok"] is False and rejected["reload"] is None
    assert [p["path"] for p in rejected["problems"]] == ["agents[0].yolo"]
    assert probe.env.config_path.read_bytes() == original

    ids = [9007199254740992, 9007199254740993]
    questions = [{"id": i, "question": "Continue?"} for i in ids]
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[
                ToolCall("AskUserQuestion", {"questions": questions}, id="numbers")
            ]
        ),
        _bash("verify", "printf unexpected > unexpected"),
        Turn.of(text="finished"),
    )
    session = await probe.session(model=MODEL, tools=["Bash", "AskUserQuestion"])
    await session.send("check numbers")
    first = await session.watch.expect("ask", within=15)
    assert [q["id"] for q in first.data["questions"]] == [str(i) for i in ids]
    await session.answer("numbers", "\n".join(f"{i}: yes" for i in ids))
    verify = await session.watch.expect("ask", within=15)
    assert verify.data["tool_call_id"] == "verify"
    await session.answer(verify, "n")
    assert (await session.watch.expect("turn_result", within=15)).data[
        "result"
    ] == "finished"
    probe.files.assert_missing("unexpected")
