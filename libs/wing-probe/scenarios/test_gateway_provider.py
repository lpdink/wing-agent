"""Provider edge cases through the gateway's public turn and compaction APIs."""

from __future__ import annotations

from typing import Any

import pytest

from wing_probe import Probe, ToolCall, Turn, Usage
from wing_probe.driver import DriverHttpError
from wing_probe.provider import server

OPENAI = "probe/provider-compat"
ANTHROPIC = "probe/provider-compat-anthropic"


@pytest.mark.parametrize(
    ("model",),
    [
        pytest.param(OPENAI, marks=pytest.mark.probe_env(models=[OPENAI])),
        pytest.param(
            ANTHROPIC,
            marks=pytest.mark.probe_env(
                models=[ANTHROPIC], provider_extra={"protocol": "anthropic"}
            ),
        ),
    ],
)
@pytest.mark.asyncio
async def test_invalid_tool_unicode_is_returned_to_the_model(
    probe: Probe, model: str
) -> None:
    probe.register(
        model,
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Bash",
                    r'{"command":"printf rejected > rejected.txt # \ud800"}',
                    cut=20,
                )
            ]
        ),
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Bash", r'{"command":"printf \ud83d\ude00 > accepted.txt"}', cut=20
                )
            ]
        ),
        Turn.of(text="recovered", usage=Usage(prompt_tokens=9, completion_tokens=2)),
    )
    probe.allow_arguments_error(
        "The first tool call intentionally contains a lone surrogate"
    )
    session = await probe.session(model=model, yolo=True)

    result = await session.chat("write the file")
    assert result.data["subtype"] == "success", result.data
    assert result.data["result"] == "recovered", result.data
    assert probe.requests.count(model) == 3, probe.requests.summary()
    probe.files.assert_missing("rejected.txt")
    probe.files.assert_content("accepted.txt", equals="😀")
    history = probe.history(session)
    history.assert_tool_pairing(allow_arguments_error=True)
    history.assert_chain_invariants()
    rejects = session.watch.events(type="tool_call_result")
    assert [event.data["tool_success"] for event in rejects] == [False, True]
    assert "lone surrogate" in rejects[0].data["tool_result"]
    assert "lone surrogate" in probe.context(model, 1).messages[-1].content


@pytest.mark.probe_env(models=[ANTHROPIC], provider_extra={"protocol": "anthropic"})
@pytest.mark.asyncio
async def test_anthropic_idless_stream_tool_does_not_enter_history(
    probe: Probe,
) -> None:
    probe.register(
        ANTHROPIC,
        Turn.of(
            text="reply",
            tool_calls=[
                ToolCall("Bash", {"command": "touch rejected.txt"}, omit_id=True)
            ],
        ),
        Turn.of(text="second reply"),
    )
    session = await probe.session(model=ANTHROPIC, yolo=True)

    result = await session.chat("first")
    assert result.data["subtype"] == "success", result.data
    assert result.data["result"] == "reply"
    session.watch.assert_never("tool_call")
    session.watch.assert_never("tool_call_result")
    probe.files.assert_missing("rejected.txt")
    assert [message["role"] for message in probe.history(session).messages()] == [
        "user",
        "assistant",
    ]
    await session.chat("second")
    assert probe.requests.count(ANTHROPIC) == 2, probe.requests.summary()
    assert [msg.role for msg in probe.context(ANTHROPIC, 1).messages] == [
        "user",
        "assistant",
        "user",
    ]
    assert not probe.context(ANTHROPIC, 1).messages[1].tool_calls
    probe.history(session).assert_chain_invariants()


@pytest.mark.parametrize("choice", [None, {}, {"message": None}])
@pytest.mark.probe_env(
    models=[OPENAI], provider_extra={"max_retries": 1, "max_retry_delay": 0}
)
@pytest.mark.asyncio
async def test_compact_empty_success_payload_is_not_retried(
    probe: Probe, monkeypatch: pytest.MonkeyPatch, choice: dict[str, Any] | None
) -> None:
    def completion_response(*args: Any, **kwargs: Any) -> dict[str, Any]:
        return {
            "choices": [] if choice is None else [choice],
            "error": {"message": "fixture upstream response has no completion"},
        }

    monkeypatch.setattr(server, "completion_response", completion_response)
    probe.register(OPENAI, Turn.of(text="reply"), Turn.of(text="ignored"))
    session = await probe.session(model=OPENAI)
    await session.chat("preserve this history")
    before = probe.history(session).describe()

    with pytest.raises(DriverHttpError) as failure:
        await session.compact()

    assert failure.value.status == 400, failure.value
    assert "can't extract summary" in str(failure.value.call.response)
    assert probe.requests.count(OPENAI) == 2, probe.requests.summary()
    assert not probe.requests.last(OPENAI).stream
    assert probe.history(session).describe() == before
    session.watch.assert_never("compact_done")


@pytest.mark.probe_env(
    models=[OPENAI], provider_extra={"max_retries": 0, "timeout_first_chunk": 0}
)
@pytest.mark.asyncio
async def test_zero_header_timeout_is_an_explicit_deadline(probe: Probe) -> None:
    probe.register(OPENAI, Turn.of(text="too late", header_delay=0.2))
    session = await probe.session(model=OPENAI)

    await session.send("try once")
    error = await session.watch.expect("error", within=5)
    assert "timeout" in str(error.data).lower()
    await session.watch.expect("done", within=5)
    assert [message["role"] for message in probe.history(session).messages()] == [
        "user"
    ]
    assert probe.requests.count(OPENAI) <= 1, probe.requests.summary()
    session.watch.assert_never("notice")
