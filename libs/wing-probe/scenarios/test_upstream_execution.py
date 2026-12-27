"""Provider routing and the execution rights of a streamed tool call."""

from __future__ import annotations

import asyncio
import json
from collections.abc import AsyncIterator
from typing import Any

import pytest
import pytest_asyncio
import yaml
from _compact_metrics import assert_compaction_delta, compaction_metrics
from _metrics_helpers import scrape_metrics
from aiohttp import web

from wing_probe import (
    DriverHttpError,
    FakeProvider,
    Probe,
    ProbeEnv,
    Script,
    ScriptedHTTPError,
    ToolCall,
    Turn,
    Usage,
)
from wing_probe.env import DEFAULT_PROVIDER_API_KEY
from wing_probe.provider import SSEFrame, server

MODEL = "probe/upstream-execution"
pytestmark = pytest.mark.asyncio


@pytest.mark.probe_env(models=[MODEL])
async def test_live_tool_change_takes_effect_before_the_stream_finishes(
    probe: Probe,
) -> None:
    (probe.workspace / "note").write_text("original", encoding="utf-8")
    probe.register(
        MODEL,
        Turn.of(
            text="checking",
            tool_calls=[
                ToolCall("Write", {"path": "note", "content": "changed"}, id="revoked"),
                ToolCall("Read", {"path": "note"}, id="granted"),
            ],
        ),
        Turn.of(text="verified"),
    )
    session = await probe.session(model=MODEL, tools=["Write"], yolo=True)
    with probe.provider.hold_first_content(MODEL) as gate:
        await session.send("check note")
        await asyncio.wait_for(gate.wait(), timeout=5)
        assert probe.context(MODEL, 0).tool_names == ["Write"]
        assert await session.set_tools(["Read"]) == {"ok": True}
    assert (await session.watch.expect("turn_result")).data["result"] == "verified"
    probe.files.assert_content("note", equals="original")
    session.watch.assert_never("diff_content")
    results = session.watch.events("tool_call_result")
    assert len(results) == 2
    assert {e.data["tool_call_id"]: e.data["tool_success"] for e in results} == {
        "revoked": False,
        "granted": True,
    }
    original, replay = probe.requests_for(MODEL)
    assert replay.body["tools"] == original.body["tools"]
    context = replay.context()
    context.assert_tool_pairing()
    reminder, assistant, denied, allowed = context.messages[-4:]
    assert "Added: Read" in reminder.content and "Removed: Write" in reminder.content
    assert assistant.call_ids == ("revoked", "granted")
    assert "unknown tool: Write" in denied.content and "original" in allowed.content
    probe.history(session).assert_tool_pairing()


@pytest_asyncio.fixture
async def proxy(monkeypatch: pytest.MonkeyPatch) -> AsyncIterator[FakeProvider]:
    environment = ProbeEnv.env_vars
    async with FakeProvider() as endpoint:

        def proxy_env(env: ProbeEnv) -> dict[str, str]:
            values = {
                k: v
                for k, v in environment(env).items()
                if not k.lower().endswith("_proxy")
            }
            # In CGI, HTTP_PROXY can come from a request header. Use the origin as a decoy.
            values.update(
                REQUEST_METHOD="POST",
                HTTP_PROXY=env.provider.url,
                all_proxy=endpoint.url.removeprefix("http://"),
                no_proxy="https://127.0.0.1:443,127.0.0.2/32,.localhost",
            )
            return values

        monkeypatch.setattr(ProbeEnv, "env_vars", proxy_env)
        yield endpoint


@pytest.mark.usefixtures("proxy")
@pytest.mark.probe_env(
    models=[MODEL],
    provider_extra={"max_retries": 1, "max_retry_delay": 0},
)
async def test_cgi_ignores_http_proxy_header_on_initial_request_and_retry(
    proxy: FakeProvider, probe: Probe
) -> None:
    proxy.register(
        MODEL,
        Script(
            Turn.of(http_error=ScriptedHTTPError(503, "proxy busy")),
            Turn.of(text="proxied", usage=Usage(prompt_tokens=12, completion_tokens=3)),
        ),
    )
    probe.register(MODEL, Turn.of(text="unexpected direct request"))
    session = await probe.session(model=MODEL)
    result = await session.chat("route this")
    assert result.data["result"] == "proxied"
    assert probe.requests.count(MODEL) == 0
    first, retry = proxy.requests.by_model(MODEL)
    assert (
        first.headers["host"]
        == retry.headers["host"]
        == f"127.0.0.1:{probe.provider.port}"
    )
    assert first.path == retry.path == "/v1/chat/completions"
    assert first.stream and first.body == retry.body
    (notice,) = session.watch.events("notice")
    assert "503" in notice.data["message"] and "proxy busy" in notice.data["message"]
    scrape = await scrape_metrics(probe.driver_required.http)
    assert scrape.value("wing_llm_retries_total", stage="transport") == 1
    (metrics,) = session.watch.events("llm_call_metrics")
    assert (metrics.data["model"], metrics.data["prompt_tokens"]) == (MODEL, 12)
    assert probe.history(session).messages()[-1]["usage"]["request_id"] == "probe-1"


@pytest.mark.probe_env(models=[MODEL], provider_extra={"protocol": "anthropic"})
async def test_server_tool_attempt_is_attributed_without_local_execution(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> None:
    remote = {
        "type": "server_tool_use",
        "id": "srvtool_1",
        "name": "web_search",
        "input": {"query": "note"},
    }
    output = {
        "type": "web_search_tool_result",
        "tool_use_id": "srvtool_1",
        "content": [],
    }

    def event(kind: str, index: int, **fields: Any) -> str:
        data = {"type": kind, "index": index, **fields}
        return SSEFrame(data=data, event=kind).text

    probe.register(
        MODEL,
        Turn.of(
            finish="pause_turn",
            noise=[
                event("content_block_start", 0, content_block={**remote, "input": {}}),
                event(
                    "content_block_delta",
                    0,
                    delta={
                        "type": "input_json_delta",
                        "partial_json": json.dumps(remote["input"]),
                    },
                ),
                event("content_block_stop", 0),
                event("content_block_start", 1, content_block=output),
                event("content_block_stop", 1),
                event(
                    "content_block_start", 2, content_block={"type": "text", "text": ""}
                ),
                event(
                    "content_block_delta",
                    2,
                    delta={"type": "text_delta", "text": "answer"},
                ),
                event("content_block_stop", 2),
            ],
        ),
        Turn.of(text="<summary>reviewed</summary>"),
        Turn.of(text="continued"),
    )
    encode = server.anthropic_message_response

    def with_server_tool(turn: Turn, **kwargs: Any) -> dict[str, Any]:
        payload = encode(turn, **kwargs)
        payload["content"][:0] = [remote, output]
        return payload

    monkeypatch.setattr(server, "anthropic_message_response", with_server_tool)
    session = await probe.session(model=MODEL)
    assert (await session.chat("check")).data["result"] == "answer"
    (assistant,) = session.watch.events("assistant_turn")
    assert assistant.data["stop_reason"] == "pause_turn"
    before = await compaction_metrics(probe)
    assert (await session.compact())["ok"]
    assert_compaction_delta(
        before,
        await compaction_metrics(probe),
        mode="manual",
        started=1,
        generation="generated",
        output_format="tool_attempted",
        disposition="applied",
    )
    assert (await session.chat("continue")).data["result"] == "continued"
    _, compact, replay = probe.requests_for(MODEL)
    assert not compact.stream and replay.stream
    assert "srvtool_1" not in str(compact.body["messages"])
    replayed = json.dumps(replay.body["messages"])
    assert "reviewed" in replayed and "srvtool_1" not in replayed
    session.watch.assert_never("tool_call")
    session.watch.assert_never("tool_result_turn")
    probe.history(session).assert_chain_invariants()


@pytest.mark.probe_env(
    models=[MODEL], provider_extra={"max_retries": 1, "max_retry_delay": 0}
)
async def test_empty_redirect_does_not_forward_prompt_to_another_route(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> None:
    stream = probe.provider._stream_turn

    async def redirect_once(
        request: web.Request, turn: Turn, **kwargs: Any
    ) -> web.StreamResponse:
        if turn.text == "redirect":
            return web.Response(status=307, headers={"Location": "/v1/messages"})
        return await stream(request, turn, **kwargs)

    monkeypatch.setattr(probe.provider, "_stream_turn", redirect_once)
    probe.register(MODEL, Turn.of(text="redirect"), Turn.of(text="recovered"))
    session = await probe.session(model=MODEL)
    result = await session.chat("keep this on the configured route")
    assert result.data["result"] == "recovered"
    initial, retry = probe.requests_for(MODEL)
    assert initial.path == retry.path == "/v1/chat/completions"
    assert initial.body == retry.body
    (notice,) = session.watch.events("notice")
    assert "InvalidGenerationError" in notice.data["message"]
    scrape = await scrape_metrics(probe.driver_required.http)
    assert scrape.value("wing_llm_retries_total", stage="generation") == 1
    assert [m["role"] for m in probe.history(session).messages()] == [
        "user",
        "assistant",
    ]


@pytest.mark.probe_env(
    models=[MODEL], provider_extra={"max_retries": 1, "max_retry_delay": 0}
)
async def test_bad_summary_envelopes_exhaust_transport_without_replacing_history(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> None:
    probe.register(
        MODEL,
        Turn.of(text="seeded"),
        Turn.of(text="array"),
        Turn.of(text="bad message"),
        Turn.of(text="continued"),
    )
    session = await probe.session(model=MODEL)
    await session.chat("seed")
    original = probe.history(session).records

    def malformed(turn: Turn, **kwargs: Any) -> list[dict[str, Any]] | dict[str, Any]:
        if turn.text == "array":
            return [{"message": {"content": "<summary>lost</summary>"}}]
        return {
            "choices": [{"message": "<summary>lost</summary>"}],
            "usage": {"prompt_tokens": 999},
        }

    monkeypatch.setattr(server, "completion_response", malformed)
    before = await compaction_metrics(probe)
    with pytest.raises(DriverHttpError) as failure:
        await session.compact()
    assert failure.value.status == 500
    after = await compaction_metrics(probe)
    assert_compaction_delta(
        before,
        after,
        mode="manual",
        started=1,
        generation="provider_error",
        disposition="failed",
    )
    assert after.value("wing_llm_retries_total", stage="transport") == 1
    assert after.value("wing_llm_errors_total", **{"class": "other"}) == 1
    session.watch.assert_never("compact_done")
    assert probe.history(session).records == original
    assert (await session.chat("go on")).data["result"] == "continued"
    _, first, retry, replay = probe.requests_for(MODEL)
    assert not first.stream and first.body == retry.body
    assert replay.context().texts("assistant") == ["seeded"]


@pytest.mark.probe_env(models=[MODEL])
async def test_late_tool_id_keeps_a_damaged_fragment_isolated(
    probe: Probe,
) -> None:
    # json.dumps escapes the surrogate on the SSE envelope, outside the argument JSON.
    prefix = '{"path":"damaged","content":"\udc00'
    saved_args = {"path": "note", "content": "a\b\fend\ufffd"}
    early = {
        "choices": [
            {"delta": {"tool_calls": [{"index": 1, "function": {"arguments": prefix}}]}}
        ]
    }
    probe.register(
        MODEL,
        Turn.of(
            noise=[f"data: {json.dumps(early)}\n\n"],
            tool_calls=[
                ToolCall("Write", saved_args, id="valid", cut=6),
                ToolCall("Write", '"}', id="late"),
            ],
        ),
        Turn.of(text="finished"),
    )
    probe.allow_arguments_error(
        "The late Write has a lone surrogate in the SSE envelope"
    )
    session = await probe.session(model=MODEL, tools=["Write"], yolo=True)
    assert (await session.chat("save")).data["result"] == "finished"
    deltas = [e.data for e in session.watch.events("tool_call_stream")]
    assert {d["tool_call_id"] for d in deltas} == {"valid", "late"}
    good = "".join(d["args_fragment"] for d in deltas if d["tool_call_id"] == "valid")
    assert json.loads(good) == saved_args
    probe.files.assert_missing("damaged")
    probe.files.assert_content("note", equals=saved_args["content"])
    _, replay = probe.requests_for(MODEL)
    context = replay.context()
    context.assert_tool_pairing()
    _, assistant, rejected, saved = context.messages
    assert assistant.call_ids == ("late", "valid")
    assert assistant.tool_calls[0].args == {}
    assert assistant.tool_calls[1].args == saved_args
    assert "write: ok" in saved.content and "lone surrogate" in rejected.content
    probe.history(session).assert_tool_pairing(allow_arguments_error=True)


@pytest.mark.probe_env(
    models=[MODEL],
    provider_extra={
        "max_retries": 1,
        "max_retry_delay": 0,
        "extra_body": {"enable_thinking": 0},
    },
)
async def test_transport_retry_keeps_old_endpoint_until_the_next_tool_round(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> None:
    reached, release = asyncio.Event(), asyncio.Event()
    stream = probe.provider._stream_turn

    async def busy(
        request: web.Request, turn: Turn, **kwargs: Any
    ) -> web.StreamResponse:
        if turn.text != "busy":
            return await stream(request, turn, **kwargs)
        reached.set()
        await asyncio.wait_for(release.wait(), timeout=15)
        return web.Response(status=503, text="old endpoint busy")

    monkeypatch.setattr(probe.provider, "_stream_turn", busy)
    (probe.workspace / "note").write_text("found it", encoding="utf-8")
    probe.register(
        MODEL,
        Turn.of(text="busy"),
        Turn.of(tool_calls=[ToolCall("Read", {"path": "note"}, id="old")]),
    )
    session = await probe.session(model=MODEL, tools=["Read"])
    assert (await session.info())["thinking"] is False
    async with FakeProvider() as replacement:
        replacement.register(MODEL, Script(Turn.of(text="new endpoint")))
        http = probe.driver_required.http
        await session.send("read")
        try:
            await asyncio.wait_for(reached.wait(), timeout=5)
            original = await http.request("POST", "/api/agent/resolve", body={})
            assert (
                original["thinking"] is False
                and original["api_url"] == probe.provider.base_url
            )
            path = probe.env.config_path
            config = yaml.safe_load(path.read_text(encoding="utf-8"))
            config["providers"][0].update(
                base_url=replacement.base_url,
                api_key="replacement",
                max_retries=0,
                extra_body={"enable_thinking": True},
            )
            path.write_text(yaml.safe_dump(config), encoding="utf-8")
            assert (await http.reload())["ok"]
            current = await http.request("POST", "/api/agent/resolve", body={})
            assert (
                current["thinking"] is True
                and current["api_url"] == replacement.base_url
            )
        finally:
            release.set()
        result = await session.watch.expect("turn_result")
        assert result.data["result"] == "new endpoint"
        initial, retry = probe.requests_for(MODEL)
        (fresh,) = replacement.requests.by_model(MODEL)
        assert initial.body == retry.body
        for request in (initial, retry):
            value = request.body["enable_thinking"]
            assert type(value) is int and value == 0
        assert (
            initial.headers["authorization"]
            == retry.headers["authorization"]
            == f"Bearer {DEFAULT_PROVIDER_API_KEY}"
        )
        assert (
            fresh.headers["authorization"] == "Bearer replacement"
            and fresh.body["enable_thinking"] is True
        )
        assert (
            fresh.body["prompt_cache_key"]
            == retry.body["prompt_cache_key"]
            == session.session_id
        )
        context = fresh.context()
        context.assert_tool_pairing()
        assert (
            context.messages[-1].tool_call_id == "old"
            and "found it" in context.messages[-1].content
        )
        (notice,) = session.watch.events("notice")
        assert "old endpoint busy" in notice.data["message"]


@pytest.mark.probe_env(
    models=[MODEL],
    provider_extra={"max_retries": 1, "max_retry_delay": 0, "max_connections": 1},
)
async def test_interrupt_while_reading_error_releases_the_only_connection(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> None:
    reached, release = asyncio.Event(), asyncio.Event()
    stream = probe.provider._stream_turn

    async def blocked(
        request: web.Request, turn: Turn, **kwargs: Any
    ) -> web.StreamResponse:
        if turn.text != "busy":
            return await stream(request, turn, **kwargs)
        response = web.StreamResponse(status=503)
        await response.prepare(request)
        await response.write(b"partial failure")
        reached.set()
        await asyncio.wait_for(release.wait(), timeout=25)
        return response

    monkeypatch.setattr(probe.provider, "_stream_turn", blocked)
    probe.register(MODEL, Turn.of(text="busy"), Turn.of(text="resumed"))
    session = await probe.session(model=MODEL)
    # The recovery turn must finish while the upstream still withholds the error body.
    try:
        await session.send("first")
        await asyncio.wait_for(reached.wait(), timeout=8)
        await session.interrupt()
        await session.watch.expect("interrupted", within=8)
        assert probe.requests.count(MODEL) == 1
        assert (await session.chat("again", within=8)).data["result"] == "resumed"
    finally:
        release.set()
    assert probe.requests.count(MODEL) == 2
    session.watch.assert_never("notice")
    session.watch.assert_never("error")
    assert probe.context(MODEL, 1).role_sequence() == ["user", "user"]
