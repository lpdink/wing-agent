"""OpenAI provider contract through the real gateway and fake upstream."""

from __future__ import annotations

import pytest

from wing_probe import Probe, ToolCall, Turn, Usage, message_semantics

OPENAI_MODEL = "probe/openai-assembler-contract"
TRUNCATED_MODEL = "probe/openai-assembler-truncated"


@pytest.mark.probe_env(models=[OPENAI_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_openai_text_thinking_tool_and_usage_close_normally(probe: Probe) -> None:
    probe.register(
        OPENAI_MODEL,
        Turn.of(
            thinking="think first",
            text="answer",
            tool_calls=[ToolCall("Bash", {"command": "printf probe"}, cut=12)],
            chunk=3,
            usage=Usage(prompt_tokens=120, completion_tokens=20, cached_tokens=80),
        ),
        Turn.of(text="done"),
    )
    session = await probe.session(model=OPENAI_MODEL, tools=["Bash"], yolo=True)

    result = await session.chat("run the command")

    assert result.data["result"] == "done", result.data
    session.watch.assert_never("error")
    assert session.watch.events("tool_call")
    assert session.watch.events("tool_call_result")

    assistant = [
        message
        for message in session.history.messages()
        if message["role"] == "assistant"
    ][0]
    blocks = message_semantics(assistant)["content_blocks"]
    assert [block["type"] for block in blocks] == ["thinking", "text", "tool_use"]
    assert blocks[0]["thinking"] == "think first"
    assert blocks[1]["text"] == "answer"
    assert blocks[2]["id"] == session.watch.events("tool_call")[0].data["tool_call_id"]
    assert blocks[2]["input"] == {"command": "printf probe"}
    assert probe.request(OPENAI_MODEL, 0).body["stream_options"] == {
        "include_usage": True
    }


@pytest.mark.probe_env(models=[TRUNCATED_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_openai_truncated_tool_is_visible_and_never_executed(
    probe: Probe,
) -> None:
    probe.register(
        TRUNCATED_MODEL,
        Turn.of(
            text="partial",
            tool_calls=[ToolCall("Bash", {"command": "printf must-not-run"})],
            truncated=True,
        ),
        Turn.of(text="recovered"),
    )
    session = await probe.session(model=TRUNCATED_MODEL, tools=["Bash"], yolo=True)

    result = await session.chat("go")

    assert result.data["result"] == "recovered", result.data
    session.watch.assert_never("tool_call")
    notices = session.watch.events("notice")
    assert notices and notices[0].data["attempt"] == 1
    messages = session.history.messages()
    assert [message["role"] for message in messages] == [
        "user",
        "assistant",
        "assistant",
    ]
    assert messages[1]["content"] == "partial"
    assert messages[2]["content"] == "recovered"
