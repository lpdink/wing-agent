"""Reject unaddressable tool batches before any call can execute."""

from __future__ import annotations

import pytest

from wing_probe import Event, Probe, ToolCall, Turn, Usage

MODEL = "probe/react-invalid-tool-call-ids"
DUPLICATE_ID = "model-generated-shared-id"


@pytest.mark.asyncio
@pytest.mark.parametrize("mixed", [False, True], ids=["invalid-only", "mixed"])
@pytest.mark.parametrize(
    "missing_id",
    [
        pytest.param(
            False, marks=pytest.mark.probe_env(models=[MODEL]), id="openai-duplicate"
        ),
        pytest.param(
            False,
            marks=pytest.mark.probe_env(
                models=[MODEL], provider_extra={"protocol": "anthropic"}
            ),
            id="anthropic-duplicate",
        ),
        pytest.param(
            True, marks=pytest.mark.probe_env(models=[MODEL]), id="openai-missing"
        ),
    ],
)
async def test_rejects_tool_call_batch_before_execution(
    probe: Probe, missing_id: bool, mixed: bool
) -> None:
    calls: list[ToolCall] = []
    preview_ids: set[str] = set()
    if mixed:
        calls.append(
            ToolCall("Bash", {"command": "printf ran > unexpected.txt"}, id="valid")
        )
        preview_ids.add("valid")
    if not missing_id:
        preview_ids.add(DUPLICATE_ID)
    for topic in ["Color"] if missing_id else ["Color", "City"]:
        question = {
            "id": topic,
            "header": topic,
            "question": f"Pick a {topic}?",
            "options": [{"label": "x"}],
        }
        calls.append(
            ToolCall(
                "AskUserQuestion",
                {"questions": [question]},
                id=None if missing_id else DUPLICATE_ID,
                omit_id=missing_id,
            )
        )
    probe.register(
        MODEL,
        Turn.of(
            text="This text must stay out of history",
            tool_calls=calls,
            usage=Usage(prompt_tokens=111, completion_tokens=17, cached_tokens=9),
        ),
        Turn.of(text="recovered"),
    )
    session = await probe.session(model=MODEL, yolo=True)
    watch = session.watch
    start = watch.cursor
    await session.send("start")

    result = await watch.expect(["turn_result", "ask", "tool_call"])
    assert result.type == "turn_result", result.data
    error = await watch.expect("error")
    done = await watch.expect("done")
    assert result.data["subtype"] == "error_during_execution"
    assert result.data["is_error"] is True
    assert result.data["usage"] == {
        "input_tokens": 111,
        "output_tokens": 17,
        "cached_tokens": 9,
    }
    reason = "empty tool_call_id" if missing_id else "duplicate tool_call_id"
    for detail in (result.data["errors"][0], error.data["message"]):
        assert reason in detail
        assert "本批工具均未执行" in detail
        assert DUPLICATE_ID not in detail

    def in_turn(event: Event) -> bool:
        return start <= event.index <= done.index

    previews = watch.events("tool_call_stream", where=in_turn)
    assert {event.data["tool_call_id"] for event in previews} == preview_ids
    assert all(event.index < result.index for event in previews)
    assert {
        event.data["tool_call_id"] for event in previews if event.data["args_fragment"]
    } == preview_ids
    watch.assert_never(
        [
            "ask",
            "tool_call",
            "tool_call_result",
            "tool_result_turn",
            "assistant_turn",
            "notice",
        ],
        where=in_turn,
    )
    probe.files_of(session).assert_missing("unexpected.txt")
    assert probe.requests.count(MODEL) == 1
    assert (await session.info())["status"] == "idle"
    assert [m["role"] for m in session.history.messages()] == ["user"]

    recovered = await session.chat("continue")
    await watch.expect("done")
    assert recovered.data["subtype"] == "success"
    assert recovered.data["result"] == "recovered"
    assert probe.requests.count(MODEL) == 2
    assert [m["role"] for m in session.history.messages()] == [
        "user",
        "user",
        "assistant",
    ]
