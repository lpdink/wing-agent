"""唤醒场景：内置信封的形状（长正文截断 / 多问题 ask）。

被守的语义（`wing/wake/envelope.py`，前端与文档都照抄这一页）：

- done 信封带 source 的最后一条正文，但信封是**通知不是转储**：正文截断到 2000 字符
  并补一个省略号（`…`）——否则一次长回答就能把被唤醒会话的首个请求顶到窗口边缘；
- ask 信封一问一行（`- [header] 问题  (选项 / 选项)`），并且回答提示随问题数量切换：
  单问给 `header: <answer>` 的例子，多问给 `"<header>: <answer>  # 每题一行"`。
  多问的回答本身就是逐行回写——顺带断言它真的被还原成多行答案（工具结果）。

两条都用真会话跑：信封在 `runtime.post` 之前被拼装，是投递路径上唯一的正文来源。
"""

from __future__ import annotations

import pytest

from wing_probe import Probe, ToolCall, Turn
from wing_probe.watch import Event

TRUNCATE_MODEL = "probe/wake-envelope-truncate"
PARENT_MODEL = "probe/wake-envelope-parent"
ASK_MODEL = "probe/wake-envelope-ask"

ACK = "ack"
LONG_TEXT = "x" * 2500
#: 信封正文上限（`envelope.MESSAGE_LIMIT`）——超出部分被省略号取代。
MESSAGE_LIMIT = 2000

COLOR = {
    "id": "color",
    "header": "Color",
    "question": "Which color?",
    "options": [{"label": "red"}, {"label": "blue"}],
}
SIZE = {
    "id": "size",
    "header": "Size",
    "question": "Which size?",
    "options": [{"label": "S"}, {"label": "L"}],
}


def _envelope_text(event: Event) -> str:
    return event.data.get("content") or ""


@pytest.mark.probe_env(models=[TRUNCATE_MODEL, PARENT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_done_envelope_truncates_a_long_last_message(probe: Probe) -> None:
    """2000 字符以上的收口正文被截断并补省略号（信封不是转储）。"""
    probe.register(TRUNCATE_MODEL, Turn.of(text=LONG_TEXT))
    probe.register(PARENT_MODEL, *[Turn.of(text=ACK) for _ in range(4)])
    child = await probe.session(model=TRUNCATE_MODEL)
    parent = await probe.session(model=PARENT_MODEL)

    await probe.driver_required.http.create_wake(
        kind="session",
        target_session_id=parent.session_id,
        source_session_id=child.session_id,
    )
    await child.chat("say something long")

    event = await parent.watch.expect(
        "user_message_accepted",
        where=lambda e: "finished" in _envelope_text(e),
        within=20,
    )
    envelope = _envelope_text(event)
    body = envelope.split("Last message:\n", 1)[1].split("\n\nInspect:", 1)[0]
    assert body == LONG_TEXT[:MESSAGE_LIMIT] + "…", (
        f"长正文没有被截断到 {MESSAGE_LIMIT} 字符 + 省略号：len={len(body)}"
    )
    assert LONG_TEXT not in envelope  # 原样透传就是没截断
    assert f"Inspect:   wing tail {child.session_id}" in envelope, envelope


@pytest.mark.probe_env(models=[ASK_MODEL, PARENT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_multi_question_ask_envelope_lists_every_question(probe: Probe) -> None:
    """一次问多个问题：信封逐条列出，回答提示切换成「每题一行」。"""
    probe.register(
        ASK_MODEL,
        Turn.of(tool_calls=[ToolCall("AskUserQuestion", {"questions": [COLOR, SIZE]})]),
        Turn.of(text="both answered"),
    )
    probe.register(PARENT_MODEL, *[Turn.of(text=ACK) for _ in range(4)])
    child = await probe.session(model=ASK_MODEL)
    parent = await probe.session(model=PARENT_MODEL)

    created = (
        await probe.driver_required.http.create_wake(
            kind="session",
            target_session_id=parent.session_id,
            source_session_id=child.session_id,
        )
    )["wake"]

    await child.send("ask me two things")
    event = await parent.watch.expect(
        "user_message_accepted",
        where=lambda e: "is waiting for your answer" in _envelope_text(e),
        within=20,
    )
    envelope = _envelope_text(event)

    assert (
        "Question:\n- [Color] Which color?  (red / blue)\n- [Size] Which size?  (S / L)"
        in envelope
    ), envelope
    # 多问的回答提示是逐行形态（单问才是 `Color: <answer>` 的例子）
    assert '-p "<header>: <answer>  # 每题一行"' in envelope, envelope
    tool_call_id = envelope.split("tool_call_id=", 1)[1].split(")", 1)[0]
    assert f"Answer: wing run -r {child.session_id} --tool-call-id {tool_call_id}" in (
        envelope
    ), envelope

    # ask 不消耗 done 配额：触发器仍然武装
    assert (await probe.driver_required.http.list_wakes())["wakes"][0]["state"] == (
        "active"
    )
    assert (await probe.driver_required.http.list_wakes())["wakes"][0]["id"] == (
        created["id"]
    )

    # 照着「每题一行」回答 → 两行答案被还原成逐行结果
    await child.answer(tool_call_id, "Color: red\nSize: L")
    turn = await child.watch.expect("turn_result", within=20)
    assert turn.data["result"] == "both answered", turn.data
    tool_messages = [
        message.get("content") or ""
        for message in probe.history(child).messages()
        if message["role"] == "tool"
    ]
    assert any("red\nL" in content for content in tool_messages), tool_messages
