"""Recovery and replay across the provider, turn and tool boundaries."""

from __future__ import annotations

import asyncio
import json
from typing import Any

import pytest
from aiohttp import web

from wing_probe import Probe, ScriptedHTTPError, ToolCall, Turn, Usage
from wing_probe.driver import DriverHttpError
from wing_probe.provider import server

MODEL = "probe/attempt-recovery"
ANTHROPIC = {"protocol": "anthropic", "max_retries": 1, "max_retry_delay": 0}


@pytest.mark.probe_env(models=[MODEL], provider_extra=ANTHROPIC)
@pytest.mark.asyncio
async def test_transport_budget_restarts_after_a_truncated_generation(
    probe: Probe,
) -> None:
    (probe.workspace / "note").write_text("verified", encoding="utf-8")
    probe.register(
        MODEL,
        Turn.of(http_error=ScriptedHTTPError(429, "quota busy")),
        Turn.of(
            text="lost prefix",
            tool_calls=[ToolCall("Read", {"path": "missing"}, id="lost")],
            truncated=True,
            usage=Usage(prompt_tokens=901, completion_tokens=90),
        ),
        Turn.of(
            text="transient",
            noise_after="first_content",
            noise=(
                'event: error\r\ndata: {"type":"error",\r\n'
                'data: "error":{"type":"overloaded_error"}}\n\n',
            ),
        ),
        Turn.of(
            tool_calls=[ToolCall("Read", {"path": "note"}, id="kept", cut=5)],
            usage=Usage(prompt_tokens=20, completion_tokens=4, cached_tokens=6),
        ),
        Turn.of(text="done", usage=Usage(prompt_tokens=30, completion_tokens=2)),
    )
    session = await probe.session(model=MODEL, tools=["Read"])
    result = await session.chat("read note")
    assert result.data["result"] == "done"
    session.watch.assert_never("error")
    notices = [event.data for event in session.watch.events("notice")]
    assert [(n["attempt"], n["max_attempts"]) for n in notices] == [(1, 1)] * 3
    assert "429" in notices[0]["message"] and "quota busy" in notices[0]["message"]
    assert "content_blocks" in notices[1]["message"]
    assert "overloaded_error" in notices[2]["message"]
    requests = probe.requests_for(MODEL)
    assert len(requests) == 5
    assert all(
        r.body["messages"] == requests[0].body["messages"] for r in requests[1:4]
    )
    assert [e.data["tool_call_id"] for e in session.watch.events("tool_call")] == [
        "kept"
    ]
    replay = requests[-1].body["messages"]
    assert [m["role"] for m in replay] == ["user", "assistant", "user"]
    assert replay[1]["content"][0]["id"] == "kept"
    receipt = replay[2]["content"][0]
    assert receipt["tool_use_id"] == "kept" and "verified" in receipt["content"]
    assert [
        e.data["prompt_tokens"] for e in session.watch.events("llm_call_metrics")
    ] == [20, 30]
    usage = result.data["usage"]
    assert (usage["input_tokens"], usage["output_tokens"], usage["cached_tokens"]) == (
        50,
        6,
        6,
    )
    probe.history(session).assert_tool_pairing()


@pytest.mark.probe_env(
    models=[MODEL],
    provider_extra={"max_retries": 2, "max_retry_delay": 0},
    env_overrides={
        "http_proxy": "http://127.0.0.1:1",
        "no_proxy": "localhost,127.0.0.1",
    },
)
@pytest.mark.asyncio
async def test_terminal_http_error_stops_retries_and_session_recovers(
    probe: Probe,
) -> None:
    prefix = "满" * 1000
    probe.register(
        MODEL,
        Turn.of(http_error=ScriptedHTTPError(425, prefix + "out of bounds")),
        Turn.of(http_error=ScriptedHTTPError(403)),
        Turn.of(text="restricted", finish="content_filter"),
    )
    session = await probe.session(model=MODEL)
    await session.send("try")
    notice = await session.watch.expect("notice")
    assert (
        prefix in notice.data["message"]
        and "out of bounds" not in notice.data["message"]
    )
    error = await session.watch.expect("error")
    assert "403" in str(error.data) and "<empty body>" in str(error.data)
    await session.watch.expect("done")
    (failed,) = session.watch.events("turn_result")
    assert failed.data["is_error"]
    assert probe.requests.count(MODEL) == 2
    assert len(session.watch.events("notice")) == 1
    assert [m["role"] for m in probe.history(session).messages()] == ["user"]
    assert (await session.chat("continue")).data["result"] == "restricted"
    assert probe.requests.count(MODEL) == 3
    assert probe.context(MODEL, 2).role_sequence() == ["user", "user"]
    assert [e.data["stop_reason"] for e in session.watch.events("assistant_turn")] == [
        "refusal"
    ]
    assert probe.history(session).messages()[-1]["stop_reason"] == "content_filter"


@pytest.mark.probe_env(models=[MODEL], provider_extra=ANTHROPIC)
@pytest.mark.asyncio
async def test_interrupt_pairs_only_closed_tool_blocks_before_replay(
    probe: Probe,
) -> None:
    probe.register(
        MODEL,
        Turn.of(
            text="held",
            noise=(
                'data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"closed","name":"Read"}}\n\n',
                'data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\\"path\\":\\"note\\"}"}}\n\n',
                'data: {"type":"content_block_stop","index":1}\n\n',
                'data: {"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"open","name":"Read"}}\n\n',
                'data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{"}}\n\n',
            ),
        ),
        Turn.of(text="resumed"),
    )
    session = await probe.session(model=MODEL, tools=["Read"])
    with probe.provider.hold_first_content(MODEL) as gate:
        await session.send("read")
        await asyncio.wait_for(gate.wait(), timeout=10)
        await session.watch.expect("tool_call_stream", where={"tool_call_id": "open"})
        await session.interrupt()
        receipt = await session.watch.expect("tool_result_turn")
        assert receipt.data["tool_use_id"] == "closed"
        assert receipt.data["is_error"] and receipt.data["interrupted"]
        await session.watch.expect("interrupted")
    session.watch.assert_never("tool_call")
    history = probe.history(session)
    history.assert_tool_pairing()
    assert [m["role"] for m in history.messages()] == ["user", "assistant", "tool"]
    assert history.messages()[1]["stop_reason"] == "interrupted"
    assert (await session.chat("continue")).data["result"] == "resumed"
    replay = probe.requests.last(MODEL).body["messages"]
    assert [b["id"] for b in replay[1]["content"]] == ["closed"]
    assert replay[1]["content"][0]["input"] == {"path": "note"}
    tool = replay[2]["content"][0]
    assert (
        tool["tool_use_id"] == "closed" and tool["content"] == receipt.data["content"]
    )


@pytest.mark.probe_env(models=[MODEL], provider_extra=ANTHROPIC)
@pytest.mark.asyncio
async def test_truncated_aside_fails_without_polluting_the_next_call(
    probe: Probe,
) -> None:
    probe.register(
        MODEL,
        Turn.of(text="baseline"),
        Turn.of(text="partial", truncated=True),
        Turn.of(text="complete", usage=Usage(prompt_tokens=8, completion_tokens=1)),
    )
    session = await probe.session(model=MODEL)
    await session.chat("seed")
    before = probe.history(session).records
    with pytest.raises(DriverHttpError) as failure:
        await session.aside("check", request_id="cut")
    assert failure.value.status == 500
    failed = await session.watch.expect("aside_failed", where={"request_id": "cut"})
    assert "content_blocks" in failed.data["message"]
    recovered = await session.aside("check", request_id="fresh")
    assert recovered["content"] == "complete"
    assert probe.requests.count(MODEL) == 3
    assert (
        probe.request(MODEL, 1).body["messages"]
        == probe.request(MODEL, 2).body["messages"]
    )
    assert probe.history(session).records == before


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
async def test_rejected_tool_calls_preserve_argument_types_and_result_ids(
    probe: Probe,
) -> None:
    args = r'{"filters":[-1e-5,2e0,9007199254740993,true,null],"term":"行\r\n"}'
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[
                ToolCall("Read", "1.5", id="scalar", cut=1),
                ToolCall("SearchIndex", args, id="unknown", cut=[16, 27]),
            ]
        ),
        Turn.of(text="corrected"),
    )
    probe.allow_arguments_error("The first Read has a scalar instead of an object")
    session = await probe.session(model=MODEL, tools=["Read"])
    assert (await session.chat("search")).data["result"] == "corrected"
    assert probe.requests.count(MODEL) == 2
    replay = probe.context(MODEL, 1)
    replay.assert_tool_pairing()
    _, assistant, scalar, unknown = replay.messages
    assert assistant.call_ids == ("scalar", "unknown")
    assert assistant.tool_calls[0].args == {}
    assert assistant.tool_calls[1].args == json.loads(args)
    assert assistant.tool_calls[1].arguments == (
        r'{"filters": [-1e-05, 2.0, 9007199254740993, true, null], "term": "行\r\n"}'
    )
    assert (
        "must be a JSON object, got number. Arguments received:\n1.5" in scalar.content
    )
    assert "unknown tool: SearchIndex" in unknown.content
    probe.history(session).assert_tool_pairing(allow_arguments_error=True)


@pytest.mark.probe_env(
    models=[MODEL], provider_extra={"max_retries": 1, "max_retry_delay": 0}
)
@pytest.mark.asyncio
async def test_short_http_body_is_retried_even_after_a_complete_sse_event(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> None:
    stream = probe.provider._stream_turn

    async def short_body(
        request: web.Request, turn: Turn, **kwargs: Any
    ) -> web.StreamResponse:
        if turn.text != "draft":
            return await stream(request, turn, **kwargs)
        body = b'data: {"choices":[{"delta":{"content":"draft"}}]}\n\n'
        response = web.Response(
            body=body,
            content_type="text/event-stream",
            headers={"Content-Length": str(len(body) + 1)},
        )
        response.force_close()
        return response

    monkeypatch.setattr(probe.provider, "_stream_turn", short_body)
    probe.register(MODEL, Turn.of(text="draft"), Turn.of(text="replacement"))
    session = await probe.session(model=MODEL)
    result = await session.chat("go")
    assert result.data["result"] == "replacement"
    session.watch.assert_ordered(["text", "notice", "text", "turn_result"], since=0)
    assert [e.data["content"] for e in session.watch.events("text")] == [
        "draft",
        "replacement",
    ]
    assert probe.requests.count(MODEL) == 2
    assert probe.request(MODEL, 0).body == probe.request(MODEL, 1).body
    assert [m["content"] for m in probe.history(session).messages()] == [
        "go",
        "replacement",
    ]


@pytest.mark.parametrize(
    "protocol",
    [
        pytest.param(
            "anthropic",
            marks=pytest.mark.probe_env(models=[MODEL], provider_extra=ANTHROPIC),
        ),
        pytest.param(
            "openai",
            marks=pytest.mark.probe_env(
                models=[MODEL], provider_extra={"max_retries": 1, "max_retry_delay": 0}
            ),
        ),
    ],
)
@pytest.mark.asyncio
async def test_malformed_compaction_response_retries_without_replacing_history_early(
    probe: Probe, monkeypatch: pytest.MonkeyPatch, protocol: str
) -> None:
    probe.register(
        MODEL,
        Turn.of(text="seeded"),
        Turn.of(text="bad response"),
        Turn.of(
            text="<summary>retained context</summary>",
            tool_calls=[ToolCall("Read", {"path": "ignored.txt"})],
            usage=Usage(prompt_tokens=40, completion_tokens=5),
        ),
        Turn.of(text="continued"),
    )
    session = await probe.session(model=MODEL)
    await session.chat("seed")
    before = probe.history(session).messages()
    encoder = (
        "anthropic_message_response"
        if protocol == "anthropic"
        else "completion_response"
    )
    response = getattr(server, encoder)
    at_retry = []

    def malformed_once(turn: Turn, **kwargs: Any) -> dict[str, Any]:
        if turn.text == "bad response":
            key = "content" if protocol == "anthropic" else "choices"
            return {key: "invalid block array"}
        at_retry.append(probe.history(session).messages())
        return response(turn, **kwargs)

    monkeypatch.setattr(server, encoder, malformed_once)
    assert await session.compact() == {
        "ok": True,
        "original_tokens": 40,
        "compressed_tokens": 5,
    }
    await session.watch.expect("compact_done")
    assert at_retry == [before]
    assert (await session.chat("continue")).data["result"] == "continued"
    seed, failed, retry, replay = probe.requests_for(MODEL)
    assert seed.stream and replay.stream and not failed.stream and not retry.stream
    assert retry.body == failed.body
    messages = str(replay.body["messages"])
    assert "retained context" in messages and "ignored.txt" not in messages
    session.watch.assert_never("tool_call")
    probe.history(session).assert_chain_invariants()


@pytest.mark.probe_env(
    models=[MODEL],
    provider_extra={"protocol": "anthropic", "max_retries": 1, "max_retry_delay": 3},
)
@pytest.mark.parametrize("stage", ["transport", "generation"])
@pytest.mark.asyncio
async def test_interrupt_during_backoff_preserves_only_accepted_content(
    probe: Probe, stage: str
) -> None:
    # A generation retry clears its projection. A transport retry still exposes the live prefix.
    if stage == "transport":
        interrupted = Turn.of(
            text="visible draft",
            noise_after="first_content",
            noise=('data: {"type":"error","error":{"message":"busy"}}\n\n',),
        )
    else:
        interrupted = Turn.of(text="discarded draft", truncated=True)
    probe.register(MODEL, interrupted, Turn.of(text="fresh"))
    session = await probe.session(model=MODEL)
    # Finish send before releasing the draft and failure. Both first backoffs cap at 3s.
    with probe.provider.hold_first_content(MODEL) as gate:
        await session.send("start")
        await asyncio.wait_for(gate.wait(), timeout=session.watch.default_within)
    notice = await session.watch.expect("notice")
    await session.interrupt()
    await session.watch.expect("interrupted")
    assert notice.data["retry_in_s"] == 3
    (draft,) = session.watch.events("text")
    assert draft.index < notice.index and draft.data["content"] == interrupted.text
    assert probe.requests.count(MODEL) == 1
    messages = probe.history(session).messages()
    if stage == "transport":
        assert [m["role"] for m in messages] == ["user", "assistant"]
        assert messages[1]["stop_reason"] == "interrupted"
        assert messages[1]["content"] == "visible draft"
    else:
        assert [m["role"] for m in messages] == ["user"]
    assert (await session.chat("continue")).data["result"] == "fresh"
    assert probe.requests.count(MODEL) == 2
    replay = probe.requests.last(MODEL).body["messages"]
    assert "discarded draft" not in str(replay)
    assistants = [m for m in replay if m["role"] == "assistant"]
    if stage == "transport":
        assert (
            len(assistants) == 1
            and assistants[0]["content"][0]["text"] == "visible draft"
        )
    else:
        assert not assistants
    session.watch.assert_never("error")
