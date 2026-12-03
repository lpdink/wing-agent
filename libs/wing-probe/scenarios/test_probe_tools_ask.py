"""AskUserQuestion 工具场景：入参校验的失败面与答复投影。

被守的语义（`tools/builtin/ask_user.py`）：

- **入参校验**发生在提问之前：0 个问题 / 超过 4 个问题 / 重复 id / 问题不是对象 /
  问句为空 / 选项不是字符串或对象 / 选项 label 为空 / 选项超过 4 个 / 选项 label 重复
  ——都是 `ToolError`，用户**根本不会被叫醒**（零 AskEvent）；
- **归一化**：字符串选项等价于 ``{label}``、缺 `header` 时回落 `id`、
  `multiSelect` 与 `multi_select` 两种写法同义；
- **答复投影**：面板逐行 ``header: answer`` 回写被还原成答案正文（前缀剥掉、答案里的
  冒号保留）、答案行多于问题数时多出来的行原样附在末尾、取消哨兵回给模型的是工具自己
  的取消说明（哨兵不外泄）。

断言面：事件时间线（`ask` 载荷、`tool_call_result` 回执、`ask_settled`）、ask 次数。
"""

from __future__ import annotations

import pytest

from wing_probe import Probe, Session, ToolCall, Turn
from wing_probe.watch import Event

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
ASK_MODEL = "probe/tools-ask-args"

#: 前端在确认页点取消时回写的哨兵 / 工具返回给模型的说明（协议常量）。
CANCEL_TOKEN = "__wing_ask_cancelled__"
CANCEL_RESULT = "User cancelled the questions. Proceed with your best judgment."


def _result(session: Session, call_id: str) -> Event:
    matches = [
        event
        for event in session.watch.events(type="tool_call_result")
        if event.data["tool_call_id"] == call_id
    ]
    assert len(matches) == 1, [event.data for event in matches]
    return matches[0]


def _error(session: Session, call_id: str) -> str:
    result = _result(session, call_id)
    assert result.data["tool_success"] is False, result.data
    return str(result.data["tool_result"])


def _valid_question(qid: str, header: str, question: str) -> dict:
    return {"id": qid, "header": header, "question": question}


@pytest.mark.probe_env(models=[ASK_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_ask_argument_validation_never_wakes_the_user(probe: Probe) -> None:
    """九种非法入参：每一种都是 ToolError，且一次 AskEvent 都不发。

    WHEN 剧本在同一轮里发出九个形状各异的问题载荷（空列表 / 五问 / 重复 id /
    非对象 / 空问句 / 坏选项 / 空 label / 五选项 / 重复 label）
    THEN 九条回执各自报出精确原因（含问题 id 与下标），`tool_success=false`，
    并且 ask 事件数为零——校验失败的提问不该弹到用户面前。
    """
    probe.register(
        ASK_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall("AskUserQuestion", {"questions": []}, id="a_none"),
                ToolCall(
                    "AskUserQuestion",
                    {
                        "questions": [
                            _valid_question(f"q{i}", f"Q{i}", "?") for i in range(5)
                        ]
                    },
                    id="a_too_many",
                ),
                ToolCall(
                    "AskUserQuestion",
                    {
                        "questions": [
                            _valid_question("dup", "A", "first?"),
                            _valid_question("dup", "B", "second?"),
                        ]
                    },
                    id="a_dup_id",
                ),
                ToolCall(
                    "AskUserQuestion",
                    {"questions": ["not-an-object"]},
                    id="a_not_object",
                ),
                ToolCall(
                    "AskUserQuestion",
                    {"questions": [{"id": "blank", "header": "B", "question": "  "}]},
                    id="a_blank_question",
                ),
                ToolCall(
                    "AskUserQuestion",
                    {
                        "questions": [
                            {
                                "id": "bad_option",
                                "header": "C",
                                "question": "pick?",
                                "options": [123],
                            }
                        ]
                    },
                    id="a_bad_option",
                ),
                ToolCall(
                    "AskUserQuestion",
                    {
                        "questions": [
                            {
                                "id": "empty_label",
                                "header": "D",
                                "question": "pick?",
                                "options": [{"description": "no label"}],
                            }
                        ]
                    },
                    id="a_empty_label",
                ),
                ToolCall(
                    "AskUserQuestion",
                    {
                        "questions": [
                            {
                                "id": "many_options",
                                "header": "E",
                                "question": "pick?",
                                "options": ["a", "b", "c", "d", "e"],
                            }
                        ]
                    },
                    id="a_many_options",
                ),
                ToolCall(
                    "AskUserQuestion",
                    {
                        "questions": [
                            {
                                "id": "dup_label",
                                "header": "F",
                                "question": "pick?",
                                "options": ["same", "same"],
                            }
                        ]
                    },
                    id="a_dup_label",
                ),
            ]
        ),
        Turn.of(text="all rejected"),
    )
    session = await probe.session(model=ASK_MODEL, tools=["AskUserQuestion"])
    await session.chat("ask nine bad payloads")

    assert _error(session, "a_none") == "At least one question is required."
    assert _error(session, "a_too_many") == "Too many questions: 5 (at most 4)."
    assert _error(session, "a_dup_id") == (
        "Duplicate question id: 'dup'. Each question must have a unique id."
    )
    assert (
        _error(session, "a_not_object") == "Question #1 is malformed: 'not-an-object'"
    )
    assert _error(session, "a_blank_question") == (
        "Question 'blank' has empty question text."
    )
    assert _error(session, "a_bad_option") == (
        "Question 'bad_option' has a malformed option: 123"
    )
    assert _error(session, "a_empty_label") == (
        "Question 'empty_label' has an option with an empty label."
    )
    assert _error(session, "a_many_options") == (
        "Question 'many_options' has 5 options; at most 4 are allowed."
    )
    assert _error(session, "a_dup_label") == (
        "Question 'dup_label' has duplicate option labels."
    )
    assert session.watch.events(type="ask") == [], "校验失败不该叫醒用户"
    session.watch.assert_never("error")


@pytest.mark.probe_env(models=[ASK_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_ask_normalizes_options_and_projects_answers(probe: Probe) -> None:
    """字符串选项 / 缺 header / 两种 multiSelect 写法；答复投影与多余的答案行。

    WHEN 一轮问两个问题（第一个用字符串选项 + 缺 header + `multi_select`，第二个用
    `multiSelect` + 对象选项），用户回写三行 ``header: answer``
    THEN 线上 ask 载荷是唯一形状（选项带空 description、header 回落到 id、
    `multiSelect` 别名同义）；工具结果是把前缀剥掉的答案正文，多出来的第三行原样
    附在末尾（不丢、不串到别的问题上）。
    """
    probe.register(
        ASK_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall(
                    "AskUserQuestion",
                    {
                        "questions": [
                            {
                                "id": "flavor",
                                "question": "Which flavor?",
                                "options": ["vanilla", "mocha"],
                                "multi_select": True,
                            },
                            {
                                "id": "size",
                                "header": "Size",
                                "question": "Which size?",
                                "multiSelect": False,
                                "options": [
                                    {"label": "XL", "description": "extra large"}
                                ],
                            },
                        ]
                    },
                    id="a_valid",
                )
            ]
        ),
        Turn.of(text="thanks"),
    )
    session = await probe.session(model=ASK_MODEL, tools=["AskUserQuestion"])

    await session.send("ask two questions")
    ask = await session.watch.expect("ask", within=15)
    assert ask.data["questions"] == [
        {
            "id": "flavor",
            "header": "flavor",
            "question": "Which flavor?",
            "multiSelect": True,
            "options": [
                {"label": "vanilla", "description": ""},
                {"label": "mocha", "description": ""},
            ],
        },
        {
            "id": "size",
            "header": "Size",
            "question": "Which size?",
            "multiSelect": False,
            "options": [{"label": "XL", "description": "extra large"}],
        },
    ], ask.data["questions"]

    # 三行答案对两个问题：多出来的第三行按最后一个问题的前缀判定，原样保留。
    await session.answer(ask, "flavor: mocha: extra\nSize: XL\nthird line")
    result = await session.watch.expect("tool_call_result", within=15)
    assert result.data["tool_success"] is True, result.data
    assert result.data["tool_result"] == ("mocha: extra\nXL\nthird line"), result.data
    finished = await session.watch.expect("turn_result", within=15)
    assert finished.data["subtype"] == "success", finished.data

    session.watch.assert_never("error")


@pytest.mark.probe_env(models=[ASK_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_ask_cancel_returns_the_tool_owned_message(probe: Probe) -> None:
    """取消哨兵：工具返回自己的取消说明，模型看到的不是内部哨兵。

    WHEN 用户在问题面板点取消（回写裸哨兵 ``__wing_ask_cancelled__``）
    THEN `tool_success=true` 且回执恰好是 ``User cancelled the questions. …``；
    AND 结算记录是 ``cancelled`` 且不带 answer（哨兵不落链）。
    """
    probe.register(
        ASK_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall(
                    "AskUserQuestion",
                    {"questions": [_valid_question("go", "Go", "proceed?")]},
                    id="a_cancel",
                )
            ]
        ),
        Turn.of(text="proceeding anyway"),
    )
    session = await probe.session(model=ASK_MODEL, tools=["AskUserQuestion"])

    await session.send("ask then cancel")
    ask = await session.watch.expect("ask", within=15)
    await session.answer(ask.data["tool_call_id"], CANCEL_TOKEN)

    result = await session.watch.expect("tool_call_result", within=15)
    assert result.data["tool_success"] is True, result.data
    assert result.data["tool_result"] == CANCEL_RESULT, result.data

    settled = session.watch.events(
        type="ask_settled", where={"tool_call_id": ask.data["tool_call_id"]}
    )
    assert len(settled) == 1, settled
    assert settled[0].data["state"] == "cancelled", settled[0].data
    assert "answer" not in settled[0].data, settled[0].data
    session.watch.assert_never("error")
