"""OpenAI replay contract for the shared Provider response assembler."""

from __future__ import annotations

from typing import Any

from wing.provider.assembler import ResponseAssembler
from wing.provider.events import (
    BlockFinished,
    BlockStarted,
    GenerationFinished,
    ProviderFailure,
    TextDelta,
    ToolArgumentsDelta,
    UsageSnapshot,
)
from wing.provider.openai.provider import OpenAICompatProvider


REPLAY_PAYLOAD: dict[str, Any] = {
    "choices": [
        {
            "finish_reason": "tool_calls",
            "message": {
                "reasoning_content": "think",
                "content": "answer",
                "tool_calls": [
                    {
                        "id": "call-1",
                        "function": {
                            "name": "Bash",
                            "arguments": '{"command":"ls"}',
                        },
                    }
                ],
            },
        }
    ],
    "usage": {
        "prompt_tokens": 120,
        "completion_tokens": 20,
        "prompt_tokens_details": {"cached_tokens": 80},
    },
}


def _stream_batches() -> list[list]:
    return [
        [
            BlockStarted(index=0, kind="thinking"),
            TextDelta(index=0, text="think", kind="thinking"),
        ],
        [
            BlockStarted(index=1, kind="text"),
            TextDelta(index=1, text="answer", kind="text"),
        ],
        [
            BlockStarted(index=2, kind="tool_use", tool_id="call-1", tool_name="Bash"),
            ToolArgumentsDelta(index=2, arguments='{"command":"ls"}'),
        ],
        [BlockFinished(index=2), GenerationFinished(stop_reason="tool_calls")],
        [UsageSnapshot(prompt_tokens=120, completion_tokens=20, cached_tokens=80)],
    ]


def _summary(response):
    return {
        "content": response.content,
        "reasoning": response.reasoning_content,
        "blocks": [block.model_dump() for block in response.content_blocks or []],
        "tools": [tool.model_dump() for tool in response.tool_calls or []],
        "usage": response.usage.model_dump(),
    }


def test_sync_and_stream_replay_have_the_same_final_semantics():
    choice = REPLAY_PAYLOAD["choices"][0]
    message = choice["message"]
    sync = ResponseAssembler(model="gpt-replay", request_id="req-replay")
    sync.consume(
        OpenAICompatProvider._sync_events(REPLAY_PAYLOAD, choice, message, "req-replay")
    )
    sync_result = sync.finish(first_chunk_rt_ms=12.0, tokens_per_sec=2.0)

    stream = ResponseAssembler(model="gpt-replay", request_id="req-replay")
    for batch in _stream_batches():
        stream.consume(batch)
    stream_result = stream.finish(first_chunk_rt_ms=12.0, tokens_per_sec=2.0)

    assert _summary(sync_result) == _summary(stream_result)
    assert sync_result.tool_calls and sync_result.tool_calls[0].arguments == {
        "command": "ls"
    }


def test_tool_arguments_are_parsed_only_after_block_finished():
    assembler = ResponseAssembler(model="gpt-replay")
    source = '{"command":"ls"}'
    assembler.consume(
        [
            BlockStarted(index=2, kind="tool_use", tool_id="call-1", tool_name="Bash"),
            ToolArgumentsDelta(index=2, arguments=source[:10]),
        ]
    )
    assembler.consume([ToolArgumentsDelta(index=2, arguments=source[10:])])

    assert assembler.pending_tool_calls()[0].args_fragment == source
    assert assembler.unfinished_tool_calls() == 1
    assert assembler.snapshot_blocks() is None

    assembler.consume([BlockFinished(index=2)])
    result = assembler.finish()
    assert result.tool_calls and result.tool_calls[0].arguments == {"command": "ls"}
    tool_block = next(
        block for block in result.content_blocks or [] if block.type == "tool_use"
    )
    assert tool_block.input == {"command": "ls"}


def test_event_keeps_the_decoded_string_reference():
    source = "a long decoded response"
    event = TextDelta(index=1, text=source, kind="text")
    assert event.text is source


def test_provider_failure_has_no_success_final_frame():
    assembler = ResponseAssembler(model="gpt-replay", request_id="req-replay")
    assert (
        assembler.consume(
            [ProviderFailure(error_class="stream_idle", message="stalled")]
        )
        is None
    )
    assert assembler.failure is not None
    assert assembler.failure.error_class == "stream_idle"
