"""Tool selection and cache behavior against a real Gateway and captured provider requests."""

import asyncio
import json
from copy import deepcopy

import pytest
from _sdk_helpers import results_of
from test_scoped_tools import ARGS, MODEL, NAME, SCHEMA, _configure, _host
from test_tool_hot_switch import _rehydrate, _reminder_texts, _reminder_tool_names

from wing_probe import DriverHttpError, Probe, ToolCall, ToolHost, Turn

pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]
REF = f"shared-host.{NAME}"


def declarations(probe: Probe, index: int) -> str:
    return json.dumps(
        probe.request(MODEL, index).body.get("tools", []),
        ensure_ascii=False,
        separators=(",", ":"),
    )


@pytest.mark.parametrize("change", ["top", "nested", "integer", "array"])
async def test_remote_contract_after_reconnect(probe: Probe, change: str) -> None:
    await _configure(probe)
    probe.register(
        MODEL,
        Turn.of(text="seed"),
        Turn.of(tool_calls=[ToolCall(NAME, ARGS, id="again")]),
        Turn.of(text="done"),
    )
    first = await _host(probe)
    try:
        session = await probe.session(model=MODEL, tools=[REF])
        await session.chat("seed")
        published = probe.request(MODEL, 0).body["tools"][0]["function"]["parameters"]
        assert json.dumps(published) == json.dumps(SCHEMA)
    finally:
        await first.close()

    schema = deepcopy(SCHEMA)
    props = schema["properties"]
    if change == "top":
        schema = dict(reversed(list(SCHEMA.items())))
    elif change == "nested":
        props["target"] = dict(reversed(list(props["target"].items())))
        schema["properties"] = dict(reversed(list(props.items())))
    elif change == "integer":
        props["limit"]["const"] -= 1
    else:
        props["target"]["properties"]["kind"]["enum"].reverse()
    replacement = await _host(probe, schema=schema)
    try:
        if change != "top":
            await _rehydrate(probe, session)
        compatible = change in ("top", "nested")
        info = await session.info()
        assert info["tool_refs"] == [REF]
        assert info["tools"] == ([NAME] if compatible else [])
        assert (await session.chat("again")).data["subtype"] == "success"
        result = results_of(session)["again"]
        assert result["tool_success"] is compatible, result
        if compatible:
            assert result["tool_result"] == "executed:1"
            assert [call.arguments for call in replacement.calls_named(NAME)] == [ARGS]
        else:
            assert result["tool_result"] == f"Tool contract has changed: {REF}"
            assert not replacement.calls
        for i in range(3):
            assert declarations(probe, i) == declarations(probe, 0)
            assert not _reminder_texts(probe.context(MODEL, i))
        probe.history(session).assert_tool_pairing()
    finally:
        await replacement.close()


async def test_offline_compact_and_reconnect(probe: Probe) -> None:
    await _configure(probe)
    host = await _host(probe)
    s = await probe.session(model=MODEL, tools=["Read", REF])
    probe.register(
        MODEL,
        Turn.of(text="ok"),
        Turn.of(tool_calls=[ToolCall(NAME, ARGS, id="down")]),
        Turn.of(text="continue"),
        Turn.of(text="<summary>tiny</summary>"),
        Turn.of(text="offline"),
        Turn.of(tool_calls=[ToolCall(NAME, ARGS, id="back")]),
        Turn.of(text="recovered"),
    )
    await s.chat("start")
    await host.close()
    await s.chat("offline")
    await s.compact()
    await s.watch.expect("compact_done", within=15)
    await _rehydrate(probe, s)
    await s.chat("after compact")
    host = await _host(probe)
    try:
        await s.chat("back")
        assert results_of(s)["back"]["tool_result"] == "executed:1"
        assert results_of(s)["down"]["tool_success"] is False
        assert len(host.calls_named(NAME)) == 1
        assert (await s.info())["tool_refs"] == ["Read", REF]
        for i in range(7):
            assert _reminder_texts(probe.context(MODEL, i)) == []
            assert declarations(probe, i) == declarations(probe, 0), i
    finally:
        await host.close()


async def test_offline_result_is_not_permission_error(probe: Probe) -> None:
    await _configure(probe)
    host = await _host(probe)
    s = await probe.session(model=MODEL, tools=["Read", REF])
    probe.register(
        MODEL,
        Turn.of(text="ok"),
        Turn.of(tool_calls=[ToolCall(NAME, ARGS, id="down")]),
        Turn.of(text="after"),
    )
    await s.chat("start")
    await host.close()
    await s.chat("offline")
    result = results_of(s)["down"]
    assert result["tool_success"] is False
    message = result["tool_result"].lower()
    assert "permission" not in message and (
        "not available" in message or "unavailable" in message or "offline" in message
    ), message


async def test_remove_and_readd_remote(probe: Probe) -> None:
    await _configure(probe)
    host = await _host(probe)
    http = probe.driver_required.http
    try:
        s = await probe.session(model=MODEL, tools=["Read", REF])
        probe.register(
            MODEL,
            Turn.of(text="one"),
            Turn.of(tool_calls=[ToolCall(NAME, ARGS, id="removed")]),
            Turn.of(text="failed"),
            Turn.of(tool_calls=[ToolCall(NAME, ARGS, id="added")]),
            Turn.of(text="ok"),
        )
        await s.chat("one")
        await http.update_session(s.session_id, tools_remove=[REF])
        await s.chat("two")
        assert results_of(s)["removed"][
            "tool_success"
        ] is False and not host.calls_named(NAME)
        assert results_of(s)["removed"]["tool_result"] == f"Tool is not selected: {REF}"
        await http.update_session(s.session_id, tools_add=[REF])
        await s.chat("three")
        assert (
            results_of(s)["added"]["tool_success"] is True
            and len(host.calls_named(NAME)) == 1
        )
        assert [len(_reminder_texts(probe.context(MODEL, i))) for i in range(5)] == [
            0,
            1,
            1,
            2,
            2,
        ]
        assert all(declarations(probe, i) == declarations(probe, 0) for i in range(5))
    finally:
        await host.close()


async def test_builtin_reverse_delta_and_noop(probe: Probe) -> None:
    await _configure(probe)
    http = probe.driver_required.http
    s = await probe.session(model=MODEL, tools=["Read", "Grep"])
    probe.register(MODEL, *[Turn.of(text="ok") for _ in range(4)])
    await s.chat("start")
    await http.update_session(s.session_id, tools_remove=["Grep"])
    await s.chat("remove")
    for _ in range(2):
        await http.update_session(s.session_id, tools_add=["Grep"])
        await s.chat("add")
    assert [len(_reminder_texts(probe.context(MODEL, i))) for i in range(4)] == [
        0,
        1,
        2,
        2,
    ]
    assert "Added: Grep" in _reminder_texts(probe.context(MODEL, 3))[-1]
    assert all(declarations(probe, i) == declarations(probe, 0) for i in range(4))


async def test_offline_batch_aside_fork_and_two_compacts(probe: Probe) -> None:
    await _configure(probe)
    host = await _host(probe)
    http = probe.driver_required.http
    probe.register(
        MODEL,
        Turn.of(text="seed"),
        Turn.of(text="aside answer"),
        Turn.of(tool_calls=[ToolCall(NAME, ARGS, id="child-offline")]),
        Turn.of(text="child done"),
        Turn.of(text="<summary>still selected</summary>"),
        Turn.of(text="after first"),
        Turn.of(text="<summary>now removed</summary>"),
        Turn.of(text="after second"),
    )
    try:
        session = await probe.session(model=MODEL, tools=["Read", REF])
        await session.chat("seed")
    finally:
        await host.close()
    sid = session.session_id
    before = (await session.get())["messages"]
    await http.update_session(
        sid, tools_add=[REF, "default.Read"], tools_remove=[REF, "Read"]
    )
    await session.set_tools(["default.Read", REF])
    with pytest.raises(DriverHttpError) as rejected:
        await http.update_session(
            sid, tools_remove=[REF], tools_add=["Write", "unknown.tool"]
        )
    assert rejected.value.status == 400
    assert (await session.get())["messages"] == before
    assert (await session.info())["tool_refs"] == ["Read", REF]
    await http.update_session(sid, tools_add=["Write"], tools_remove=["default.Read"])
    assert (await session.aside("check"))["content"] == "aside answer"
    reminder = _reminder_texts(probe.context(MODEL, 1))
    assert (
        len(reminder) == 1
        and "Removed: Read" in reminder[0]
        and "Added: Write" in reminder[0]
    )
    assert _reminder_tool_names(reminder[0]) == ["Write", NAME]
    schemas = [
        json.loads(line)["function"]
        for line in reminder[0].splitlines()
        if line.startswith("{")
    ]
    assert schemas[-1]["name"] == NAME and schemas[-1]["parameters"] == SCHEMA
    child = await session.fork("current")
    await _rehydrate(probe, child)
    await child.chat("child")
    assert (
        results_of(child)["child-offline"]["tool_result"]
        == "Tool host is not available: shared-host"
    )
    assert (await child.info())["tool_refs"] == [REF, "Write"]
    await session.compact()
    await session.watch.expect("compact_done", within=15)
    await probe.restart_gateway()
    session = await probe.resume(sid)
    await session.chat("after first")
    await probe.driver_required.http.update_session(sid, tools_remove=[REF])
    await session.compact()
    await session.watch.expect("compact_done", within=15)
    await _rehydrate(probe, session)
    await session.chat("after second")
    assert all(declarations(probe, i) == declarations(probe, 0) for i in range(5))
    assert probe.context(MODEL, 5).tool_names == ["Write", NAME]
    assert declarations(probe, 6) == declarations(probe, 5)
    assert probe.context(MODEL, 7).tool_names == ["Write"]
    for i in (5, 7):
        assert not _reminder_texts(probe.context(MODEL, i))
    assert (await session.info())["tool_refs"] == ["Write"]


async def test_replacement_contract_and_window_name_reservation(probe: Probe) -> None:
    await _configure(probe)
    first = await _host(probe)
    probe.register(
        MODEL,
        Turn.of(text="seed"),
        Turn.of(tool_calls=[ToolCall(NAME, ARGS, id="changed")]),
        Turn.of(text="blocked"),
        Turn.of(tool_calls=[ToolCall(NAME, ARGS, id="removed")]),
        Turn.of(text="still blocked"),
    )
    try:
        session = await probe.session(model=MODEL, tools=["Read", REF])
        await session.chat("seed")
    finally:
        await first.close()
    replacement = ToolHost(
        "shared-host", probe.env.gateway_url, started_at=probe.env.started_at
    )
    replacement.add_tool(
        NAME, lambda: "wrong", input_schema={"type": "object", "properties": {}}
    )
    await replacement.start()
    other = await _host(probe, "other-host")
    try:
        await _rehydrate(probe, session)
        await session.chat("changed")
        failed = results_of(session)["changed"]
        assert (
            failed["tool_success"] is False
            and "contract has changed" in failed["tool_result"]
        )
        await session.set_tools(["Read"])
        await _rehydrate(probe, session)
        with pytest.raises(DriverHttpError) as rejected:
            await session.set_tools(["Read", f"other-host.{NAME}"])
        assert (
            rejected.value.status == 400
            and "LLM name collision" in rejected.value.call.response["detail"]
        )
        await session.chat("removed")
        assert (
            results_of(session)["removed"]["tool_result"]
            == f"Tool is not selected: {REF}"
        )
        assert not replacement.calls_named(NAME) and not other.calls_named(NAME)
        assert (await session.info())["tool_refs"] == ["Read"]
        assert all(declarations(probe, i) == declarations(probe, 0) for i in range(5))
        assert len(_reminder_texts(probe.context(MODEL, 4))) == 1
        probe.history(session).assert_tool_pairing()
    finally:
        await replacement.close()
        await other.close()


async def test_first_template_host_appearance_waits_for_compact(probe: Probe) -> None:
    template = {"name": "delayed", "model": MODEL, "tools": ["Read", REF]}
    await _configure(probe, templates=[template])
    session = await probe.session(template="delayed")
    assert (await session.info())["tool_refs"] == ["Read", REF]
    probe.register(
        MODEL,
        Turn.of(text="first"),
        Turn.of(tool_calls=[ToolCall(NAME, ARGS, id="late")]),
        Turn.of(text="online"),
        Turn.of(text="cold"),
        Turn.of(text="<summary>ready</summary>"),
        Turn.of(text="after"),
    )
    await session.chat("before registration")
    assert probe.context(MODEL, 0).tool_names == ["Read"]
    await probe.driver_required.http.update_session(
        session.session_id, tools_add=["Write"]
    )
    host = await _host(probe)
    try:
        await session.chat("now online")
        assert results_of(session)["late"]["tool_result"] == "executed:1"
        assert len(host.calls_named(NAME)) == 1
        assert (await session.info())["tools"] == ["Read", "Write", NAME]
        await _rehydrate(probe, session)
        await session.chat("after eviction")
        await session.compact()
        await session.watch.expect("compact_done", within=15)
        await session.chat("after compact")
        for i in range(1, 5):
            assert declarations(probe, i) == declarations(probe, 0)
            (reminder,) = _reminder_texts(probe.context(MODEL, i))
            assert "Added: Write" in reminder and _reminder_tool_names(reminder) == [
                "Read",
                "Write",
            ]
        assert probe.context(MODEL, 5).tool_names == ["Read", "Write", NAME]
        assert _reminder_texts(probe.context(MODEL, 5)) == []
    finally:
        await host.close()


async def test_template_host_online_before_first_turn_is_declared(probe: Probe) -> None:
    template = {"name": "delayed", "model": MODEL, "tools": ["Read", REF]}
    await _configure(probe, templates=[template])
    session = await probe.session(template="delayed")
    host = await _host(probe)
    try:
        probe.register(MODEL, Turn.of(text="ready"))
        await session.chat("first turn")
        assert probe.context(MODEL, 0).tool_names == ["Read", NAME]
        assert _reminder_texts(probe.context(MODEL, 0)) == []
    finally:
        await host.close()


async def test_adding_bash_with_confirmation_during_generation(probe: Probe) -> None:
    probe.register(
        MODEL,
        Turn.of(text="seed"),
        Turn.of(
            text="checking",
            tool_calls=[ToolCall("Bash", {"command": "touch forbidden"}, id="confirm")],
        ),
        Turn.of(text="rejected"),
    )
    session = await probe.session(model=MODEL, tools=["Bash"], yolo=False)
    await session.chat("seed")
    http = probe.driver_required.http
    await http.update_session(session.session_id, tools_remove=["Bash"], yolo=True)
    with probe.provider.hold_first_content(MODEL) as reached:
        await session.send("run")
        await asyncio.wait_for(reached.wait(), timeout=10)
        await http.update_session(
            session.session_id, tools_add=["default.Bash"], yolo=False
        )
    ask = await session.watch.expect("ask", within=10)
    assert ask.data["tool_call_id"] == "confirm"
    await session.answer(ask, "n")
    assert (await session.watch.expect("turn_result")).data["result"] == "rejected"
    rejected = results_of(session)["confirm"]
    assert (
        rejected["tool_success"] is False
        and "rejected by user" in rejected["tool_result"]
    )
    probe.files.assert_missing("forbidden")
    probe.history(session).assert_tool_pairing()
    assert declarations(probe, 0) == declarations(probe, 1) == declarations(probe, 2)
