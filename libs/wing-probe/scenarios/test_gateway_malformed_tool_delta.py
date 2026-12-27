"""An undecodable OpenAI tool delta must not turn earlier text into a reply."""

import json

import pytest

from wing_probe import Probe, Turn

MODEL = "probe/malformed-tool-delta"


@pytest.mark.parametrize(
    "retries",
    [
        pytest.param(
            budget,
            id=case,
            marks=pytest.mark.probe_env(
                models=[MODEL],
                provider_extra={"max_retries": budget, "max_retry_delay": 0},
            ),
        )
        for budget, case in [(0, "no-retry"), (1, "one-retry")]
    ],
)
@pytest.mark.asyncio
async def test_malformed_tool_delta_discards_attempt(
    probe: Probe, retries: int
) -> None:
    call = {
        "index": 0,
        "id": "lost",
        "function": {"name": "Read", "arguments": {"path": "private-tool-path"}},
    }
    chunk = {"choices": [{"delta": {"tool_calls": [call]}}]}
    probe.register(
        MODEL,
        Turn.of(
            text="partial",
            finish="tool_calls",
            noise_after="first_content",
            noise=(f"data: {json.dumps(chunk)}\n\n",),
        ),
        Turn.of(text="recovered"),
    )
    session = await probe.session(model=MODEL, tools=["Read"])
    await session.send("test")
    await session.watch.expect("done")

    (result,) = [event.data for event in session.watch.events("turn_result")]
    history = [message["content"] for message in probe.history(session).messages()]
    notices = [
        event.data
        for event in session.watch.events("notice")
        if "attempt" in event.data
    ]
    if retries:
        assert result["subtype"] == "success", result
        assert result["result"] == "recovered", result
        session.watch.assert_never("error")
        first, retry = probe.requests_for(MODEL)
        assert retry.body["messages"] == first.body["messages"]
        assert history == ["test", "recovered"]
        assert [notice["attempt"] for notice in notices] == [1]
    else:
        assert result["subtype"] == "error_during_execution", result
        assert result["errors"] and session.watch.events("error")
        assert history == ["test"]
        assert notices == []
    messages = [
        *result["errors"],
        *(event.data["message"] for event in session.watch.events("error")),
        *(notice["message"] for notice in notices),
    ]
    for message in messages:
        assert message and "private-tool-path" not in message
        assert "json: cannot unmarshal" not in message
        assert "Go struct field" not in message
        assert "provider.openAITool" not in message
    assert probe.requests.count(MODEL) == 1 + retries
    session.watch.assert_never(["tool_call", "tool_call_result"])
