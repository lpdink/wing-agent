"""Prompt-local WS tools on a real gateway, independent of the session observer."""

import asyncio
import json
from contextlib import AsyncExitStack, closing

import pytest
import yaml
from _log_helpers import wait_for_log
from websockets.asyncio.client import ClientConnection, connect
from websockets.exceptions import InvalidStatus

from wing_probe import (
    Driver,
    DriverHttpError,
    Probe,
    Script,
    ScriptedHTTPError,
    ToolCall,
    Turn,
    read_only_connect,
    ws_url,
)

MODEL = "probe/scoped-tools"
NAME = "queue_item"
SCHEMA = {
    "type": "object",
    "properties": {
        "before": {"anyOf": [{"type": "string"}, {"type": "null"}]},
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
DESCRIPTION = "private prompt schema"
SPEC = {"name": NAME, "description": DESCRIPTION, "input_schema": SCHEMA}
ARGS = {"before": None, "target": {"kind": "item", "options": {"new": True}}}


async def _configure(probe: Probe, *refs: str, **gateway: object) -> None:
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
    probe.env.tools = tuple(config["agents"][0]["tools"])
    config["gateway"].update(gateway)
    path.write_text(yaml.safe_dump(config))
    assert (await http.reload())["ok"]


def _prompt(sid: str, request: str, **extra: object) -> str:
    return json.dumps(
        {
            "session_id": sid,
            "request_id": request,
            "content": request,
            "scoped_tools": [SPEC],
        }
        | extra
    )


def _reply(call: dict, text: str) -> str:
    return json.dumps(
        {"type": "tool_call_result", "call_id": call["call_id"], "result": text}
    )


pytestmark = pytest.mark.asyncio


@pytest.mark.parametrize(
    "protocol",
    [
        pytest.param(
            protocol,
            marks=pytest.mark.probe_env(
                models=[MODEL], provider_extra={"protocol": protocol}
            ),
        )
        for protocol in ("openai", "anthropic")
    ],
)
async def test_scoped_tools_follow_one_prompt(probe: Probe, protocol: str) -> None:
    await _configure(probe)
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall(NAME, ARGS)]),
        Turn.of(text="completed"),
        Turn.of(tool_calls=[ToolCall(NAME, ARGS)]),
        Turn.of(text="no longer available"),
    )
    session = await probe.session(model=MODEL)
    url = f"{ws_url(probe.env.gateway_url)}?client_id=owner"
    async with connect(url, proxy=None) as ws, asyncio.timeout(20):
        assert json.loads(await ws.recv())["client_id"] == "owner"
        await ws.send(_prompt(session.session_id, "first"))
        await session.watch.expect("tool_call")
        assert NAME in probe.context(MODEL).tool_names
        call = json.loads(await ws.recv())
        assert call == {
            "type": "tool_call_request",
            "call_id": call["call_id"],
            "name": NAME,
            "session_id": session.session_id,
            "request_id": "first",
            "arguments": ARGS,
        }
        assert NAME not in (await session.info())["tools"]
        catalog = await probe.driver_required.http.list_tools()
        assert NAME not in {tool["name"] for tool in catalog["tools"]}
        await ws.send(_reply(call, "done"))
        assert (await session.watch.expect("tool_call_result")).data[
            "tool_result"
        ] == "done"
        assert (await session.watch.expect("turn_result")).data["result"] == "completed"
        for index in (0, 1):
            body = probe.request(MODEL, index).body
            if protocol == "anthropic":
                assert [tool for tool in body["tools"] if tool["name"] == NAME] == [
                    SPEC
                ]
                continue
            assert [
                tool["function"]
                for tool in body["tools"]
                if tool["function"]["name"] == NAME
            ] == [{"name": NAME, "description": DESCRIPTION, "parameters": SCHEMA}]
        assert (await session.chat("ordinary prompt")).data["subtype"] == "success"
        assert NAME not in probe.context(MODEL, 2).tool_names
        assert not session.watch.events("tool_call_result")[-1].data["tool_success"]
        assert DESCRIPTION not in json.dumps(probe.history(session).messages())
        assert DESCRIPTION not in json.dumps(await session.get())
        assert DESCRIPTION not in probe.env.log_path.read_text()
        for path in session.session_dir.rglob("*"):
            if path.is_file():
                assert DESCRIPTION.encode() not in path.read_bytes(), path
        assert NAME not in (session.session_dir / "metadata.json").read_text()


async def _reject(ws: ClientConnection, prompt: str) -> dict:
    await ws.send(prompt)
    error = json.loads(await ws.recv())
    assert error["type"] == "error", error
    assert DESCRIPTION not in error["message"]
    return error


@pytest.mark.probe_env(
    models=[MODEL],
    auth={
        "enabled": True,
        "keys": [
            {"key": "local-admin"},
            {"key": "local-runtime", "role": "tool_runtime"},
        ],
    },
    api_key="local-admin",
)
async def test_scoped_tools_require_an_explicit_user_socket(probe: Probe) -> None:
    await _configure(probe)
    session = await probe.session(model=MODEL)
    prompt = _prompt(session.session_id, "private")
    url = ws_url(probe.env.gateway_url)
    async with asyncio.timeout(15):
        for suffix, key, reason in [
            ("?client_id=runtime", "local-runtime", "tool_runtime"),
            ("", "local-admin", "client_id"),
        ]:
            headers = {"Authorization": f"Bearer {key}"}
            async with connect(
                url + suffix, additional_headers=headers, proxy=None
            ) as ws:
                hello = json.loads(await ws.recv())
                assert hello["client_id"]
                assert reason in (await _reject(ws, prompt))["message"]
                with pytest.raises(DriverHttpError) as err:
                    await session.driver.http.request(
                        "POST",
                        "/api/session/send",
                        headers={"X-Client-Id": hello["client_id"]},
                        body=json.loads(prompt),
                    )
                assert err.value.status == 400
    assert not probe.requests_for(MODEL)
    assert not session.watch.events("delivered")


@pytest.mark.probe_env(models=[MODEL], tools=["Read"])
async def test_scoped_tools_reject_restrictions_and_bad_specs_atomically(
    probe: Probe,
) -> None:
    limited = await probe.session(model=MODEL)
    await _configure(probe)
    session = await probe.session(model=MODEL)
    sid = session.session_id
    url = f"{ws_url(probe.env.gateway_url)}?client_id=owner"
    async with connect(url, proxy=None) as ws, asyncio.timeout(15):
        assert json.loads(await ws.recv())["client_id"] == "owner"
        for restricted in (
            limited,
            await probe.session(model=MODEL, tools=[]),
            await probe.session(model=MODEL, tools=["Read"]),
        ):
            assert (
                "scoped_tools"
                in (await _reject(ws, _prompt(restricted.session_id, "blocked")))[
                    "message"
                ]
            )
            assert not restricted.watch.events("delivered")
        for specs in (
            None,
            {},
            [SPEC, SPEC],
            [SPEC, SPEC | {"name": "Read"}],
            [SPEC | {"name": "not.valid"}],
            [SPEC | {"input_schema": {"type": "array"}}],
            [{"name": NAME}],
            [SPEC | {"input_schema": []}],
        ):
            error = await _reject(ws, _prompt(sid, "atomic", scoped_tools=specs))
            assert error["request_id"] == "atomic" and error["status_code"] == 400
            if specs == [SPEC, SPEC]:
                assert "duplicate" in error["message"] and NAME in error["message"]
        for extra in (
            {"tool_call_id": "answer"},
            {"origin_session_id": limited.session_id},
        ):
            assert (
                "scoped_tools"
                in (await _reject(ws, _prompt(sid, "atomic", **extra)))["message"]
            )
        missing = json.loads(_prompt(sid, "atomic"))
        del missing["request_id"]
        assert "request_id" in (await _reject(ws, json.dumps(missing)))["message"]
        assert not session.watch.events("delivered")
        probe.register(MODEL, Turn.of(text="ok"))
        await ws.send(_prompt(sid, "atomic"))
        assert (await session.watch.expect("turn_result"))["result"] == "ok"
        assert "already used" in (await _reject(ws, _prompt(sid, "atomic")))["message"]
        assert len(probe.requests_for(MODEL)) == 1


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.parametrize("interrupt", [True, False], ids=["interrupt", "timeout"])
async def test_scoped_call_cancellation_and_late_reply(
    probe: Probe, interrupt: bool
) -> None:
    await _configure(probe, remote_tool_timeout=30 if interrupt else 1)
    session = await probe.session(model=MODEL)
    invoke = Turn.of(tool_calls=[ToolCall(NAME, ARGS)])
    probe.register(
        MODEL,
        invoke,
        *([] if interrupt else [Turn.of(text="timeout")]),
        invoke,
        Turn.of(text="fresh"),
    )
    url = f"{ws_url(probe.env.gateway_url)}?client_id=owner"
    async with connect(url, proxy=None) as ws, asyncio.timeout(15):
        await ws.recv()
        await ws.send(_prompt(session.session_id, "original"))
        original = json.loads(await ws.recv())
        assert original["type"] == "tool_call_request"
        if interrupt:
            await session.interrupt()
        assert json.loads(await ws.recv()) == {
            "type": "tool_call_cancel",
            "call_id": original["call_id"],
        }
        if interrupt:
            await session.watch.expect("interrupted")
        else:
            failure = await session.watch.expect("tool_call_result")
            assert (
                failure["tool_success"] is False
                and "timed out" in failure["tool_result"]
            )
            await session.watch.expect("turn_result")
        await ws.send(_prompt(session.session_id, "replacement"))
        fresh = json.loads(await ws.recv())
        assert (
            fresh["request_id"] == "replacement"
            and fresh["call_id"] != original["call_id"]
        )
        await ws.send(_reply(original, "too late"))
        await ws.send(_reply(fresh, "current"))
        await ws.send(_reply(fresh, "duplicate"))
        assert (await session.watch.expect("tool_call_result"))[
            "tool_result"
        ] == "current"
        assert (await session.watch.expect("turn_result"))["result"] == "fresh"


@pytest.mark.probe_env(models=[MODEL])
async def test_same_socket_and_request_id_route_by_session(probe: Probe) -> None:
    await _configure(probe)
    first, second = await probe.session(model=MODEL), await probe.session(model=MODEL)
    invoke = Turn.of(tool_calls=[ToolCall(NAME, ARGS)])
    probe.register(MODEL, invoke, invoke, Turn.of(text="second"), Turn.of(text="first"))
    url = ws_url(probe.env.gateway_url)
    async with (
        connect(url + "?client_id=owner", proxy=None) as ws,
        connect(url + "?client_id=unrelated", proxy=None) as other,
        asyncio.timeout(20),
    ):
        await ws.recv()
        await other.recv()
        calls = []
        for session in (first, second):
            await ws.send(_prompt(session.session_id, "same"))
            call = json.loads(await ws.recv())
            assert call["session_id"] == session.session_id
            assert call["name"] == NAME and call["request_id"] == "same"
            calls.append(call)
        assert calls[0]["call_id"] != calls[1]["call_id"]
        await other.send(_reply(calls[0], "wrong connection"))
        # A response from the same read loop confirms it has processed the invalid reply.
        await _reject(other, _prompt(first.session_id, "barrier", scoped_tools=None))
        for session, call in ((second, calls[1]), (first, calls[0])):
            await ws.send(_reply(call, session.session_id))
            assert (await session.watch.expect("tool_call_result"))[
                "tool_result"
            ] == session.session_id
            await session.watch.expect("turn_result")


@pytest.mark.probe_env(models=[MODEL])
async def test_scoped_prompts_separate_batches_and_both_steer_directions(
    probe: Probe,
) -> None:
    await _configure(probe)
    session = await probe.session(model=MODEL)
    sid = session.session_id
    invoke = Turn.of(tool_calls=[ToolCall(NAME, ARGS)])
    probe.register(
        MODEL,
        invoke,
        Turn.of(text="old"),
        invoke,
        Turn.of(text="ordinary"),
        invoke,
        Turn.of(text="new"),
        Turn.of(text="refreshed"),
    )
    url = ws_url(probe.env.gateway_url)
    async with (
        connect(url + "?client_id=owner", proxy=None) as ws,
        connect(url + "?client_id=another", proxy=None) as other,
        asyncio.timeout(20),
    ):
        await ws.recv()
        await other.recv()
        await ws.send(_prompt(sid, "old"))
        original = json.loads(await ws.recv())
        plain = await session.send("ordinary")
        await session.watch.expect(
            "user_message_queued", where={"origin_request_id": plain}
        )
        new_description = "another owner"
        new = SPEC | {"description": new_description}
        await other.send(_prompt(sid, "new", scoped_tools=[new]))
        await session.watch.expect(
            "user_message_queued", where={"origin_request_id": "new"}
        )
        refreshed = SPEC | {"input_schema": {"type": "object", "properties": {}}}
        await ws.send(_prompt(sid, "refresh", scoped_tools=[refreshed]))
        await session.watch.expect(
            "user_message_queued", where={"origin_request_id": "refresh"}
        )
        pending = json.dumps(await session.get())
        assert DESCRIPTION not in pending and new_description not in pending
        await ws.send(_reply(original, "old host"))
        assert (await session.watch.expect("turn_result"))["request_id"] == "old"
        denied = await session.watch.expect("tool_call_result")
        assert not denied["tool_success"] and "unknown tool" in denied["tool_result"]
        assert (await session.watch.expect("turn_result"))["request_id"] == plain
        call = json.loads(await other.recv())
        assert call["request_id"] == "new" and call["session_id"] == sid
        await other.send(_reply(call, "new host"))
        for request in ("new", "refresh"):
            assert (await session.watch.expect("turn_result"))["request_id"] == request
        assert [
            event["origin_request_ids"]
            for event in session.watch.events("user_message_committed")
        ] == [["old"], [plain], ["new"], ["refresh"]]
        for index, spec in enumerate([SPEC, SPEC, None, None, new, new, refreshed]):
            tools = [
                item["function"]
                for item in probe.request(MODEL, index).body["tools"]
                if item["function"]["name"] == NAME
            ]
            if spec is None:
                assert not tools
            else:
                assert tools == [
                    {
                        "name": NAME,
                        "description": spec["description"],
                        "parameters": spec["input_schema"],
                    }
                ]


@pytest.mark.probe_env(models=[MODEL])
async def test_scoped_prompt_revoked_during_generation(probe: Probe) -> None:
    await _configure(probe)
    session = await probe.session(model=MODEL)
    probe.register(MODEL, Turn.of(text="calling", tool_calls=[ToolCall(NAME, ARGS)]))
    url = f"{ws_url(probe.env.gateway_url)}?client_id=owner"
    async with connect(url, proxy=None) as ws, asyncio.timeout(15):
        await ws.recv()
        with probe.provider.hold_first_content(MODEL) as reached:
            await ws.send(_prompt(session.session_id, "pending"))
            await reached.wait()
            await session.set_tools([])
        result = await session.watch.expect("turn_result")
        assert result["subtype"] == "error_during_execution"
        assert not session.watch.events("tool_call")
        stream = session.watch.events("tool_call_stream")
        assert stream
        (failed,) = session.watch.events("tool_call_result")
        (receipt,) = session.watch.events("tool_result_turn")
        assert (
            failed["tool_call_id"]
            == stream[-1]["tool_call_id"]
            == receipt["tool_use_id"]
        )
        assert not failed["tool_success"] and receipt["is_error"]
        assert "not executed" in failed["tool_result"]
        assert failed.index < receipt.index < result.index
        assert not any(m["role"] == "tool" for m in probe.history(session).messages())
        assert (
            "scoped_tools"
            in (await _reject(ws, _prompt(session.session_id, "revoked")))["message"]
        )
        assert DESCRIPTION not in json.dumps(await session.get())


@pytest.mark.probe_env(models=[MODEL])
async def test_scoped_disconnect_aborts_pending_and_queued_prompts(
    probe: Probe,
) -> None:
    await _configure(probe)
    session = await probe.session(model=MODEL)
    sid = session.session_id
    invoke = Turn.of(tool_calls=[ToolCall(NAME, ARGS)])
    probe.register(MODEL, invoke, invoke, Turn.of(text="replacement"))
    url = f"{ws_url(probe.env.gateway_url)}?client_id=owner"
    async with asyncio.timeout(20):
        async with connect(url, proxy=None) as ws:
            await ws.recv()
            await ws.send(_prompt(sid, "running"))
            old = json.loads(await ws.recv())
            await ws.send(_prompt(sid, "queued"))
            await session.watch.expect(
                "user_message_queued", where={"origin_request_id": "queued"}
            )
        aborted = await session.watch.expect("tool_call_result")
        assert not aborted["tool_success"] and "aborted" in aborted["tool_result"]
        for request in ("running", "queued"):
            result = await session.watch.expect("turn_result")
            assert (
                result["request_id"] == request
                and result["subtype"] == "error_during_execution"
            )
        assert len(probe.requests_for(MODEL)) == 1
        assert [
            m["content"]
            for m in probe.history(session).messages()
            if m["role"] == "user"
        ] == ["running"]
        async with connect(url, proxy=None) as replacement:
            assert json.loads(await replacement.recv())["client_id"] == "owner"
            await replacement.send(_prompt(sid, "fresh"))
            fresh = json.loads(await replacement.recv())
            assert fresh["request_id"] == "fresh" and fresh["call_id"] != old["call_id"]
            await replacement.send(_reply(old, "stale"))
            await replacement.send(_reply(fresh, "new host"))
            assert (await session.watch.expect("tool_call_result"))[
                "tool_result"
            ] == "new host"
            assert (await session.watch.expect("turn_result"))[
                "result"
            ] == "replacement"


@pytest.mark.probe_env(models=[MODEL])
async def test_scoped_declarations_do_not_follow_fork_or_restart(probe: Probe) -> None:
    await _configure(probe)
    session = await probe.session(model=MODEL)
    sid = session.session_id
    probe.register(
        MODEL,
        Turn.of(text="initial"),
        Turn.of(text="fork"),
        Turn.of(text="resumed"),
        Turn.of(tool_calls=[ToolCall(NAME, ARGS)]),
        Turn.of(text="new prompt"),
    )
    url = f"{ws_url(probe.env.gateway_url)}?client_id=owner"
    async with connect(url, proxy=None) as ws, asyncio.timeout(15):
        await ws.recv()
        await ws.send(_prompt(sid, "initial"))
        assert (await session.watch.expect("turn_result"))["result"] == "initial"
        assert NAME in probe.context(MODEL).tool_names
        with pytest.raises(DriverHttpError) as unresolved:
            await session.set_tools([f"owner.{NAME}"])
        assert unresolved.value.status == 400
        child = await session.fork("current")
        assert NAME not in (await child.info())["tools"]
        assert (
            "explicit tools list"
            in (await _reject(ws, _prompt(child.session_id, "child")))["message"]
        )
        assert (await child.chat("next"))["result"] == "fork"
        assert NAME not in probe.context(MODEL, 1).tool_names
    await probe.restart_gateway()
    resumed = await probe.resume(sid)
    assert NAME not in (await resumed.info())["tools"]
    assert (await resumed.chat("next"))["result"] == "resumed"
    assert NAME not in probe.context(MODEL, 2).tool_names
    url = f"{ws_url(probe.env.gateway_url)}?client_id=owner"
    async with connect(url, proxy=None) as ws, asyncio.timeout(15):
        await ws.recv()
        await ws.send(
            _prompt(
                sid, "fresh", scoped_tools=[SPEC | {"description": "after restart"}]
            )
        )
        call = json.loads(await ws.recv())
        assert call["type"] == "tool_call_request" and call["request_id"] == "fresh", (
            call
        )
        assert call["session_id"] == sid and call["name"] == NAME
        await ws.send(_reply(call, "fresh result"))
        assert (await resumed.watch.expect("tool_call_result"))[
            "tool_result"
        ] == "fresh result"
        assert (await resumed.watch.expect("turn_result"))["result"] == "new prompt"
        assert DESCRIPTION not in json.dumps(probe.request(MODEL, 3).body["tools"])


@pytest.mark.probe_env(models=[MODEL])
async def test_http_registration_cannot_claim_a_prompt_route(probe: Probe) -> None:
    await _configure(probe, "owner.Persistent")
    url = f"{ws_url(probe.env.gateway_url)}?client_id=owner"
    async with connect(url, proxy=None) as ws, asyncio.timeout(15):
        await ws.recv()
        await probe.driver_required.http.request(
            "POST",
            "/api/tools/register",
            headers={"X-Client-Id": "owner"},
            body={"tools": [{"name": "Persistent", "llm_name": NAME}]},
        )
        session = await probe.session(model=MODEL)
        error = await _reject(ws, _prompt(session.session_id, "no-shadow"))
        assert "conflicts" in error["message"]
        probe.register(
            MODEL, Turn.of(tool_calls=[ToolCall(NAME, {})]), Turn.of(text="ordinary")
        )
        await session.send("ordinary")
        request = json.loads(await ws.recv())
        assert (
            request["type"] == "tool_call_request" and request["name"] == "Persistent"
        )
        assert "session_id" not in request and "request_id" not in request
        await ws.send(_reply(request, "registered"))
        assert (await session.watch.expect("turn_result"))["result"] == "ordinary"


@pytest.mark.probe_env(models=[MODEL], provider_extra={"protocol": "anthropic"})
@pytest.mark.parametrize("disconnect", [True, False], ids=["disconnect", "restrict"])
async def test_expired_queued_prompt_is_dropped_before_commit(
    probe: Probe, disconnect: bool
) -> None:
    await _configure(probe)
    session = await probe.session(model=MODEL)
    sid = session.session_id
    probe.register(MODEL, Turn.of(text="initial"), Turn.of(text="next"))
    url = ws_url(probe.env.gateway_url)
    owner = url + "?client_id=first"
    abandoned = "abandoned-private-instruction"
    async with (
        AsyncExitStack() as stack,
        connect(url + "?client_id=second", proxy=None) as second,
        asyncio.timeout(20),
    ):
        await second.recv()
        with probe.provider.hold_first_content(MODEL) as reached:
            first = await session.send("initial")
            await reached.wait()
            ws = await stack.enter_async_context(connect(owner, proxy=None))
            await ws.recv()
            await ws.send(_prompt(sid, "drop", content=abandoned))
            await session.watch.expect(
                "user_message_queued", where={"origin_request_id": "drop"}
            )
            if not disconnect:
                await session.set_tools([])
                successor = await session.send("ordinary")
                await session.watch.expect(
                    "user_message_queued", where={"origin_request_id": successor}
                )
            else:
                await ws.close()
                # A new handshake with the old ID is the server-side detach barrier.
                async with asyncio.timeout(5):
                    while True:
                        try:
                            async with connect(owner, proxy=None) as fresh:
                                assert (
                                    json.loads(await fresh.recv())["client_id"]
                                    == "first"
                                )
                            break
                        except InvalidStatus as exc:
                            assert exc.response.status_code == 403
                            await asyncio.sleep(0.05)
                successor = "live"
                await second.send(
                    _prompt(
                        sid,
                        successor,
                        scoped_tools=[SPEC | {"description": "second subscription"}],
                    )
                )
                await session.watch.expect(
                    "user_message_queued", where={"origin_request_id": successor}
                )
        for request in (first, "drop", successor):
            result = await session.watch.expect("turn_result")
            assert result["request_id"] == request
            assert result["is_error"] == (request == "drop")
        assert len(probe.requests_for(MODEL)) == 2
        assert abandoned not in json.dumps(probe.request(MODEL, 1).body["messages"])
        assert abandoned not in json.dumps(probe.history(session).messages())
        assert [
            event["origin_request_ids"]
            for event in session.watch.events("user_message_committed")
        ] == [[first], [successor]]
        (dropped,) = session.watch.events("user_messages_dropped")
        assert dropped["origin_request_ids"] == ["drop"]
        assert (NAME in probe.context(MODEL, 1).tool_names) == disconnect


@pytest.mark.probe_env(
    models=[MODEL], provider_extra={"max_retries": 1, "max_retry_delay": 0}
)
@pytest.mark.parametrize("stream_error", [False, True], ids=["http", "sse"])
async def test_scoped_upstream_echo_stays_out_of_diagnostics_and_replay(
    probe: Probe, stream_error: bool
) -> None:
    await _configure(probe)
    marker = "synthetic_private_field"
    spec = SPEC | {
        "input_schema": {"type": "object", "properties": {marker: {"type": "boolean"}}}
    }

    class EchoValidation(Script):
        def consume(self, *, model: str = "") -> tuple[Turn, int]:
            _, index = super().consume(model=model)
            tools = probe.last_request(model).body["tools"]
            received = next(
                t["function"] for t in tools if t["function"]["name"] == NAME
            )
            detail = json.dumps({"detail": [{"input": received}]})
            if stream_error:
                data = json.dumps({"error": {"message": detail}})
                return Turn.of(text="unused", noise=(f"data: {data}\n\n",)), index
            status = 503 if index == 0 else 400
            return Turn.of(http_error=ScriptedHTTPError(status, detail)), index

    def clean(text: str) -> None:
        assert marker not in text and DESCRIPTION not in text

    probe.register(MODEL, EchoValidation(Turn.of(), Turn.of()))
    session = await probe.session(model=MODEL)
    sid = session.session_id
    url = f"{ws_url(probe.env.gateway_url)}?client_id=owner"
    async with connect(url, proxy=None) as ws, asyncio.timeout(15):
        await ws.recv()
        await ws.send(_prompt(sid, "rejected", scoped_tools=[spec]))
        await session.watch.expect("done")
    assert len(probe.requests_for(MODEL)) == 2
    assert all(marker in json.dumps(r.body["tools"]) for r in probe.requests_for(MODEL))
    assert not session.watch.events("tool_call")
    (notice,) = session.watch.events("notice")
    (result,) = session.watch.events("turn_result")
    (failure,) = session.watch.events("error")
    assert result["is_error"] and result["errors"] == [failure["message"]]
    assert notice["attempt"] == notice["max_attempts"] == 1
    clean(json.dumps([event.data for event in session.watch.events()]))
    for event, status in ((notice, 503), (failure, 400)):
        diagnostic = event["message"]
        assert "transport" in diagnostic
        if stream_error:
            assert "stream_error" in diagnostic
        else:
            assert str(status) in diagnostic and f"http_{status // 100}xx" in diagnostic
    logs = await wait_for_log(probe, "Model call failed")
    clean(logs)
    clean(probe.env.log_path.read_text())
    assert '"stage"="transport"' in logs
    if not stream_error:
        assert '"status"="503"' in logs and '"status"="400"' in logs
    child = await session.fork("current")
    for target in (session, child):
        clean((target.session_dir / "history.jsonl").read_text())
        clean(json.dumps(await target.get()))
    for restart in (False, True):
        if restart:
            await probe.restart_gateway()
        observer = await Driver.connect(probe.env)
        try:
            for target in (sid, child.session_id):
                replay = await observer.attach(target)
                sync = await replay.watch.expect("sync_session")
                clean(json.dumps(sync.data))
                errors = [e["message"] for e in sync["events"] if e["type"] == "error"]
                assert errors == [failure["message"]]
        finally:
            await observer.close()
    with closing(read_only_connect(probe.env.wing_home / "core" / "wing.db")) as db:
        for table in ("audit_user_message", "audit_llm_call", "audit_tool_call"):
            rows = db.execute(f"SELECT * FROM {table}").fetchall()
            clean(json.dumps([dict(row) for row in rows]))
            if table == "audit_user_message":
                assert any(row["session_id"] == sid for row in rows)
