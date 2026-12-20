"""Shared assembler tests for OpenAI tool argument deltas."""

from wing.provider.assembler import ResponseAssembler
from wing.provider.events import BlockFinished, BlockStarted, ToolArgumentsDelta


def test_id_arriving_after_arguments_flushes_the_buffered_prefix():
    assembler = ResponseAssembler()
    assembler.consume(
        [
            BlockStarted(index=2, kind="tool_use"),
            ToolArgumentsDelta(index=2, arguments='{"command":'),
        ]
    )
    response = assembler.consume(
        [
            BlockStarted(index=2, kind="tool_use", tool_id="call-1", tool_name="Bash"),
        ]
    )
    assert response and response.tool_call_deltas
    assert response.tool_call_deltas[0].args_fragment == '{"command":'
    assert assembler.pending_tool_calls()[0].args_fragment == '{"command":'


def test_tool_delta_marks_the_final_fragment():
    assembler = ResponseAssembler()
    assembler.consume(
        [
            BlockStarted(index=2, kind="tool_use", tool_id="call-1", tool_name="Bash"),
            ToolArgumentsDelta(index=2, arguments='{"command":"ls"}'),
        ]
    )
    response = assembler.consume([BlockFinished(index=2)])
    assert response is not None
    assert response.tool_call_deltas and response.tool_call_deltas[-1].is_final
    assert response.tool_call_deltas[-1].args_fragment == ""


def test_arguments_are_parsed_only_at_block_finish():
    assembler = ResponseAssembler()
    assembler.consume(
        [
            BlockStarted(index=2, kind="tool_use", tool_id="call-1", tool_name="Bash"),
            ToolArgumentsDelta(index=2, arguments='{"command":"ls"}'),
        ]
    )
    assert assembler.snapshot_blocks() is None
    assembler.consume([BlockFinished(index=2)])
    result = assembler.finish()
    assert result.tool_calls and result.tool_calls[0].arguments == {"command": "ls"}


def test_invalid_tool_argument_shapes_keep_error_details_without_raising():
    from wing.provider.base import parse_tool_args

    for raw in ('{"command":', "[1, 2]", '{"value":"\\ud800"}'):
        arguments, error = parse_tool_args(raw)
        assert arguments == {}
        assert error


def test_multiple_tool_indexes_keep_independent_argument_buffers():
    assembler = ResponseAssembler()
    assembler.consume(
        [
            BlockStarted(2, "tool_use", tool_id="a", tool_name="Bash"),
            ToolArgumentsDelta(2, '{"a":'),
            BlockStarted(3, "tool_use", tool_id="b", tool_name="Read"),
            ToolArgumentsDelta(3, '{"b":'),
            ToolArgumentsDelta(2, "1}"),
            ToolArgumentsDelta(3, "2}"),
        ]
    )
    response = assembler.consume([BlockFinished(2), BlockFinished(3)])
    assert response and response.tool_calls
    assert [call.arguments for call in response.tool_calls] == [{"a": 1}, {"b": 2}]
