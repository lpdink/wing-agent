"""Stable and anonymous ACP publishers, driven through the v2 wire protocol."""

import asyncio
import hashlib
import json
import os
import signal

import pytest
import test_acp_mcp as m
from _sdk_helpers import results_of
from test_acp_protocol import Acp, acp, answer_card

from wing_probe import Probe, Session, ToolCall, Turn

pytestmark = [
    pytest.mark.asyncio,
    pytest.mark.skipif(
        "WING_BIN" not in os.environ, reason="requires the built Rust CLI"
    ),
]

SOURCE_ENV = {
    "WING_ACP_HOST_ID_ENV": " MISSING_SOURCE, , EMPTY_SOURCE, SOURCE_KEY, SECOND_KEY",
    "EMPTY_SOURCE": "  ",
    "SOURCE_KEY": "repeatable-example",
    "SECOND_KEY": "unused",
}


async def remote_tools(probe: Probe) -> dict[str, str]:
    listing = await probe.driver_required.http.list_tools()
    return {
        t["namespace"]: t["name"]
        for t in listing["tools"]
        if t["namespace"] != "default"
    }


def calls(*steps: tuple[str, str]) -> list[Turn]:
    return [
        turn
        for name, step in steps
        for turn in (
            Turn.of(tool_calls=[ToolCall(name, m.ARGS, id=step)]),
            Turn.of(text="done " + step),
        )
    ]


async def respond(
    client: Acp, connection: str, text: str, prompt: int | None = None
) -> None:
    call = await m.wait_tool_call(client, connection, prompt_id=prompt)
    assert call["params"]["params"] == {"name": m.NAME, "arguments": m.ARGS}
    await answer_card(
        client, call, result={"content": [{"type": "text", "text": text}]}
    )


async def borrow(session: Session, client: Acp, connection: str, step: str) -> None:
    async with asyncio.TaskGroup() as group:
        chat = group.create_task(session.chat(step, within=15))
        await respond(client, connection, step)
    assert chat.result().data["subtype"] == "success"
    assert results_of(session)[step]["tool_result"] == step
    assert results_of(session)[step]["tool_success"]


@pytest.mark.probe_env(model=m.MODEL, env_overrides=SOURCE_ENV)
async def test_source_and_borrower_survive_four_process_restarts(probe: Probe) -> None:
    await m._configure(probe)
    http = probe.driver_required.http
    host = "acp-" + hashlib.sha256(b"SOURCE_KEY\0repeatable-example").hexdigest()[:32]
    name = m.alias(m.SERVER_NAME, m.NAME, host=host)
    ref = f"{host}.{name}"
    probe.register(
        m.MODEL, *calls(*[(name, f"{who}{i}") for i in range(5) for who in "ab"])
    )
    sid = None
    borrower = None
    for epoch in range(5):
        link = f"link-{epoch}"
        async with acp(probe, 2, "--tools", "") as client:
            sid = await m.activate_proxy(
                client, connection=link, session_id=sid, restore=2 if sid else None
            )
            assert await remote_tools(probe) == {host: name}
            assert (await http.get_session_info(sid))["tool_refs"] == [ref]
            if borrower is None:
                borrower = await probe.session(model=m.MODEL, tools=[ref])
            assert (await borrower.info())["tool_refs"] == [ref]
            await m.send_prompt(client, sid)
            await respond(client, link, f"a{epoch}", 3)
            assert (await m.wait_idle(client, sid))["stopReason"] == "end_turn"
            assert any(
                event.get("toolCallId") == f"a{epoch}"
                and event.get("status") == "completed"
                for event in client.events(sid, "tool_call_update")
            )
            await borrow(borrower, client, link, f"b{epoch}")
            for index in (epoch * 4, epoch * 4 + 2):
                assert probe.context(m.MODEL, index).tool_names == [name]
            await m.close_session(client, 9, sid, link)
        await m.wait_tool_listed(probe, name, present=False)


@pytest.mark.probe_env(model=m.MODEL, env_overrides=SOURCE_ENV)
async def test_removal_survives_resume_empty_catalog_and_restart(probe: Probe) -> None:
    await m._configure(probe)
    http = probe.driver_required.http
    name = m.alias(m.SERVER_NAME, m.NAME)
    ref = f"{m.HOST}.{name}"
    async with m.acp(probe, 2) as client:
        sid = await m.activate_proxy(client)
        assert await remote_tools(probe) == {m.HOST: name}
        await client.request(
            4, "session/resume", cwd=client.cwd, sessionId=sid, mcpServers=[]
        )
        assert ref in (await http.get_session_info(sid))["tool_refs"]
        await http.update_session(sid, tools=["Read"])
        await m.activate_proxy(client, session_id=sid, restore=5)
        assert (await http.get_session_info(sid))["tool_refs"] == ["Read"]
        await m.close_session(client, 9, sid)
    await m.wait_tool_listed(probe, name, present=False)
    probe.register(m.MODEL, *calls((name, "removed")))
    async with m.acp(probe, 2) as client:
        await m.activate_proxy(client, session_id=sid, restore=2)
        assert (await http.get_session_info(sid))["tool_refs"] == ["Read"]
        await m.send_prompt(client, sid)
        assert (await m.wait_idle(client, sid))["stopReason"] == "end_turn"
        assert name not in probe.context(m.MODEL).tool_names
        assert any(
            update.get("status") == "failed" and update.get("toolCallId") == "removed"
            for update in client.events(sid, "tool_call_update")
        )


@pytest.mark.probe_env(
    model=m.MODEL, env_overrides={"WING_ACP_HOST_ID_ENV": "NO_MATCH"}
)
@pytest.mark.parametrize("anonymous", [True, False])
async def test_two_hosts_share_names_and_consumers(
    probe: Probe, anonymous: bool
) -> None:
    await m._configure(probe)
    http = probe.driver_required.http
    async with acp(probe, 2, *([] if anonymous else ["--host-id", "left"])) as left:
        a = await m.activate_proxy(left, connection="left-link")
        ((left_id, first),) = (await remote_tools(probe)).items()
        async with acp(
            probe, 2, *([] if anonymous else ["--host-id", "right"])
        ) as right:
            b = await m.activate_proxy(right, connection="right-link")
            catalog = await remote_tools(probe)
            assert catalog.pop(left_id) == first
            ((right_id, second),) = catalog.items()
            assert first != second and left_id != right_id
            if not anonymous:
                assert (left_id, right_id) == ("left", "right")
            refs = [f"{left_id}.{first}", f"{right_id}.{second}"]
            await http.update_session(a, tools_add=[refs[1]])
            await http.update_session(b, tools_add=[refs[0]])
            c = await probe.session(model=m.MODEL, tools=refs)
            probe.register(
                m.MODEL,
                *calls(
                    (second, "a"),
                    (first, "b"),
                    (first, "cl"),
                    (second, "cr"),
                    (second, "offline"),
                    (first, "online"),
                ),
            )
            for source, sid, target, link in [
                (left, a, right, "right-link"),
                (right, b, left, "left-link"),
            ]:
                index = len(probe.requests_for(m.MODEL))
                await m.send_prompt(source, sid)
                await respond(target, link, link)
                assert (await m.wait_idle(source, sid))["stopReason"] == "end_turn"
                assert {first, second} <= set(probe.context(m.MODEL, index).tool_names)
                assert link in str(source.events(sid, "tool_call_update"))
            await borrow(c, left, "left-link", "cl")
            await borrow(c, right, "right-link", "cr")
        await m.wait_tool_listed(probe, second, present=False)
        assert (await c.chat("offline")).data["subtype"] == "success"
        assert not results_of(c)["offline"]["tool_success"]
        assert set((await c.info())["tool_refs"]) == set(refs)
        await borrow(c, left, "left-link", "online")
        assert "not available" in results_of(c)["offline"]["tool_result"]
        for index in (6, 8, 10):
            assert (
                probe.request(m.MODEL, index).body["tools"]
                == probe.request(m.MODEL, 4).body["tools"]
            )


@pytest.mark.probe_env(model=m.MODEL)
async def test_stdio_reconnects_four_times_and_rotates_launch_credentials(
    probe: Probe,
) -> None:
    await m._configure(probe)
    entry, marker = m.stdio_fixture(probe, 2)
    name = m.alias("fixture", "local", server_id=None)
    ref = f"{m.HOST}.{name}"
    probe.register(
        m.MODEL,
        *[
            turn
            for i in range(6)
            for turn in (
                Turn.of(tool_calls=[ToolCall(name, {}, id=f"local{i}")]),
                Turn.of(text="done"),
            )
        ],
    )
    async with m.acp(probe, 2) as client:
        sid = (
            await client.request(2, "session/new", cwd=client.cwd, mcpServers=[entry])
        )["sessionId"]
        consumer = await probe.session(model=m.MODEL, tools=[ref])
        for i in range(5):
            if i:
                pid = int(marker.read_text())
                os.kill(pid, signal.SIGTERM)
                await m.wait_reaped(pid)
                async with asyncio.timeout(10):
                    while marker.read_text() in ("", str(pid)):
                        await asyncio.sleep(0.01)
                await m.wait_tool_listed(probe, name)
            assert (await consumer.info())["tool_refs"] == [ref]
            assert (await consumer.chat(f"call {i}")).data["subtype"] == "success"
            assert results_of(consumer)[f"local{i}"]["tool_result"] == "local reply"
        await m.close_session(client, 9, sid)
    await m.wait_tool_listed(probe, name, present=False)
    rotated = "rotated-private-value"
    entry["env"][0]["value"] = rotated
    entry["args"].append("different-argument")
    (probe.env.root / "server.py").write_text(
        m.STDIO.replace("synthetic-private-value", rotated)
    )
    async with m.acp(probe, 2) as client:
        await client.request(
            2, "session/resume", cwd=client.cwd, sessionId=sid, mcpServers=[entry]
        )
        assert await remote_tools(probe) == {m.HOST: name}
        assert (await consumer.chat("rotated")).data["subtype"] == "success"
        assert results_of(consumer)["local5"]["tool_result"] == "local reply"
        assert len(marker.with_suffix(".calls").read_text().splitlines()) == 6
        assert rotated not in json.dumps(probe.request(m.MODEL, 10).body)
        assert rotated not in probe.history(consumer.session_id).path.read_text()
        for session_id in (sid, consumer.session_id):
            for saved in probe.env.session_dir(session_id).rglob("*"):
                if saved.is_file():
                    assert rotated.encode() not in saved.read_bytes(), saved


@pytest.mark.probe_env(model=m.MODEL)
async def test_overlap_keeps_in_flight_call_on_old_connection(probe: Probe) -> None:
    await m._configure(probe)
    name = m.alias(m.SERVER_NAME, m.NAME)
    ref = f"{m.HOST}.{name}"
    probe.register(m.MODEL, *calls((name, "old"), (name, "new")))
    async with m.acp(probe, 2) as old:
        await m.activate_proxy(old, connection="original")
        consumer = await probe.session(model=m.MODEL, tools=[ref])
        async with m.acp(probe, 2) as new:
            await new.send("session/new", 2, cwd=new.cwd, mcpServers=[m.SERVER])
            connect = await m.next_non_update(new)
            assert connect["method"] == "mcp/connect"
            await answer_card(
                new, connect, error={"code": -32603, "message": "private"}
            )
            assert "error" in await new.reply(2)
            async with asyncio.TaskGroup() as group:
                pending = group.create_task(consumer.chat("old", within=15))
                call = await m.wait_tool_call(old, "original", prompt_id=None)
                await m.activate_proxy(new, connection="replacement", request_id=3)
                await m.changed(old, "original")
                listing = await m.wait_tools_list(old, "original")
                await answer_card(old, listing, result={"tools": []})
                await answer_card(
                    old, call, result={"content": [{"type": "text", "text": "late"}]}
                )
            assert pending.result().data["subtype"] == "success"
            assert results_of(consumer)["old"]["tool_result"] == "late"
            await borrow(consumer, new, "replacement", "new")
            assert (await consumer.info())["tool_refs"] == [ref]
        await m.wait_tool_listed(probe, name, present=False)


@pytest.mark.probe_env(model=m.MODEL)
@pytest.mark.parametrize(
    "source, removed", [("proxy", False), ("proxy", True), ("stdio", True)]
)
async def test_fresh_host_restores_while_upstream_is_unavailable(
    probe: Probe, source: str, removed: bool
) -> None:
    await m._configure(probe)
    http = probe.driver_required.http
    (probe.workspace / "note.txt").write_text("read while offline")
    proxy = source == "proxy"
    version = 2 if proxy else 1
    entry, marker = m.stdio_fixture(probe, version)
    local = m.alias("fixture", "local", server_id=None)
    name = m.alias(m.SERVER_NAME, m.NAME) if proxy else local
    ref = f"{m.HOST}.{name}"
    offline_calls = [ToolCall("Read", {"path": "note.txt"}, id="read")]
    if not removed:
        offline_calls.append(ToolCall(name, m.ARGS, id="offline"))
    turns = [
        Turn.of(text="before"),
        Turn.of(text="ordinary reply", chunk=3),
        Turn.of(tool_calls=offline_calls),
        Turn.of(text="chat while offline"),
    ]
    if proxy:
        turns.extend(
            [
                Turn.of(tool_calls=[ToolCall(local, {}, id="healthy")]),
                Turn.of(text="other server ok"),
            ]
        )
    probe.register(
        m.MODEL,
        *turns,
        Turn.of(tool_calls=[ToolCall(name, m.ARGS if proxy else {}, id="borrow")]),
        Turn.of(text="done"),
    )
    async with m.acp(probe, version, "--tools", "Read") as first:
        if proxy:
            sid = await m.activate_proxy(first)
        else:
            sid = (
                await first.request(2, "session/new", cwd=first.cwd, mcpServers=[entry])
            )["sessionId"]
        consumer = await probe.session(model=m.MODEL, tools=[ref])
        assert ref in (await http.get_session_info(sid))["tool_refs"]
        if removed:
            await http.update_session(sid, tools=["Read"])
        refs = (await http.get_session_info(sid))["tool_refs"]
        assert set(refs) == ({"Read"} if removed else {"Read", ref})
        await m.send_prompt(first, sid)
        assert (await m.finish_prompt(first, sid, version))["stopReason"] == "end_turn"
        await m.close_session(first, 4, sid)
    await m.wait_tool_listed(probe, name, present=False)
    blocked = marker.with_suffix(".blocked")
    if not proxy:
        blocked.touch()
        (probe.env.root / "server.py").write_text(
            m.STDIO.replace(
                'if method=="initialize":',
                'if method=="initialize":\n        if os.path.exists(sys.argv[1]+".blocked"): sys.exit(1)',
            )
        )
    async with m.acp(probe, version) as client:
        params = {
            "cwd": client.cwd,
            "sessionId": sid,
            "mcpServers": [entry, m.SERVER] if proxy else [entry],
        }
        await client.send("session/resume" if proxy else "session/load", 2, **params)
        if proxy:
            connect = await m.next_non_update(client)
            assert connect["method"] == "mcp/connect"
            await answer_card(
                client, connect, error={"code": -32603, "message": "private-credential"}
            )
        reply = await client.reply(2)
        assert "result" in reply, reply
        if proxy:
            await m.wait_tool_listed(probe, local)
            retry = await m.next_non_update(client)
            assert retry["method"] == "mcp/connect" and retry["params"] == {
                "serverId": m.SERVER_ID
            }
            await client.request(3, "session/resume", **params)
        # Include all restore frames. Only load replays the real previous assistant turn.
        await m.send_prompt(client, sid, text="hello", request_id=4)
        end = await m.finish_prompt(client, sid, version, request_id=4)
        assert end["stopReason"] == "end_turn"
        assert (
            m.agent_text(client, sid) == ("" if proxy else "before") + "ordinary reply"
        )
        assert not client.events(sid, "tool_call_update")
        client.updates.clear()
        await m.send_prompt(client, sid)
        assert (await m.finish_prompt(client, sid, version))["stopReason"] == "end_turn"
        assert m.agent_text(client, sid) == "chat while offline"
        results = {
            event["toolCallId"]: event
            for event in client.events(sid, "tool_call_update")
            if "rawOutput" in event
        }
        assert (
            results["read"]["status"] == "completed"
            and "read while offline" in results["read"]["rawOutput"]
        )
        if not removed:
            assert results["offline"]["status"] == "failed"
            assert (
                results["offline"]["rawOutput"]
                == f"Tool host is not available: {m.HOST}"
            )
        for index in (1, 2, 3):
            body = probe.request(m.MODEL, index).body
            assert body["tools"] == probe.request(m.MODEL, 0).body["tools"]
            assert "Available tools (full schema)" not in str(body["messages"])
            assert "[Wing warning]" not in str(body["messages"])
        assert (await http.get_session_info(sid))["tool_refs"] == refs
        if proxy:
            other = await probe.session(model=m.MODEL, tools=[f"{m.HOST}.{local}"])
            assert (await other.chat("healthy")).data["subtype"] == "success"
            assert results_of(other)["healthy"]["tool_result"] == "local reply"
            await m.connect_proxy(client, retry, "recovered", [{"tools": [m.spec()]}])
        else:
            blocked.unlink()
        await m.wait_tool_listed(probe, name)
        if proxy:
            await borrow(consumer, client, "recovered", "borrow")
        else:
            assert (await consumer.chat("borrow")).data["subtype"] == "success"
            assert results_of(consumer)["borrow"]["tool_result"] == "local reply"
        assert (await http.get_session_info(sid))["tool_refs"] == refs
        assert (
            "Available tools (full schema)" not in probe.history(sid).path.read_text()
        )
        pid = int(marker.read_text())
    await m.wait_reaped(pid)
