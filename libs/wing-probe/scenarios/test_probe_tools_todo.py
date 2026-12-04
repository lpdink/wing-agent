"""TodoWrite 工具场景：归一化 / 单一 in_progress / 反馈文案 / 批量完成的提醒。

被守的语义（`tools/builtin/todo.py`，模型可见输出即契约）：

- **归一化**：`content` / `activeForm` 两端去空白；缺 `activeForm` 时回落 `content`；
  缺 `content` 或 `status` 不在三态里的条目被**跳过并告警**（不是整批失败）；
- **单一 in_progress**：多个 in_progress 时只保留最后一个，其余降级为 pending 并告警；
- **反馈文案**分四支：全部完成（要求总结）/ 有 in_progress（点名 activeForm）/ 只有
  pending（点名下一个任务）/ 兜底；
- **批量完成提醒**：相对上一次列表有 ≥3 项从 pending/in_progress 变成 completed 时，
  追加「一次性关掉太多任务」的 NOTE；重复提交同一份全完成列表**不再**追加；
- **整批无效** → `ToolError`（`tool_success=false`，错误文案列出逐条告警）；
- **会话隔离**：todo 状态按 session 存，跨会话不串（新会话没有旧列表可比）。

断言面：事件时间线（`tool_call_result` 的模型可见回执 + success 标记）、落盘链
（每个 tool 调用都有配对消息，内置不变量会兜住）。
"""

from __future__ import annotations

import pytest

from wing_probe import Probe, Session, ToolCall, Turn
from wing_probe.watch import Event

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
TODO_MODEL = "probe/todo-write"

#: 反馈文案的四个分支（模型可见输出，逐字断言）。
ALL_DONE = "All todos completed."
NEXT_TASK = "Todo updated. Next task: {content}. Start it when you're ready."
IN_PROGRESS = "Todo updated. Currently {active_form}. Stay focused on this task."
NO_ITEMS = "No valid todo items provided."

BATCH_NOTE = "NOTE: You just marked 3 tasks as completed at once."
DOWNGRADE_NOTE = "Multiple in_progress tasks detected."


def _result(session: Session, call_id: str) -> Event:
    """按 call_id 取那次调用的工具结果事件（并发调用时顺序不定）。"""
    matches = [
        event
        for event in session.watch.events(type="tool_call_result")
        if event.data["tool_call_id"] == call_id
    ]
    assert len(matches) == 1, [event.data for event in matches]
    return matches[0]


@pytest.mark.probe_env(models=[TODO_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_todo_normalization_feedback_and_batch_note(probe: Probe) -> None:
    """六组 TodoWrite：归一化告警、in_progress 降级、批量完成提醒与整批无效的报错。

    WHEN 同一会话依次提交（1）含无效条目的混合列表（2）两个 in_progress
    （3）全完成（4）再次提交同一份全完成列表（5）全是无效条目
    THEN 回执逐支对上文案：告警逐条列出、in_progress 只留最后一个、第一次全完成带
    NOTE、第二次不再带、整批无效是 ToolError 且文案带 Issues 明细。
    """
    probe.register(
        TODO_MODEL,
        # (1) 归一化 + 逐条告警（含 content 为空 / status 非法 / content 为 null）
        Turn.of(
            tool_calls=[
                ToolCall(
                    "TodoWrite",
                    {
                        "todos": [
                            {"content": "  Write the tests  ", "status": "pending"},
                            {
                                "content": "Run tests",
                                "status": "in_progress",
                                "activeForm": "  Running tests  ",
                            },
                            {"content": "   ", "status": "pending"},
                            {"content": "Done thing", "status": "done"},
                            {"content": None, "status": "pending"},
                        ]
                    },
                    id="call_mixed",
                )
            ]
        ),
        Turn.of(text="noted"),
        # (2) 两个 in_progress → 保留最后一个
        Turn.of(
            tool_calls=[
                ToolCall(
                    "TodoWrite",
                    {
                        "todos": [
                            {"content": "first task", "status": "in_progress"},
                            {
                                "content": "second task",
                                "status": "in_progress",
                                "activeForm": "Seconding",
                            },
                            {"content": "third task", "status": "pending"},
                        ]
                    },
                    id="call_two_running",
                )
            ]
        ),
        Turn.of(text="noted"),
        # (3) 三项全部 completed（相对上一步全是「状态变化」→ 批量提醒）
        Turn.of(
            tool_calls=[
                ToolCall(
                    "TodoWrite",
                    {
                        "todos": [
                            {"content": "first task", "status": "completed"},
                            {"content": "second task", "status": "completed"},
                            {"content": "third task", "status": "completed"},
                        ]
                    },
                    id="call_all_done",
                )
            ]
        ),
        Turn.of(text="noted"),
        # (4) 重复同一份全完成列表 → 没有状态变化，不再提醒
        Turn.of(
            tool_calls=[
                ToolCall(
                    "TodoWrite",
                    {
                        "todos": [
                            {"content": "first task", "status": "completed"},
                            {"content": "second task", "status": "completed"},
                            {"content": "third task", "status": "completed"},
                        ]
                    },
                    id="call_repeat_done",
                )
            ]
        ),
        Turn.of(text="noted"),
        # (5) 空列表与全是无效条目：两轮失败（互不影响，同轮并发）
        Turn.of(
            tool_calls=[
                ToolCall("TodoWrite", {"todos": []}, id="call_empty"),
                ToolCall(
                    "TodoWrite",
                    {"todos": [{"content": "", "status": "pending"}]},
                    id="call_invalid",
                ),
            ]
        ),
        Turn.of(text="noted"),
        # (6) 只有 pending → 点名下一个任务
        Turn.of(
            tool_calls=[
                ToolCall(
                    "TodoWrite",
                    {
                        "todos": [
                            {"content": "ship it", "status": "pending"},
                            {"content": "tell the user", "status": "pending"},
                        ]
                    },
                    id="call_pending",
                )
            ]
        ),
        Turn.of(text="noted"),
    )

    session = await probe.session(model=TODO_MODEL)

    # ── (1) 归一化 + 告警 ──
    await session.chat("track the work")
    mixed = _result(session, "call_mixed")
    assert mixed.data["tool_success"] is True, mixed.data
    text = mixed.data["tool_result"]
    assert text.startswith(IN_PROGRESS.format(active_form="Running tests")), (
        text
    )  # activeForm 去空白，且以 in_progress 分支作答
    assert "Item 2: missing or empty 'content', skipped." in text, text
    assert (
        "Item 3 ('Done thing'): invalid status 'done', "
        "must be one of ('pending', 'in_progress', 'completed'), skipped."
    ) in text, text
    assert "Item 4: missing or empty 'content', skipped." in text, text

    # ── (2) 多个 in_progress → 只留最后一个 ──
    await session.chat("start two tasks")
    downgraded = _result(session, "call_two_running")
    assert downgraded.data["tool_success"] is True, downgraded.data
    text = downgraded.data["tool_result"]
    assert text.startswith(IN_PROGRESS.format(active_form="Seconding")), text
    assert DOWNGRADE_NOTE in text, text
    assert "Downgraded to pending: ['first task']." in text, text

    # ── (3) 三项一次关掉 → 批量提醒 ──
    await session.chat("finish everything")
    all_done = _result(session, "call_all_done")
    assert all_done.data["tool_success"] is True, all_done.data
    text = all_done.data["tool_result"]
    assert text.startswith(ALL_DONE), text
    assert BATCH_NOTE in text, text

    # ── (4) 重复提交 → 没有状态变化，同样全完成但不再提醒 ──
    await session.chat("same list again")
    repeated = _result(session, "call_repeat_done")
    assert repeated.data["tool_success"] is True, repeated.data
    text = repeated.data["tool_result"]
    assert text.startswith(ALL_DONE), text
    assert BATCH_NOTE not in text, text
    assert "NOTE" not in text, text

    # ── (5) 整批无效 → 两个 ToolError（一个带 Issues 明细，一个不带）──
    await session.chat("submit junk")
    empty = _result(session, "call_empty")
    assert empty.data["tool_success"] is False, empty.data
    assert empty.data["tool_result"] == NO_ITEMS, empty.data["tool_result"]

    invalid = _result(session, "call_invalid")
    assert invalid.data["tool_success"] is False, invalid.data
    assert invalid.data["tool_result"] == (
        NO_ITEMS + " Issues: Item 0: missing or empty 'content', skipped."
    ), invalid.data["tool_result"]

    # ── (6) 只有 pending → 点名下一个任务 ──
    await session.chat("queue the next steps")
    pending = _result(session, "call_pending")
    assert pending.data["tool_success"] is True, pending.data
    assert pending.data["tool_result"] == NEXT_TASK.format(content="ship it"), (
        pending.data["tool_result"]
    )

    # 每轮都正常收尾：工具失败不会把轮次打成错误。
    session.watch.assert_never("error")


@pytest.mark.probe_env(models=[TODO_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_todo_store_is_per_session(probe: Probe) -> None:
    """todo 列表按 session 存：另一个会话的旧状态不得参与批量完成的判定。

    WHEN 会话 A 先排三项 pending、把三项都标 completed（触发批量提醒），再把同一份
    清单排回 pending（**A 的列表因此非空**）；随后会话 B 第一次就提交三项 completed
    THEN A 的 completed 回执带 NOTE（同一会话里的状态变化确实会触发提醒），而 B 的回执
    是干净的全完成文案——若列表跨会话共享，A 留下的 pending 状态会让 B 也数到 3 次变化。
    """
    done_list = [
        {"content": "alpha", "status": "completed"},
        {"content": "beta", "status": "completed"},
        {"content": "gamma", "status": "completed"},
    ]
    pending_list = [dict(item, status="pending") for item in done_list]
    probe.register(
        TODO_MODEL,
        Turn.of(
            tool_calls=[ToolCall("TodoWrite", {"todos": pending_list}, id="a_queue")]
        ),
        Turn.of(text="a queued"),
        Turn.of(tool_calls=[ToolCall("TodoWrite", {"todos": done_list}, id="a_done")]),
        Turn.of(text="a done"),
        Turn.of(
            tool_calls=[ToolCall("TodoWrite", {"todos": pending_list}, id="a_requeue")]
        ),
        Turn.of(text="a requeued"),
        Turn.of(tool_calls=[ToolCall("TodoWrite", {"todos": done_list}, id="b_done")]),
        Turn.of(text="b done"),
    )

    first = await probe.session(model=TODO_MODEL)
    await first.chat("queue three tasks")
    await first.chat("finish all three")
    a_result = _result(first, "a_done")
    assert a_result.data["tool_success"] is True, a_result.data
    assert BATCH_NOTE in a_result.data["tool_result"], a_result.data["tool_result"]
    await first.chat("queue them again")

    second = await probe.session(model=TODO_MODEL)
    await second.chat("finish all three too")
    b_result = _result(second, "b_done")
    assert b_result.data["tool_success"] is True, b_result.data
    assert b_result.data["tool_result"].startswith(ALL_DONE), b_result.data
    assert "NOTE" not in b_result.data["tool_result"], b_result.data["tool_result"]
