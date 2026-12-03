"""Unavailable tools and execution exceptions are fed back to the model."""

from __future__ import annotations


import pytest

from wing_probe import Probe, Session, ToolCall, Turn
from wing_probe.watch import Event

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
RESULT_MODEL = "probe/tools-result"


def _result(session: Session, call_id: str) -> Event:
    matches = [
        event
        for event in session.watch.events(type="tool_call_result")
        if event.data["tool_call_id"] == call_id
    ]
    assert len(matches) == 1, [event.data for event in matches]
    return matches[0]


@pytest.mark.probe_env(models=[RESULT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_undeclared_tool_and_tool_exception_are_model_visible(
    probe: Probe,
) -> None:
    """未声明的工具不执行；工具内异常变成回执而不炸轮次。

    WHEN 会话只声明了 Read，剧本却调用 Write（未声明）与一个参数类型错掉的 Read
    THEN 前者得到 ``Error: unknown tool: Write, …``（文件确实没被创建），后者得到
    ``Error executing tool 'Read': …``；两条都是 `tool_success=false` 的回执，
    轮次照常收尾。
    """
    probe.register(
        RESULT_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Write",
                    {"path": "out.txt", "content": "should not exist"},
                    id="x_write",
                ),
                ToolCall("Read", {"path": "big.txt", "limit": "abc"}, id="x_bad_limit"),
            ]
        ),
        Turn.of(text="handled"),
    )
    session = await probe.session(model=RESULT_MODEL, tools=["Read"])

    await session.chat("call tools that cannot run")
    unknown = _result(session, "x_write")
    assert unknown.data["tool_success"] is False, unknown.data
    assert unknown.data["tool_result"] == (
        "Error: unknown tool: Write, or you don't have permission to use it."
    ), unknown.data
    probe.files.assert_missing("out.txt")

    broken = _result(session, "x_bad_limit")
    assert broken.data["tool_success"] is False, broken.data
    assert str(broken.data["tool_result"]).startswith(
        "Error executing tool 'Read': "
    ), broken.data
    session.watch.assert_never("error")
