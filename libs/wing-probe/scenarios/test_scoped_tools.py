"""Ordinary remote tool hosts across sessions on a real gateway."""

from __future__ import annotations

import asyncio
import base64
import json
from contextlib import suppress

import pytest
import yaml
from _sdk_helpers import host_running, results_of, schema_by_name
from websockets.asyncio.client import connect

from wing_probe import Driver, Probe, ToolCall, ToolHost, Turn, ws_url
from wing_sdk import ToolHost as SdkToolHost
from wing_sdk import ToolImage, ToolOutput
from wing_sdk.schema import RemoteToolSpec

pytestmark = pytest.mark.asyncio

MODEL = "probe/remote-tools"
NAME = "queue_item"
DESCRIPTION = "remote tool schema"
SCHEMA: dict = {
    "type": "object",
    "properties": {
        "before": {"anyOf": [{"type": "string"}, {"type": "null"}]},
        "limit": {"const": 9007199254740993},
        "ratio": {"const": 90.33333333333333},
        "target": {
            "type": "object",
            "properties": {
                "kind": {"type": "string", "enum": ["item", "project"]},
                "options": {
                    "type": "object",
                    "additionalProperties": {
                        "anyOf": [{"type": "string"}, {"type": "boolean"}]
                    },
                },
            },
            "required": ["kind"],
        },
    },
    "required": ["before"],
    "additionalProperties": False,
}
ARGS = {"before": None, "target": {"kind": "item", "options": {"new": True}}}
SPEC = {"name": NAME, "description": DESCRIPTION, "input_schema": SCHEMA}


async def _configure(
    probe: Probe, *refs: str, templates: list[dict] | None = None, **gateway: object
) -> None:
    http = probe.driver_required.http
    path = probe.env.gateway_config_path()
    config = yaml.safe_load(path.read_text())
    config["agents"][0]["tools"] = [
        tool["name"]
        for tool in (await http.list_tools())["tools"]
        if tool["namespace"] == "default"
        and tool["name"] not in {"MemoryQuery", "MemoryWrite"}
    ]
    config["agents"][0]["tools"].extend(refs)
    if templates is not None:
        config["agents"] = [config["agents"][0], *templates]
    probe.env.tools = tuple(config["agents"][0]["tools"])
    config["gateway"].update(gateway)
    path.write_text(yaml.safe_dump(config))
    assert (await http.reload())["ok"]


async def _host(
    probe: Probe, client_id: str = "shared-host", *, schema: dict = SCHEMA
) -> ToolHost:
    calls: list[dict] = []

    async def handler(**arguments: object) -> str:
        calls.append(arguments)
        return f"executed:{len(calls)}"

    host = ToolHost(client_id, probe.env.gateway_url, started_at=probe.env.started_at)
    host.add_tool(NAME, handler, description=DESCRIPTION, input_schema=schema)
    await host.start()
    return host


def _assert_tool_schema(body: dict) -> None:
    declarations = {
        tool["function"]["name"]: tool["function"] for tool in body["tools"]
    }
    assert declarations[NAME] == {
        "name": NAME,
        "description": DESCRIPTION,
        "parameters": SCHEMA,
    }


@pytest.mark.probe_env(models=[MODEL])
async def test_remote_host_cross_session_calls_and_exit(probe: Probe) -> None:
    await _configure(probe)
    host = await _host(probe)
    ref = f"shared-host.{NAME}"
    catalog = await probe.driver_required.http.list_tools()
    assert any(
        tool["ref"] == ref and tool["namespace"] == "shared-host"
        for tool in catalog["tools"]
    )
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall(NAME, ARGS, id="b1")]),
        Turn.of(text="b1 done"),
        Turn.of(tool_calls=[ToolCall(NAME, ARGS, id="c1")]),
        Turn.of(text="c1 done"),
        Turn.of(text="b2 done"),
        Turn.of(tool_calls=[ToolCall(NAME, ARGS, id="c2")]),
        Turn.of(text="c2 done"),
        Turn.of(tool_calls=[ToolCall(NAME, ARGS, id="c3")]),
        Turn.of(text="c3 done"),
    )
    b_driver = await Driver.connect(probe.env)
    try:
        b = await b_driver.session(model=MODEL, tools=["Read"])
        await b.set_tools(["Read", ref])
        assert (await b.info())["tool_refs"] == ["Read", ref]
        b_result = await b.chat("b1")
        assert b_result.data["subtype"] == "success"
        _assert_tool_schema(probe.request(MODEL, 0).body)
        assert "Read" in schema_by_name(probe, MODEL, 0)
        assert results_of(b)["b1"]["tool_result"] == "executed:1"
        assert len(host.calls) == 1  # type: ignore[attr-defined]

        c = await probe.session(model=MODEL, tools=[ref])
        c_result = await c.chat("c1")
        assert c_result.data["subtype"] == "success"
        _assert_tool_schema(probe.request(MODEL, 2).body)
        assert results_of(c)["c1"]["tool_result"] == "executed:2"
        assert results_of(b)["b1"]["tool_result"] == "executed:1"
        assert len(host.calls) == 2  # type: ignore[attr-defined]
        assert [m["role"] for m in probe.history(c).messages()] == [
            "user",
            "assistant",
            "tool",
            "assistant",
        ]
        assert probe.history(c).messages()[2]["content"] == "executed:2"

        await b.set_tools(["Read"])
        assert (await b.info())["tool_refs"] == ["Read"]
        b2 = await b.chat("b2")
        assert b2.data["subtype"] == "success"
        _assert_tool_schema(probe.request(MODEL, 4).body)
        assert f"Removed: {NAME}" in str(probe.context(MODEL, 4).texts("user"))
        _assert_tool_schema(probe.request(MODEL, 2).body)
        assert len(host.calls) == 2  # type: ignore[attr-defined]

        await b_driver.close()
        c2 = await c.chat("c2")
        assert c2.data["subtype"] == "success"
        assert results_of(c)["c2"]["tool_result"] == "executed:3"
        assert len(host.calls) == 3  # type: ignore[attr-defined]
        assert host.connected
        history = json.dumps(probe.history(c).messages())
        assert DESCRIPTION not in history and "9007199254740993" not in history
        assert '"limit"' not in history
        metadata = json.loads((c.session_dir / "metadata.json").read_text())
        assert metadata["tools"] == [ref]
    finally:
        with suppress(Exception):
            await b_driver.close()
        await host.close()


@pytest.mark.probe_env(models=[{"name": MODEL, "capabilities": {"vision": True}}])
async def test_remote_host_media_and_history_attribution(probe: Probe) -> None:
    await _configure(probe)
    from _probe_media_images import png

    image = png()
    calls = 0

    host = SdkToolHost("media-host", probe.env.gateway_url)
    spec = RemoteToolSpec(
        name="capture",
        description="capture image",
        input_schema={"type": "object", "properties": {"label": {"type": "string"}}},
    )

    async def capture(label: str) -> ToolOutput:
        nonlocal calls
        calls += 1
        return ToolOutput(f"visible:{label}", media=[ToolImage("image/png", image)])

    host.register_spec(spec, capture)
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall("capture", {"label": "one"}, id="img")]),
        Turn.of(text="done"),
    )
    async with host_running(host):
        b = await probe.session(model=MODEL, tools=["media-host.capture"])
        result = await b.chat("capture")
        assert result.data["subtype"] == "success"
        assert calls == 1
        tool_result = results_of(b)["img"]
        assert tool_result["tool_result"] == "visible:one"
        assert tool_result["tool_success"] is True
        assert len(tool_result["tool_media"]) == 1
        ref = tool_result["tool_media"][0]
        assert ref["mime"] == "image/png" and ref["bytes"] == len(image)
        messages = probe.history(b).messages()
        tool_message = next(
            message for message in messages if message["role"] == "tool"
        )
        assert tool_message["content"] == "visible:one"
        assert [entry["id"] for entry in tool_message["media"]] == [ref["id"]]
        assert (
            await probe.driver_required.http.read_media(b.session_id, ref["id"])
            == image
        )
        encoded = base64.b64encode(image).decode("ascii")
        messages = probe.request(MODEL, 1).body["messages"]
        assert messages[-1]["content"][-1]["image_url"]["url"] == (
            "data:image/png;base64," + encoded
        )


@pytest.mark.probe_env(models=[MODEL])
async def test_remote_host_disconnect_withdraws_and_reregisters(probe: Probe) -> None:
    await _configure(probe)
    gate = asyncio.Event()

    async def hang(**_: object) -> str:
        await gate.wait()
        return "late"

    first = ToolHost(
        "shared-host", probe.env.gateway_url, started_at=probe.env.started_at
    )
    first.add_tool(NAME, hang, description=DESCRIPTION, input_schema=SCHEMA)
    await first.start()
    ref = f"shared-host.{NAME}"
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall(NAME, ARGS, id="held")]),
        Turn.of(text="recovered"),
        Turn.of(text="after"),
        Turn.of(tool_calls=[ToolCall(NAME, ARGS, id="again")]),
        Turn.of(text="re-registered"),
    )
    session = await probe.session(model=MODEL, tools=[ref])
    turn = asyncio.create_task(session.chat("hold", within=60))
    await first.wait_for_call(NAME, timeout=20)
    await first.close()
    result = await turn
    assert result.data["subtype"] == "success"
    aborted = results_of(session)["held"]
    assert aborted["tool_success"] is False and "aborted" in aborted["tool_result"]
    registry = await probe.driver_required.http.list_tools()
    assert all(tool["ref"] != ref for tool in registry["tools"])

    after = await session.chat("after")
    assert after.data["subtype"] == "success"
    _assert_tool_schema(probe.request(MODEL, 2).body)
    assert (await session.info())["tools"] == []
    assert DESCRIPTION not in json.dumps(probe.request(MODEL, 2).body["messages"])
    user_messages = [
        message["content"]
        for message in probe.history(session).messages()
        if message["role"] == "user"
    ]
    assert user_messages == ["hold", "after"]

    replacement = ToolHost(
        "shared-host", probe.env.gateway_url, started_at=probe.env.started_at
    )

    async def work(**_: object) -> str:
        return "fresh"

    replacement.add_tool(NAME, work, description=DESCRIPTION, input_schema=SCHEMA)
    await replacement.start()
    try:
        assert [
            tool["ref"]
            for tool in (await probe.driver_required.http.list_tools())["tools"]
            if tool["ref"] == ref
        ] == [ref]
        again = await session.chat("again")
        assert again.data["subtype"] == "success"
        _assert_tool_schema(probe.request(MODEL, 3).body)
        assert results_of(session)["again"]["tool_result"] == "fresh"
        assert [(call.name, call.arguments) for call in replacement.calls] == [
            (NAME, ARGS)
        ]
    finally:
        await replacement.close()


@pytest.mark.probe_env(models=[MODEL])
async def test_remote_timeout_cancel_and_late_reply(probe: Probe) -> None:
    await _configure(probe, remote_tool_timeout=1)
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall(NAME, ARGS, id="old")]),
        Turn.of(text="timed out"),
        Turn.of(tool_calls=[ToolCall(NAME, ARGS, id="new")]),
        Turn.of(text="fresh"),
    )
    session = await probe.session(model=MODEL, tools=["Read"])
    url = f"{ws_url(probe.env.gateway_url)}?client_id=shared-host"
    async with connect(url, proxy=None) as ws, asyncio.timeout(30):
        assert json.loads(await ws.recv())["client_id"] == "shared-host"
        await probe.driver_required.http.request(
            "POST",
            "/api/tools/register",
            headers={"X-Client-Id": "shared-host"},
            body={"tools": [SPEC]},
        )
        await session.set_tools(["shared-host.queue_item"])
        first = asyncio.create_task(session.chat("first", within=20))
        call = json.loads(await ws.recv())
        assert call == {
            "type": "tool_call_request",
            "call_id": call["call_id"],
            "name": NAME,
            "arguments": ARGS,
        }
        timeout = json.loads(await ws.recv())
        assert timeout == {"type": "tool_call_cancel", "call_id": call["call_id"]}
        assert (await first).data["subtype"] == "success"
        failed = results_of(session)["old"]
        assert failed["tool_success"] is False and "timed out" in failed["tool_result"]
        await ws.send(
            json.dumps(
                {
                    "type": "tool_call_result",
                    "call_id": call["call_id"],
                    "result": "too late",
                }
            )
        )

        second = asyncio.create_task(session.chat("second", within=20))
        fresh = json.loads(await ws.recv())
        assert (
            fresh["type"] == "tool_call_request" and fresh["call_id"] != call["call_id"]
        )
        assert fresh["arguments"] == ARGS
        await ws.send(
            json.dumps(
                {
                    "type": "tool_call_result",
                    "call_id": fresh["call_id"],
                    "result": "fresh result",
                }
            )
        )
        assert (await second).data["subtype"] == "success"
        assert results_of(session)["new"]["tool_result"] == "fresh result"


@pytest.mark.probe_env(models=[MODEL])
async def test_concurrent_incremental_tool_updates_do_not_overwrite(
    probe: Probe,
) -> None:
    await _configure(probe)
    session = await probe.session(model=MODEL, tools=["Read"])
    http = probe.driver_required.http
    await asyncio.gather(
        http.update_session(session.session_id, title="concurrent-title"),
        http.update_session(session.session_id, tools_add=["Write"]),
        http.update_session(session.session_id, tools_add=["Bash"]),
    )
    info = await session.info()
    assert info["session_name"] == "concurrent-title"
    assert set(info["tool_refs"]) == {"Read", "Write", "Bash"}, info
    assert set(info["tools"]) == {"Read", "Write", "Bash"}, info


@pytest.mark.probe_env(models=[MODEL])
async def test_runtime_remote_name_conflict_blocks_dispatch_without_changing_prefix(
    probe: Probe,
) -> None:
    await _configure(probe)
    ref = "rename-host.lookup"
    first = ToolHost(
        "rename-host", probe.env.gateway_url, started_at=probe.env.started_at
    )
    first.add_tool("lookup", lambda: "safe", llm_name="RemoteSafe")
    await first.start()
    try:
        session = await probe.session(model=MODEL, tools=["Read", "Write", ref])
        info = await session.info()
        assert info["tool_refs"] == ["Read", "Write", ref], info
        assert set(info["tools"]) == {"Read", "Write", "RemoteSafe"}, info
    finally:
        await first.close()

    replacement = ToolHost(
        "rename-host", probe.env.gateway_url, started_at=probe.env.started_at
    )
    replacement.add_tool("lookup", lambda: "collide", llm_name="Read")
    await replacement.start()
    try:
        info = await session.info()
        assert info["tool_refs"] == ["Read", "Write", ref], info
        assert info["tools"] == ["Read", "Write"], info
        probe.register(
            MODEL,
            Turn.of(tool_calls=[ToolCall("RemoteSafe", {}, id="old-name")]),
            Turn.of(text="conflict handled"),
        )
        base = len(probe.requests_for(MODEL))
        assert (await session.chat("conflict")).data["subtype"] == "success"
        session.watch.assert_never("notice")
        assert set(probe.context(MODEL, base).tool_names) == {
            "Read",
            "Write",
            "RemoteSafe",
        }
        failed = results_of(session)["old-name"]
        assert (
            failed["tool_success"] is False
            and "contract has changed" in failed["tool_result"]
        )
        assert not replacement.calls_named("lookup")
        assert "Available tools (full schema)" not in session.history.path.read_text()
        info = await session.info()
        assert info["tool_refs"] == ["Read", "Write", ref], info
        assert info["tools"] == ["Read", "Write"], info
    finally:
        await replacement.close()
