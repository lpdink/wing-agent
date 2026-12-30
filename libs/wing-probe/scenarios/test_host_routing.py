"""SDK 工具宿主重连及同名连接交叠时的公开路由契约。"""

import asyncio
import json

import pytest
from _sdk_helpers import host_running, remote_refs, results_of
from websockets.asyncio.client import connect
from wing_sdk import ToolHost
from wing_sdk.host import ConnectionClosed

from wing_probe import DriverHttpError, Probe, ToolCall, Turn, ws_url

MODEL = "probe/host-routing"
OTHER = "probe/host-overlap"
HOST = "design-mac"
REF = f"{HOST}.Capture"
pytestmark = pytest.mark.asyncio


def _capture(token: str) -> Turn:
    return Turn.of(tool_calls=[ToolCall("Capture", {"token": token}, id=token)])


async def _wait_offline(probe: Probe, namespace: str = HOST) -> None:
    async with asyncio.timeout(10):
        while await remote_refs(probe, namespace):
            await asyncio.sleep(0.01)


async def _reject_stale(probe: Probe, host: ToolHost) -> None:
    with pytest.raises(DriverHttpError) as failure:
        await probe.driver_required.http.request(
            "POST",
            "/api/tools/register",
            headers={"X-Client-Id": host.client_id},
            body={"host_id": HOST, "tools": [s.to_dict() for s in host.specs]},
        )
    assert failure.value.status == 409
    assert failure.value.call.response["error"] == "tool_host_superseded"


@pytest.mark.probe_env(models=[MODEL])
async def test_first_registration_after_newer_host_exits(probe: Probe) -> None:
    old = ToolHost("delayed", probe.env.gateway_url, host_id=HOST)
    current = ToolHost("current", probe.env.gateway_url, host_id=HOST)
    fresh = ToolHost("fresh", probe.env.gateway_url, host_id=HOST)

    async def capture(token: str) -> str:
        return token

    for host in (old, current, fresh):
        host.tool(name="Capture")(capture)
    probe.register(MODEL, _capture("restored"), Turn.of(text="done"))
    url = f"{ws_url(probe.env.gateway_url)}?client_id={old.client_id}"
    async with connect(url, proxy=None) as ws:
        assert json.loads(await ws.recv())["client_id"] == old.client_id
        async with host_running(current):
            session = await probe.session(model=MODEL, tools=[REF], yolo=True)
        await _wait_offline(probe)
        await _reject_stale(probe, old)
        assert await remote_refs(probe, HOST) == []
        async with host_running(fresh):
            await _reject_stale(probe, old)
            assert (await session.chat("capture")).data["subtype"] == "success"
            result = results_of(session)["restored"]
            assert (
                result["tool_success"] is True and result["tool_result"] == "restored"
            )


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.parametrize("explicit", [False, True], ids=["default", "stable-host"])
async def test_sdk_reconnects_four_times(probe: Probe, explicit: bool) -> None:
    host = ToolHost(HOST, probe.env.gateway_url, host_id=HOST if explicit else None)
    calls: list[tuple[str, str]] = []

    @host.tool(name="Capture")
    async def capture(token: str) -> str:
        calls.append((host.client_id, token))
        return f"{host.client_id}/{token}"

    clients = [f"socket.{i}" if explicit else HOST for i in range(5)]
    tokens = [f"call-{i}" for i in range(5)]
    turns = [turn for token in tokens for turn in (_capture(token), Turn.of(text="ok"))]
    probe.register(MODEL, *turns)
    session = None
    for client, token in zip(clients, tokens, strict=True):
        host.client_id = client
        async with host_running(host):
            assert await remote_refs(probe, HOST) == [REF]
            if explicit:
                assert await remote_refs(probe, client) == []
            if session is None:
                session = await probe.session(model=MODEL, tools=[REF], yolo=True)
            assert (await session.info())["tool_refs"] == [REF]
            assert (await session.chat(token)).data["subtype"] == "success"
            result = results_of(session)[token]
            assert result["tool_success"] is True
            assert result["tool_result"] == f"{client}/{token}"
        assert not host.ready.is_set()
        await _wait_offline(probe)
        assert (await session.info())["tool_refs"] == [REF]
    assert calls == list(zip(clients, tokens, strict=True))
    assert session is not None
    probe.history(session).assert_tool_pairing()
    assert len(probe.requests_for(MODEL)) == 10
    assert all(
        request.body["tools"] == probe.request(MODEL).body["tools"]
        for request in probe.requests_for(MODEL)
    )


@pytest.mark.probe_env(
    models=[MODEL, OTHER],
    api_key="routing-admin",
    auth={
        "enabled": True,
        "keys": [
            {"key": "routing-admin"},
            {"key": "runtime-old", "role": "tool_runtime"},
            {"key": "runtime-new", "role": "tool_runtime"},
        ],
    },
)
async def test_sdk_overlap_keeps_old_call_on_original_socket(probe: Probe) -> None:
    old = ToolHost("old", probe.env.gateway_url, api_key="runtime-old", host_id=HOST)
    new = ToolHost("new", probe.env.gateway_url, api_key="runtime-new", host_id=HOST)
    calls: list[tuple[str, str]] = []
    entered = asyncio.Event()
    release = asyncio.Event()

    async def hold(token: str) -> str:
        calls.append((old.client_id, token))
        entered.set()
        await release.wait()
        return f"old/{token}"

    async def immediate(token: str) -> str:
        calls.append((new.client_id, token))
        return f"new/{token}"

    old.tool(name="Capture")(hold)
    new.tool(name="Capture")(immediate)
    probe.register(MODEL, _capture("held"), Turn.of(text="first done"))
    probe.register(OTHER, _capture("fresh"), Turn.of(text="second done"))
    async with host_running(old), asyncio.timeout(60):
        first = await probe.session(model=MODEL, tools=[REF], yolo=True)
        second = await probe.session(model=OTHER, tools=[REF], yolo=True)
        await first.send("hold")
        await entered.wait()
        async with host_running(new):
            await _reject_stale(probe, old)
            assert await remote_refs(probe, HOST) == [REF]
            assert (await second.chat("fresh")).data["subtype"] == "success"
            result = results_of(second)["fresh"]
            assert (
                result["tool_success"] is True and result["tool_result"] == "new/fresh"
            )
            assert not results_of(first)
        await _wait_offline(probe)
        await _reject_stale(probe, old)
        assert await remote_refs(probe, HOST) == []
        release.set()
        assert (await first.watch.expect("turn_result")).data["subtype"] == "success"
        held = results_of(first)["held"]
        assert held["tool_success"] is True and held["tool_result"] == "old/held"
        for session in (first, second):
            assert (await session.info())["tool_refs"] == [REF]
            probe.history(session).assert_tool_pairing()
        assert calls == [("old", "held"), ("new", "fresh")]


@pytest.mark.probe_env(models=[MODEL])
async def test_sdk_namespaces_are_independent_of_connection_ids(probe: Probe) -> None:
    first = ToolHost("backup", probe.env.gateway_url, host_id=HOST)
    second = ToolHost(HOST, probe.env.gateway_url, host_id="backup")
    broken = ToolHost("failed", probe.env.gateway_url, host_id=HOST)
    calls: list[str] = []

    async def primary() -> str:
        calls.append("primary")
        return "primary"

    async def backup() -> str:
        calls.append("backup")
        return "backup"

    first.tool(name="Capture", llm_name="Primary")(primary)
    second.tool(name="Capture", llm_name="Backup")(backup)
    broken.tool(name="Capture", llm_name="invalid name")(backup)
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[ToolCall("Primary", {}, id="a"), ToolCall("Backup", {}, id="b")]
        ),
        Turn.of(text="both"),
        Turn.of(tool_calls=[ToolCall("Primary", {}, id="c")]),
        Turn.of(text="one"),
    )
    async with host_running(first):
        async with host_running(second):
            with pytest.raises(ConnectionClosed, match=r"registration failed \(422\)"):
                await broken.run()
            assert not broken.ready.is_set()
            assert await remote_refs(probe, HOST) == [REF]
            assert await remote_refs(probe, "backup") == ["backup.Capture"]
            session = await probe.session(
                model=MODEL, tools=[REF, "backup.Capture"], yolo=True
            )
            assert (await session.chat("both")).data["subtype"] == "success"
            results = results_of(session)
            assert results["a"]["tool_result"] == "primary"
            assert results["b"]["tool_result"] == "backup"
            assert sorted(calls) == ["backup", "primary"]
        await _wait_offline(probe, "backup")
        assert (await session.chat("one")).data["subtype"] == "success"
        assert results_of(session)["c"]["tool_result"] == "primary"
        assert all(
            event["tool_success"] is True for event in results_of(session).values()
        )
        assert calls[2:] == ["primary"]
        probe.history(session).assert_tool_pairing()
