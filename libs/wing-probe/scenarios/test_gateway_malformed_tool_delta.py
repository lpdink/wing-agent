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
            marks=pytest.mark.probe_env(
                models=[MODEL],
                provider_extra={"max_retries": budget, "max_retry_delay": 0},
            ),
        )
        for budget in (0, 1)
    ],
)
@pytest.mark.asyncio
async def test_malformed_tool_delta_discards_attempt(
    probe: Probe, retries: int
) -> None:
    call = {
        "index": 0,
        "id": "lost",
        "function": {"name": "Read", "arguments": {"path": "note"}},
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
        event.data["attempt"]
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
        assert notices == [1]
    else:
        assert result["subtype"] == "error_during_execution", result
        assert result["errors"] and session.watch.events("error")
        assert history == ["test"]
        assert notices == []
    assert probe.requests.count(MODEL) == 1 + retries
    session.watch.assert_never(["tool_call", "tool_call_result"])
