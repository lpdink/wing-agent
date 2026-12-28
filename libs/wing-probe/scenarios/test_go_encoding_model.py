"""Model-visible tool arguments, request options and cache attribution."""

from __future__ import annotations

import pytest

from wing_probe import Probe, ToolCall, Turn, Usage

MODEL = "probe/model-encoding"


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
async def test_ordered_tool_arguments_survive_restart(probe: Probe) -> None:
    (probe.workspace / "read.txt").write_text(
        "selected the final path", encoding="utf-8"
    )
    raw = (
        r'{"path":"ignored","z":[1.234567890123456789,9007199254740993,1.0,1e-5,1e400,1e-500],'
        r'"\u0070ath":"read.txt","a":{"k":false,"label":"中\ud83d\ude00<&>","k":null}}'
    )
    expected = (
        '{"path": "read.txt", "z": [1.234567890123456789, 9007199254740993, 1.0, 1e-05, 1e400, 1e-500], '
        '"a": {"k": null, "label": "中😀<&>"}}'
    )
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall("Read", raw, id="read", cut=[21, 40, 92])]),
        Turn.of(text="read complete"),
        Turn.of(text="replayed"),
    )
    session = await probe.session(model=MODEL, tools=["Read"])
    assert (await session.chat("read the selected path")).data[
        "result"
    ] == "read complete"
    result = session.watch.events("tool_call_result")[-1].data
    assert result["tool_success"] and "selected the final path" in result["tool_result"]
    await probe.restart_gateway()
    resumed = await probe.resume(session.session_id)
    assert (await resumed.chat("recall the tool call")).data["result"] == "replayed"
    for index in (1, 2):
        messages = probe.request(MODEL, index).body["messages"]
        (call,) = [tool for m in messages for tool in m.get("tool_calls", [])]
        assert call["id"] == "read"
        assert call["function"]["arguments"] == expected


@pytest.mark.probe_env(models=[MODEL], provider_extra={"protocol": "anthropic"})
@pytest.mark.asyncio
async def test_thinking_change_diverges_before_history(probe: Probe) -> None:
    probe.register(
        MODEL,
        Turn.of(text="first", usage=Usage(prompt_tokens=1000, completion_tokens=1)),
        Turn.of(
            text="next",
            usage=Usage(prompt_tokens=1200, completion_tokens=1, cached_tokens=1000),
        ),
    )
    session = await probe.session(model=MODEL)
    assert (await session.chat("one")).data["result"] == "first"
    http = probe.driver_required.http
    await http.request(
        "POST",
        "/api/session/update",
        body={"session_id": session.session_id, "thinking": True},
    )
    assert (await session.chat("two")).data["result"] == "next"
    before, after = probe.requests_for(MODEL)
    assert before.headers["user-agent"] == after.headers["user-agent"] == "wing-gateway"
    assert "anthropic-beta" not in before.headers
    assert after.body["thinking"] == {"type": "enabled", "budget_tokens": 4096}
    report = await http.request(
        "GET", "/api/session/cache", params={"session_id": session.session_id}
    )
    latest, first = report["calls"]
    assert latest["fp"] != first["fp"]
    assert latest["expected"] is None and latest["cached"] == 1000
    live = session.watch.events("llm_call_metrics")[-1].data
    assert live["cache_verdict"] == latest["verdict"] == "prefix_broken"
    assert live["cache_diverged"] == report["forks"][0]["label"] == "system:wire"


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
async def test_nonfinite_tool_numbers_are_rejected_before_execution(
    probe: Probe,
) -> None:
    probe.allow_arguments_error("Nonfinite tokens are invalid JSON in new calls")
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Write",
                    '{"path":"forbidden.txt","content":"ignored","z":[NaN,Infinity,-Infinity]}',
                    id="invalid",
                )
            ]
        ),
        Turn.of(text="corrected"),
    )
    session = await probe.session(model=MODEL, tools=["Write"], yolo=True)
    result = await session.chat("check input before writing")
    assert result.data["result"] == "corrected"
    probe.files.assert_missing("forbidden.txt")
    (failure,) = session.watch.events("tool_call_result")
    assert failure.data["tool_success"] is False
    assert "Invalid JSON" in failure.data["tool_result"]
    messages = probe.request(MODEL, 1).body["messages"]
    (call,) = [tool for message in messages for tool in message.get("tool_calls", [])]
    assert call["function"]["arguments"] == "{}"
    assert "NOT executed" in probe.context(MODEL, 1).messages[-1].content
