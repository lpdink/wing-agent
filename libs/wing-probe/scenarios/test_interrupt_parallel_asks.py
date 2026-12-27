"""并发提问被中断时，只有仍挂起的调用应收到合成结果。"""

from __future__ import annotations

import pytest

from wing_probe import Probe, ToolCall, Turn

MODEL = "probe/interrupt-parallel-asks"
INTERRUPTED = "Tool call interrupted by user."
INVALID = "At least one question is required."


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_interrupt_preserves_completed_answers_and_errors(probe: Probe) -> None:
    calls = [
        ToolCall("AskUserQuestion", {"questions": [{"question": name}]}, id=name)
        for name in ("first", "answered", "last")
    ]
    calls.append(ToolCall("AskUserQuestion", {"questions": []}, id="invalid"))
    probe.register(MODEL, Turn.of(tool_calls=calls), Turn.of(text="resumed"))
    session = await probe.session(model=MODEL, tools=["AskUserQuestion"])
    await session.send("ask in parallel")
    watch = session.watch
    # 提问和参数错误可乱序到达，等四次调用都已上报再定向答复。
    for _ in calls:
        await watch.expect(["ask", "tool_call_result"], within=15)
    assert {e.data["tool_call_id"] for e in watch.events("ask")} == {
        "first",
        "answered",
        "last",
    }
    await session.send("confirmed", tool_call_id="answered")
    await watch.expect("tool_call_result", where={"tool_call_id": "answered"})
    assert (await session.interrupt())["ok"] is True
    await watch.expect("tool_result_turn", where={"tool_use_id": "last"})
    await watch.expect("interrupted", within=15)

    results = [e.data for e in watch.events("tool_call_result")]
    assert [
        (r["tool_call_id"], r["tool_result"], r["tool_success"]) for r in results
    ] == [
        ("invalid", INVALID, False),
        ("answered", "confirmed", True),
        ("first", INTERRUPTED, False),
        ("last", INTERRUPTED, False),
    ]
    assert all(r["duration_ms"] >= 0 for r in results[:2])
    assert all("duration_ms" not in r for r in results[2:])
    assert [
        (e.data["tool_use_id"], e.data.get("interrupted"))
        for e in watch.events("tool_result_turn")
    ] == [("invalid", None), ("answered", None), ("first", True), ("last", True)]
    assert sorted(
        (e.data["tool_call_id"], e.data["state"]) for e in watch.events("ask_settled")
    ) == [("answered", "answered"), ("first", "interrupted"), ("last", "interrupted")]

    # 后续请求按模型调用序回放，保留成功、普通失败和两条中断结果。
    assert (await session.chat("continue")).data["result"] == "resumed"
    follow_up = probe.context(MODEL, 1)
    follow_up.assert_tool_pairing()
    assert [
        (m.tool_call_id, m.content) for m in follow_up.messages if m.role == "tool"
    ] == [
        ("first", INTERRUPTED),
        ("answered", "confirmed"),
        ("last", INTERRUPTED),
        ("invalid", INVALID),
    ]
