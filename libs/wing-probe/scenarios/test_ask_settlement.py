"""Ask 的结算记录（事件对：`ask` → `ask_settled`，两种类型）。

被守的语义（`agent/core.py::ask_feedback` + `context/manager.py::get_active_events`）：

- 每条 ask 轮次落**两条不同类型的记录**：`ask`（提问的事实，waiter 挂着）+ 一条
  `ask_settled`（`answered` / `cancelled` / `expired` / `interrupted`），同
  `tool_call_id`、同 `questions`，结算记录带权威 `answer`——它**自包含**，前端只凭
  这一条就能渲染问题与答案。`ask` 没有 state 字段（旧形状不变）。
- 重放规则：`ask_settled` **一律下发**；`ask` 只下发"仍挂着"的（`pending_ask_ids`）。
  于是答复之后的中途订阅者看到的是「结算记录」，不是一条活的 `ask`。

断言面：live 事件对（顺序 / 类型 / 状态 / 答案原文）、`sync_session` 的重放投影、
落盘链（成对记录、结算记录的 `questions` 副本）、工具结果不被扰动。
"""

from __future__ import annotations

import pytest

from wing_probe import Driver, Probe, Session, ToolCall, Turn, read_only_connect
from wing_probe.watch import Event

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
ASK_MODEL = "probe/ask-settlement"
CANCEL_MODEL = "probe/ask-settlement-cancel"
INTERRUPT_MODEL = "probe/ask-settlement-interrupt"
WAKE_ASK_MODEL = "probe/ask-settlement-wake"

#: 前端在确认页点 Cancel 时回写的哨兵（提问协议的一部分，不是展示文案）。
CANCEL_TOKEN = "__wing_ask_cancelled__"

#: 用户取消后 AskUserQuestion 返回给模型的说明（工具结果，一个字都不许变）。
CANCEL_RESULT = "User cancelled the questions. Proceed with your best judgment."

#: 剧本里工具调用的入参形状（工具会把它归一化成线上的唯一形状）。
ASK_ARGS = [
    {
        "id": "flavor",
        "header": "Flavor",
        "question": "Which flavor?",
        "options": [{"label": "vanilla"}, {"label": "mocha"}],
    }
]

#: 事件载荷（`AskQuestion.model_dump(by_alias=True)`：`multiSelect` / `description`
#: 由 `ask_user._normalize_question` 补齐，两张记录都带完整形状）。
ASK_QUESTIONS = [
    {
        "id": "flavor",
        "header": "Flavor",
        "question": "Which flavor?",
        "multiSelect": False,
        "options": [
            {"label": "vanilla", "description": ""},
            {"label": "mocha", "description": ""},
        ],
    }
]


def _ask_turn() -> Turn:
    return Turn.of(
        tool_calls=[ToolCall("AskUserQuestion", {"questions": ASK_ARGS}, id="call_ask")]
    )


async def _snapshot(probe: Probe, session_id: str) -> dict:
    """新 client 订阅得到的 `sync_session`（中途订阅者的权威视图）。"""
    other = await Driver.connect(probe.env)
    try:
        joined = await other.attach(session_id)
        return (await joined.watch.expect("sync_session", within=5)).data
    finally:
        await other.close()


def _ask_events(snapshot: dict) -> list[dict]:
    """投影里的 ask 事件对（两类都算），按链序。"""
    return [
        event
        for event in snapshot["events"]
        if event.get("type") in ("ask", "ask_settled")
    ]


def _chain_asks(probe: Probe, session: Session) -> list[dict]:
    return [
        event
        for event in probe.history(session).events()
        if event["type"] in ("ask", "ask_settled")
    ]


@pytest.mark.probe_env(models=[ASK_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_answered_ask_leaves_a_self_contained_settlement(probe: Probe) -> None:
    """答完之后：链上只剩结算记录（含答案原文 + questions），没有活的 pending。

    WHEN 一轮 ask 被用户以 ``Flavor: mocha`` 答掉
    THEN live 是成对的两条 ask 事件（pending → answered）；
    AND 答复之后新订阅者的 ``sync_session.events`` 里只有 answered 那一条
        （pending 记录被 waiter 过滤掉——它已经不再挂着）；
    AND 结算记录自带 ``questions``，前端不必回查 pending 记录；
    AND 工具结果（模型看到的答复）仍是剥掉 `header: ` 前缀的原文。
    """
    probe.register(ASK_MODEL, _ask_turn(), Turn.of(text="thanks for answering"))
    session = await probe.session(model=ASK_MODEL)

    await session.send("pick something")
    ask = await session.watch.expect("ask", within=15)
    assert ask.data["type"] == "ask"
    assert ask.data["tool_call_id"] == "call_ask"
    assert ask.data["questions"] == ASK_QUESTIONS
    assert set(ask.data) == {
        "type",
        "tool_call_id",
        "questions",
        "created_at",
        "request_id",
        "session_id",
        "uuid",
        "cursor",
    }, "提问记录只有地址 + 问题（结算长在另一个类型上）"

    # 挂起态：中途订阅者看到那一条 ask（可答的活卡）。
    waiting = await _snapshot(probe, session.session_id)
    assert waiting["status"] == "waiting", waiting
    assert [(e["type"], e["tool_call_id"]) for e in _ask_events(waiting)] == [
        ("ask", "call_ask")
    ], waiting["events"]

    await session.send(
        "Flavor: mocha",
        tool_call_id=ask.data["tool_call_id"],
        origin_session_id="caller",
    )
    settled: Event = await session.watch.expect("ask_settled", within=15)
    assert settled.data["tool_call_id"] == "call_ask"
    assert settled.data["answer"] == "Flavor: mocha", settled.data
    assert settled.data["questions"] == ASK_QUESTIONS, "结算记录自包含"

    usage = await probe.driver_required.http.request("GET", "/api/usage")
    assert usage["totals"]["user_messages"] == 1
    conn = read_only_connect(probe.env.wing_home / "core" / "wing.db")
    try:
        rows = conn.execute(
            "SELECT origin_session_id, sender_kind, tool_call_id "
            "FROM audit_user_message WHERE session_id = ? ORDER BY id",
            (session.session_id,),
        ).fetchall()
    finally:
        conn.close()
    assert [tuple(row) for row in rows] == [
        (None, "user", None),
        ("caller", "agent", "call_ask"),
    ]
    assert len(session.watch.events("user_message_accepted")) == 1
    assert [
        m["content"] for m in probe.history(session).messages() if m["role"] == "user"
    ] == ["pick something"]

    result = await session.watch.expect("tool_call_result", within=15)
    assert result.data["tool_result"] == "mocha", result.data
    assert (await session.watch.expect("turn_result", within=15)).data[
        "result"
    ] == "thanks for answering"

    # 答复之后：只有结算记录，没有活的 ask。
    idle = await _snapshot(probe, session.session_id)
    assert idle["status"] == "idle", idle
    assert [
        (e["type"], e["tool_call_id"], e["state"], e["answer"])
        for e in _ask_events(idle)
    ] == [("ask_settled", "call_ask", "answered", "Flavor: mocha")], idle["events"]

    # 落盘：ask + ask_settled 成对，都不含 null 键。
    chain = _chain_asks(probe, session)
    assert [(e["type"], e["tool_call_id"]) for e in chain] == [
        ("ask", "call_ask"),
        ("ask_settled", "call_ask"),
    ], chain
    assert chain[1]["state"] == "answered", chain[1]
    assert chain[1]["answer"] == "Flavor: mocha", chain[1]
    assert chain[1]["questions"] == ASK_QUESTIONS, chain[1]
    assert "state" not in chain[0] and "answer" not in chain[0], chain[0]
    probe.history(session).assert_chain_invariants()


@pytest.mark.probe_env(models=[CANCEL_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_cancelled_ask_settles_without_the_sentinel(probe: Probe) -> None:
    """用户点取消：结算为 ``cancelled``，哨兵不外泄进链。

    WHEN 用户在确认页点 Cancel（回写 ``__wing_ask_cancelled__`` 哨兵）
    THEN 结算记录 ``state == "cancelled"`` 且**没有** answer 键
        （哨兵是协议内部值，不是答案）；
    AND 模型看到的是工具自己翻译的取消说明（一个字都不变）；
    AND 之后的中途订阅者只看得到这条结算记录。
    """
    probe.register(CANCEL_MODEL, _ask_turn(), Turn.of(text="proceeding"))
    session = await probe.session(model=CANCEL_MODEL)

    await session.send("pick something")
    ask = await session.watch.expect("ask", within=15)
    # 取消是**裸哨兵**（与 TUI 确认页 / ACP 的 decline 同一条回写）：不带
    # `header: ` 前缀——后端据此判「用户取消」而不是「答了某个选项」。
    await session.answer(ask.data["tool_call_id"], CANCEL_TOKEN)

    settled = await session.watch.expect("ask_settled", within=15)
    assert settled.data["state"] == "cancelled"
    assert settled.data["tool_call_id"] == "call_ask"
    assert "answer" not in settled.data, "取消哨兵不外泄"
    assert settled.data["questions"] == ASK_QUESTIONS

    result = await session.watch.expect("tool_call_result", within=15)
    assert result.data["tool_result"] == CANCEL_RESULT, result.data
    assert result.data["tool_success"] is True, result.data
    assert (await session.watch.expect("turn_result", within=15)).data[
        "result"
    ] == "proceeding"

    idle = await _snapshot(probe, session.session_id)
    assert [(e["type"], e["state"]) for e in _ask_events(idle)] == [
        ("ask_settled", "cancelled")
    ], idle["events"]

    chain = _chain_asks(probe, session)
    assert [(e["type"], e.get("state"), "answer" in e) for e in chain] == [
        ("ask", None, False),
        ("ask_settled", "cancelled", False),
    ], chain
    probe.history(session).assert_chain_invariants()


@pytest.mark.probe_env(models=[WAKE_ASK_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_wake_ask_cancel_leaves_title_for_first_ordinary_input(
    probe: Probe,
) -> None:
    probe.register(
        WAKE_ASK_MODEL, _ask_turn(), Turn.of(text="proceeding"), Turn.of(text="done")
    )
    session = await probe.session(model=WAKE_ASK_MODEL)
    http = probe.driver_required.http
    await http.create_wake(
        kind="timer", target_session_id=session.session_id, spec="in:1s", prompt="ask"
    )
    ask = await session.watch.expect("ask", within=20)
    assert (await session.info())["session_name"] is None

    await session.answer(ask.data["tool_call_id"], CANCEL_TOKEN)
    settled = await session.watch.expect("ask_settled")
    assert settled.data["state"] == "cancelled"
    assert "answer" not in settled.data
    await session.watch.expect("turn_result")
    assert (await session.info())["session_name"] is None

    report = await http.request(
        "GET", "/api/usage", params={"since": "all", "session_id": session.session_id}
    )
    totals = report["totals"]
    assert (totals["sessions"], totals["user_messages"], totals["human_messages"]) == (
        1,
        1,
        0,
    )

    user_words = "first ordinary input"
    await session.chat(user_words)
    assert (await session.info())["session_name"] == user_words
    listing = await http.request("GET", "/api/session/list")
    assert {row["id"]: row["name"] for row in listing["sessions"]}[
        session.session_id
    ] == user_words


@pytest.mark.probe_env(models=[INTERRUPT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_interrupted_ask_settles_as_interrupted(probe: Probe) -> None:
    """轮次被打断：挂着的 ask 结算为 ``interrupted``（真的落盘）。

    WHEN ask 仍挂着时打断会话
    THEN 链上留下 ``state == "interrupted"`` 的结算记录（问题原文仍在），
        没有 answer；
    AND 打断之后的中途订阅者看到该结算记录，而不是一条活的 pending
        ——重放不会渲染出"回答了进虚空"的卡。
    """
    probe.register(INTERRUPT_MODEL, _ask_turn(), Turn.of(text="never asked"))
    session = await probe.session(model=INTERRUPT_MODEL)

    await session.send("pick something")
    ask = await session.watch.expect("ask", within=15)
    assert (await session.interrupt())["ok"] is True

    # 结算先于 `interrupted` 事件到达（ask 的收口在工具收尸里完成，打断事件由
    # runtime 在收口之后发）。
    settled = await session.watch.expect("ask_settled", within=15)
    assert settled.data["state"] == "interrupted"
    assert settled.data["tool_call_id"] == ask.data["tool_call_id"]
    assert settled.data["questions"] == ASK_QUESTIONS
    assert "answer" not in settled.data
    await session.watch.expect("interrupted", within=15)

    idle = await _snapshot(probe, session.session_id)
    assert idle["status"] == "idle", idle
    assert [(e["type"], e["state"]) for e in _ask_events(idle)] == [
        ("ask_settled", "interrupted")
    ], idle["events"]

    chain = _chain_asks(probe, session)
    assert [(e["type"], e["tool_call_id"]) for e in chain] == [
        ("ask", "call_ask"),
        ("ask_settled", "call_ask"),
    ], chain
    probe.history(session).assert_chain_invariants()
