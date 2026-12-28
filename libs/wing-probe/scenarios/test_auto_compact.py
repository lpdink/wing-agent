"""自动（early）压缩 + pending compact 跨重启恢复红线场景。

压缩过程的关键约束

- **双阈值**：`compact_window = context_window_tokens - keep_recent_tokens`
  （early trigger）与 `context_window_tokens`（apply）。请求组装时先看 pending：
  够 apply 就换入（压缩节点 + 重链接 tail），否则看后台 task，再不济才触发新的
  early compact；
- **early compact 是后台 task**：结果先落 **aux kv 通道**
  （`<session_dir>/pending_compact.json`，key = `pending_compact`），**下一轮请求**
  才换入消息链——"已生成未生效"的状态只在盘上，不在链上；
- **压缩区 = 触发那次测量覆盖的前缀**：切点停在携带那条 `prompt_tokens` 的 assistant
  之前（它的度量不含自己的产出、其后的工具结果与本轮输入），`start_uuid` / `end_uuid`
  是这段区间的两端；换入时保留区就是"测量之后新增的那段"（≈ `keep_recent`）。apply 时
  按 uuid 在当前链上自校验（找不到就丢弃）；
- **跨进程重启恢复**：pending 在盘上（aux），新进程恢复会话时读回（进程重启时
  内存里的 task / result 全没了）——下一轮请求照样 apply。
- **relink 只换链坐标**：apply 重链接保留区（tail）时整条复制消息——上下文事实
  与 provider 审计字段（`stop_reason` / `usage`）、媒体引用都随行（手抄字段清单
  会随 schema 漂移，静默丢字段）。保留区里那份 `usage` 是**审计事实**（那一轮
  服务端回了什么），不是当前窗口的大小——压缩节点上的 `usage_boundary_uuid`
  才是 token 口径的锚点（见 `scenarios/test_auto_compact.py::
  test_applied_compact_does_not_trust_pre_compact_tokens`）。

确定性来源（不是等待运气）：`@pytest.mark.probe_env` 把上下文窗口压到千级，
剧本用 `usage.prompt_tokens` 精确驱动阈值；"待生效状态已落盘"用**轮询到 aux
出现**判定（后台 task 的完成时刻不可预测），之后的一切都是确定性的。
"""

from __future__ import annotations

import asyncio
import json

import pytest
import yaml

from _log_helpers import wait_for_log
from _compact_metrics import (
    assert_compaction_delta,
    compaction_metrics,
    register_compaction_script,
)

from wing_probe import (
    PENDING_KEY,
    compact_node_text,
    Driver,
    LoggedRequest,
    Probe,
    Session,
    ScriptedHTTPError,
    ToolCall,
    Turn,
    Usage,
    assert_compact_transition,
    message_semantics,
    wait_pending,
)
from wing_probe.history.view import HistoryView

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
EARLY_MODEL = "probe/auto-compact-early"
RESTART_MODEL = "probe/auto-compact-restart"
STEER_MODEL = "probe/auto-compact-steer"

#: 上下文窗口旋钮（模型声明）：compact_window = 1000 - 400 = 600 tokens。
#: 首轮无服务端 usage 时走本地估算（system + 一条 user ≈ 46 tokens）→ 不触发。
CONTEXT_WINDOW = 1000
KEEP_RECENT = 400
COMPACT_WINDOW = CONTEXT_WINDOW - KEEP_RECENT

#: 每一轮服务端回报的 prompt_tokens（**必须增长**）：压缩的两个阈值与 apply 都锚在它上面。300 → 900 → 1200 →
#: 1500：第 3 轮组装时 total=900 跨过 early（600），第 4 轮组装时 total=1200 跨过 apply（1000）。
SERVER_TOKENS = (300, 900, 1200, 1500)

#: 压缩产物（假 Provider 的压缩调用返回带 ``<summary>`` 的文本）。
SUMMARY_TEXT = "Task: answer the user. State: two turns done. Next: continue."
COMPACT_CONTENT = compact_node_text(SUMMARY_TEXT, last_user="beta")
"""换入后的节点正文：区间 = 触发那次测量覆盖的前缀（"alpha" → "beta"），last-user 槽
取区间里最后一条用户原话（"beta"）。"reply two" 的 prompt_tokens 是触发用的那个数，
它的正文因此原样留在链上；"gamma" 是本轮输入，同样留下。"""

#: 主调用与后台压缩**共用**的回复文本：压缩请求与主调用是并发发出的两条
#: 请求（谁先到假 Provider 由事件循环调度决定），两轮的剧本因此写成同文本，
#: 让结论与到达顺序无关——这不是"断言宽松"，是消除一个与红线无关的竞态。
SUMMARY_LOOKING_TEXT = f"<summary>{SUMMARY_TEXT}</summary>"

#: 压缩 prompt 的固定锚点。
FORMAT_ANCHOR = "Wrap your summary in <summary></summary> tags."

#: 手动压缩才有的侧重指令块锚点（后台路径必须没有它）。
INSTRUCTION_ANCHOR = "Additional instruction from the user"


def _usage(index: int) -> Usage:
    """第 ``index`` 轮的服务端口径（剧本与断言共用同一份数字）。"""
    return Usage(prompt_tokens=SERVER_TOKENS[index])


def _script() -> tuple[Turn, ...]:
    """剧本：三轮真实对话 + 压缩/主调用共用文本 + 换入之后的一轮。

    请求序（含并发）：``alpha`` → ``beta`` → ``gamma``（组装时触发 early compact，
    压缩请求与它并发）→ ``delta``（组装时换入）。第 3、4 个 Turn 供"压缩请求"与
    "gamma 轮"共用（同文本、同 usage）——谁先到假 Provider 由事件循环调度决定，
    结论因此与到达顺序无关。
    """
    return (
        Turn.of(text="reply one", usage=_usage(0)),
        Turn.of(text="reply two", usage=_usage(1)),
        Turn.of(text=SUMMARY_LOOKING_TEXT, usage=_usage(2)),
        Turn.of(text=SUMMARY_LOOKING_TEXT, usage=_usage(2)),
        Turn.of(text="post compact reply", usage=_usage(3)),
    )


def _streamed(probe: Probe, model: str) -> list[LoggedRequest]:
    """某 model 的**主调用**留档（非流式的只有后台 / 手动压缩）。"""
    return [request for request in probe.requests_for(model) if request.stream]


def _compact_calls(probe: Probe, model: str) -> list[LoggedRequest]:
    """某 model 的非流式留档（压缩调用）。"""
    return [request for request in probe.requests_for(model) if not request.stream]


def _assert_early_compact_shape(probe: Probe, model: str, pending: dict) -> None:
    """后台压缩请求的形状 + 待生效状态的形状（不依赖主调用的到达顺序）。"""
    calls = _compact_calls(probe, model)
    assert len(calls) == 1, probe.requests.summary()
    body = json.dumps(calls[0].body, ensure_ascii=False)
    assert FORMAT_ANCHOR in body, body[:400]
    assert INSTRUCTION_ANCHOR not in body, body[:400]

    assert pending["compact_content"] == COMPACT_CONTENT, pending
    assert isinstance(pending["start_uuid"], str) and pending["start_uuid"], pending
    assert isinstance(pending["end_uuid"], str) and pending["end_uuid"], pending


def _assert_applied(
    probe: Probe,
    session: Session,
    before: HistoryView,
    *,
    model: str,
) -> None:
    """apply 之后的三个面：请求体 / 落盘链 / aux 清空。"""
    after = probe.history(session)
    material = assert_compact_transition(before, after, allow_trailing=True)

    # 落盘链：压缩节点（unzip 指向被压缩区末端）+ 重链接 tail（uuid 全新）。
    assert material["compact_uuid"] is not None
    compact_node = after.by_uuid[material["compact_uuid"]]
    assert compact_node["sender"] == "compaction"
    assert compact_node["content"] == COMPACT_CONTENT, compact_node
    assert compact_node["unzip_last_uuid"] == material["unzip_last_uuid"]
    assert material["compressed_messages"] == 3, material

    # 下一轮请求：前缀 = system + 压缩节点，被压缩区间逐字消失。
    context = _streamed(probe, model)[-1].context()
    assert context.all_messages[0].role == "system", context.describe()
    assert context.system == probe.env.system_prompt, context.describe()
    assert context.messages[0].content == COMPACT_CONTENT, context.describe()
    assert context.messages[0].role == "user", context.describe()
    body = json.dumps(context.body, ensure_ascii=False)
    assert "reply one" not in body, context.describe()
    # 触发那次测量停在 "beta"（"reply two" 的 prompt_tokens 只度量它之前）：它的正文
    # 原样留在链上，不进摘要。
    assert "reply two" in body, context.describe()
    # 区间里最后一条用户原话以 last-user 槽留在节点正文里（模板要保住的事实），但它
    # 作为**独立消息**已经不在了：请求的第一条对话消息就是压缩节点。触发之后的消息
    # （"gamma" / "delta"）是保留区，一个字都不进摘要节点。
    assert (
        "<last-user-message>\nbeta\n</last-user-message>" in context.messages[0].content
    ), context.describe()
    assert "gamma" not in context.messages[0].content, context.describe()
    # 保留区从那条 assistant 开始（触发用的就是它的 prompt_tokens）。
    assert [message.role for message in context.messages[:2]] == ["user", "assistant"]

    # 待生效状态已消费：aux 清空（下一轮不会再 apply 一次）。
    assert probe.history(session).aux(PENDING_KEY) is None
    after.assert_chain_invariants()
    after.assert_tool_pairing()


@pytest.mark.probe_env(
    models=[EARLY_MODEL],
    context_window_tokens=CONTEXT_WINDOW,
    keep_recent_tokens=KEEP_RECENT,
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_early_compact_persists_then_applies(probe: Probe) -> None:
    """early trigger → pending 落盘（链未变）→ 下一轮 apply（红线）。

    WHEN 上下文跨过 ``compact_window``（服务端 usage 1100 ≥ 600）
    THEN 后台压缩产出 pending（aux 落盘、**活跃链不变**：还没生效）、无
    ``compact_done``（不是手动路径）；下一轮请求把 pending 换入——请求前缀变成
    ``system + 压缩节点``，被压缩区间（首轮 user / assistant）逐字消失，
    落盘链是「压缩节点 + 重链接 tail」，aux 被清空。
    """
    probe.register(EARLY_MODEL, *_script())
    session = await probe.session(model=EARLY_MODEL)

    # 阈值前提：第 3 轮组装时的口径（900）跨过 early（600 = 1000 − 400），第 4 轮
    # 组装时的口径（1200）跨过 apply（1000）——这是本场景能触发后台压缩、并在下一
    # 轮换入的全部算术（首轮没有服务端 usage，走本地估算 ≈46，远低于 early）。
    assert SERVER_TOKENS[1] >= COMPACT_WINDOW, SERVER_TOKENS
    assert SERVER_TOKENS[2] >= CONTEXT_WINDOW, SERVER_TOKENS

    # 首轮：无服务端 usage，本地估算远低于阈值——不触发任何压缩。
    await session.chat("alpha")
    assert len(probe.requests_for(EARLY_MODEL)) == 1, probe.requests.summary()
    snapshot = probe.history(session)
    alpha_uuid, reply_one_uuid = [message["uuid"] for message in snapshot.messages()]

    # 第二轮：口径 300，仍在两个阈值之下——不触发。
    await session.chat("beta")

    # 第三轮：口径 900 跨过 early 阈值 → 后台压缩（主调用照常跑完）。
    await session.chat("gamma")
    pending = await wait_pending(probe, session)
    beta_uuid, reply_two_uuid = [
        message["uuid"] for message in probe.history(session).messages()[2:4]
    ]
    _assert_early_compact_shape(probe, EARLY_MODEL, pending)

    # pending 的区间 = 触发那次测量覆盖的前缀：从链首到 "beta"（"reply two" 的
    # prompt_tokens 只度量它之前；"gamma" 是本轮输入）——尚未生效。
    assert pending["start_uuid"] == alpha_uuid, pending
    assert pending["end_uuid"] == beta_uuid, pending
    unapplied = probe.history(session)
    assert [message["content"] for message in unapplied.messages()] == [
        "alpha",
        "reply one",
        "beta",
        "reply two",
        "gamma",
        SUMMARY_LOOKING_TEXT,
    ], unapplied.describe()
    session.watch.assert_never("compact_done")
    assert probe.last_http_call(path="/api/session/compact") is None

    # 第四轮：pending 换入 → 请求前缀与落盘链同步改变。
    before_apply = probe.history(session)
    result = await session.chat("delta")
    assert result.data["result"] == "post compact reply", result.data
    _assert_applied(probe, session, before_apply, model=EARLY_MODEL)

    # 压缩区末端（被压缩区）仍在记录里（compact 是 append-only），只是不在链上。
    final = probe.history(session)
    assert final.by_uuid[reply_one_uuid]["content"] == "reply one", final.describe()
    assert final.by_uuid[reply_two_uuid]["content"] == "reply two", final.describe()
    assert [message["content"] for message in final.messages()] == [
        COMPACT_CONTENT,
        "reply two",
        "gamma",
        SUMMARY_LOOKING_TEXT,
        "delta",
        "post compact reply",
    ], final.describe()

    commit = session.watch.events("user_message_committed", where={"content": "delta"})[
        0
    ]
    uuid = commit.data["message_uuid"]
    sync = session.watch.events("session_history_refreshed")[-1]
    assert commit.index < sync.index
    assert len(session.watch.events("sync_session")) == 1
    assert [m["uuid"] for m in sync.data["messages"] if m["content"] == "delta"] == [
        uuid
    ]
    assert [m["uuid"] for m in final.messages() if m["content"] == "delta"] == [uuid]


def _compact_question() -> ToolCall:
    return ToolCall(
        "AskUserQuestion",
        {
            "questions": [
                {
                    "id": "choice",
                    "header": "Choice",
                    "question": "Continue?",
                    "options": [{"label": "yes"}, {"label": "no"}],
                }
            ]
        },
        id="call_compact_steer",
    )


def _until_question(ask: ToolCall) -> tuple[Turn, ...]:
    # The pending summary stays below the apply threshold until the model asks for the tool.
    return (
        Turn.of(text="reply one", usage=_usage(0)),
        Turn.of(text="reply two", usage=_usage(1)),
        Turn.of(text=SUMMARY_LOOKING_TEXT, usage=_usage(1)),
        Turn.of(text=SUMMARY_LOOKING_TEXT, usage=_usage(1)),
        Turn.of(tool_calls=[ask], usage=_usage(2)),
    )


@pytest.mark.probe_env(
    models=[EARLY_MODEL],
    context_window_tokens=CONTEXT_WINDOW,
    keep_recent_tokens=KEEP_RECENT,
)
@pytest.mark.asyncio
async def test_refresh_leaves_old_subscriber_pending_input_addressable(
    probe: Probe,
) -> None:
    # Keep input queued across the tool boundary. The tool response crosses the apply threshold.
    config = yaml.safe_load(probe.env.config_path.read_text(encoding="utf-8"))
    config["steer"] = False
    probe.env.config_path.write_text(yaml.safe_dump(config), encoding="utf-8")
    assert (await probe.driver_required.http.reload())["ok"]
    ask = _compact_question()
    probe.register(
        EARLY_MODEL,
        *_until_question(ask),
        Turn.of(text="post compact reply", usage=_usage(0)),
        Turn.of(text="reply to queued input"),
    )
    session = await probe.session(model=EARLY_MODEL)
    await session.chat("alpha")
    await session.chat("beta")
    await session.chat("gamma")
    await wait_pending(probe, session)

    old_driver = await Driver.connect(probe.env)
    try:
        old_view = await old_driver.attach(session.session_id)
        await old_view.watch.expect("sync_session")
        await session.send("delta")
        question = await session.watch.expect("ask")
        queued_id = await old_view.send("still queued")
        await old_view.watch.expect(
            "user_message_queued", where={"origin_request_id": queued_id}
        )
        old_view.watch.assert_never("session_history_refreshed")
        await session.answer(question, "Choice: yes")

        refresh = await old_view.watch.expect("session_history_refreshed")
        assert refresh.data["pending_user_messages"] == [
            {
                "origin_request_id": queued_id,
                "content": "still queued",
                "media": [],
                "sender": "user",
                "origin_session_id": None,
            }
        ]
        messages = refresh.data["messages"]
        assert messages[0]["content"] == COMPACT_CONTENT
        assert messages[-3]["content"] == "delta"
        assert messages[-1]["tool_call_id"] == ask.id
        await old_view.watch.expect(
            "turn_result", where={"result": "post compact reply"}
        )
        assert probe.history(session).aux(PENDING_KEY) is None
        await old_view.watch.expect(
            "user_message_accepted", where={"origin_request_id": queued_id}
        )
        result = await old_view.watch.expect(
            "turn_result", where={"result": "reply to queued input"}
        )
        assert result.data["subtype"] == "success"
        before, after = _streamed(probe, EARLY_MODEL)[-2:]
        assert "still queued" not in before.context().texts("user")
        assert after.context().texts("user").count("still queued") == 1
        assert len(old_view.watch.events("sync_session")) == 1
    finally:
        await old_driver.close()


@pytest.mark.probe_env(
    models=[STEER_MODEL],
    context_window_tokens=CONTEXT_WINDOW,
    keep_recent_tokens=KEEP_RECENT,
)
@pytest.mark.asyncio
async def test_steer_input_commits_with_compaction_and_replays_the_same_uuid(
    probe: Probe,
) -> None:
    ask = _compact_question()
    probe.register(
        STEER_MODEL,
        *_until_question(ask),
        Turn.of(text="finished", usage=_usage(3)),
    )
    session = await probe.session(model=STEER_MODEL)
    await session.chat("alpha")
    await session.chat("beta")
    await session.chat("gamma")
    await wait_pending(probe, session)

    await session.send("run a tool before continuing")
    question = await session.watch.expect("ask")
    # Even after compaction the request will be over the early threshold locally.
    text = "Please check the remaining details. " * 500
    request_id = await session.send(text)
    await session.watch.expect(
        "user_message_queued", where={"origin_request_id": request_id}
    )
    await session.answer(question, "Choice: yes")
    commit = await session.watch.expect(
        "user_message_committed", where={"origin_request_ids": [request_id]}
    )
    live = await session.watch.expect("session_history_refreshed")
    await session.watch.expect("done")
    assert len(_compact_calls(probe, STEER_MODEL)) == 1
    assert probe.history(session).aux(PENDING_KEY) is None
    follow_up = _streamed(probe, STEER_MODEL)[-1].context()
    follow_up.assert_tool_pairing()
    assert follow_up.messages[-2].tool_call_id == "call_compact_steer"
    assert follow_up.messages[-1].content == text

    view = probe.history(session)
    uuid = commit.data["message_uuid"]
    assert view.by_uuid[uuid]["content"] == text
    assert [m["uuid"] for m in live.data["messages"] if m["content"] == text] == [uuid]
    assert live.data["pending_user_messages"] == []
    compact_node, boundary = _boundary_of(probe, session)
    assert compact_node["usage_boundary_uuid"] == uuid
    assert boundary is not None and boundary["content"] == text

    driver = await Driver.connect(probe.env)
    try:
        reader = await driver.attach(session.session_id)
        sync = await reader.watch.expect("sync_session")
        assert [m["uuid"] for m in sync.data["messages"] if m["content"] == text] == [
            uuid
        ]
        assert sync.data["pending_user_messages"] == []
        detail = await session.get()
        for messages in (
            view.messages(),
            live.data["messages"],
            sync.data["messages"],
            detail["messages"],
        ):
            (tool_result,) = [m for m in messages if m.get("tool_call_id") == ask.id]
            assert tool_result["tool_success"] is True, tool_result
    finally:
        await driver.close()


@pytest.mark.probe_env(
    models=[RESTART_MODEL],
    context_window_tokens=CONTEXT_WINDOW,
    keep_recent_tokens=KEEP_RECENT,
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_pending_compact_survives_process_restart(probe: Probe) -> None:
    """pending compact 跨**进程重启**恢复（红线）。

    WHEN pending 已落盘后杀掉网关进程、在同一 ``WING_HOME`` / sessions 上重启
    THEN aux 仍在（待生效状态在盘上，不在内存里）；``resume`` 在水合时读回它，
    下一轮请求照样 apply（压缩节点进前缀、被压缩区间消失、aux 清空）。
    """
    probe.register(RESTART_MODEL, *_script())
    session = await probe.session(model=RESTART_MODEL)

    await session.chat("alpha")
    await session.chat("beta")
    await session.chat("gamma")
    pending = await wait_pending(probe, session)
    _assert_early_compact_shape(probe, RESTART_MODEL, pending)

    before_apply = probe.history(session)
    old_port = probe.env.port
    old_client = probe.driver_required.client_id

    metrics_pending = await compaction_metrics(probe)
    assert (
        metrics_pending.value(
            "wing_compaction_generation_total", mode="auto", outcome="generated"
        )
        == 1
    )
    assert (
        metrics_pending.value(
            "wing_compaction_tokens_total", mode="auto", kind="prompt"
        )
        == SERVER_TOKENS[2]
    )
    await probe.restart_gateway()
    metrics_restarted = await compaction_metrics(probe)

    # 进程换了：端口 / client_id 都变了，盘上的待生效状态一字不动。
    assert probe.env.port != old_port, (old_port, probe.env.port)
    assert probe.driver_required.client_id != old_client
    resurrected = probe.history(session)
    assert resurrected.aux(PENDING_KEY) == pending, resurrected.describe()
    assert [record["uuid"] for record in resurrected.active_chain()] == [
        record["uuid"] for record in before_apply.active_chain()
    ], resurrected.describe()

    # 新进程里按需水合（重建 CM），下一轮 apply 生效。
    resumed = await probe.resume(session.session_id)
    assert resumed.session_id == session.session_id
    result = await resumed.chat("delta")
    assert result.data["result"] == "post compact reply", result.data

    _assert_applied(probe, resumed, before_apply, model=RESTART_MODEL)
    metrics_applied = await compaction_metrics(probe)
    assert_compaction_delta(
        metrics_restarted, metrics_applied, mode="auto", disposition="applied"
    )
    assert not any(
        name == "wing_compaction_tokens_total" for name, _ in metrics_applied.samples
    )

    # 留档跨重启连续（假 Provider 不重启）：5 次请求 = 首轮 + beta 轮 + gamma 轮 +
    # 压缩 + 重启后的 delta 轮，压缩请求在它之前。
    assert len(probe.requests_for(RESTART_MODEL)) == 5, probe.requests.summary()
    assert (
        _compact_calls(probe, RESTART_MODEL)[0].index
        < _streamed(probe, RESTART_MODEL)[-1].index
    )

    final = probe.history(resumed)
    assert [message["content"] for message in final.messages()] == [
        COMPACT_CONTENT,
        "reply two",
        "gamma",
        SUMMARY_LOOKING_TEXT,
        "delta",
        "post compact reply",
    ], final.describe()


#: 保留区事实场景的私有 model 名。
TAIL_MODEL = "probe/auto-compact-tail-facts"

#: 「压缩换入后那一轮没有真实 usage」场景的私有 model 名。
STALE_MODEL = "probe/auto-compact-stale-usage"

#: 同一剧本跨网关重启的私有 model 名。
BASELINE_RESTART_MODEL = "probe/auto-compact-baseline-restart"

#: 压缩后口径回到服务端值的 prompt_tokens（换入之后的那一轮真实 usage）。
RECOVERED_TOKENS = 300


@pytest.mark.probe_env(
    models=[TAIL_MODEL],
    context_window_tokens=CONTEXT_WINDOW,
    keep_recent_tokens=KEEP_RECENT,
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_compact_relink_keeps_tail_message_facts(probe: Probe) -> None:
    """apply 只换保留区（tail）的链坐标：上下文事实与审计字段都随行（红线）。

    WHEN 后台压缩换入（与 ``test_early_compact_persists_then_applies`` 同一条
    触发路径）
    THEN 保留区里被重链接的 assistant 记录：上下文事实与 apply 前逐字段等价
    （``message_semantics``，uuid 是新的），且 ``stop_reason`` / ``usage`` 仍在
    ——"重链接"是换链坐标，不是重造消息（截断审计不得因压缩凭空消失）。

    这份 ``usage`` 是**审计事实**（压缩前那一轮服务端回了什么），不参与"当前
    context 大小"的判定：口径锚在压缩节点的 ``usage_boundary_uuid`` 上，见
    ``test_applied_compact_does_not_trust_pre_compact_tokens``。
    """
    probe.register(TAIL_MODEL, *_script())
    session = await probe.session(model=TAIL_MODEL)

    await session.chat("alpha")
    await session.chat("beta")
    await session.chat("gamma")
    await wait_pending(probe, session)

    before_apply = probe.history(session)
    retained_before = [
        message
        for message in before_apply.messages()
        if message["role"] == "assistant" and message["content"] == SUMMARY_LOOKING_TEXT
    ]
    assert len(retained_before) == 1, before_apply.describe()
    original = retained_before[0]
    assert original.get("stop_reason") == "stop", original
    assert original["usage"]["prompt_tokens"] == SERVER_TOKENS[2], original

    result = await session.chat("delta")
    assert result.data["result"] == "post compact reply", result.data

    final = probe.history(session)
    retained_after = [
        message
        for message in final.messages()
        if message["role"] == "assistant" and message["content"] == SUMMARY_LOOKING_TEXT
    ]
    assert len(retained_after) == 1, final.describe()
    relinked = retained_after[0]

    # 链坐标换了（uuid 全新），上下文事实逐字段等价（比较口径同红线断言）。
    assert relinked["uuid"] != original["uuid"], relinked
    assert message_semantics(relinked) == message_semantics(original), (
        relinked,
        original,
    )
    # provider 审计字段跟随：stop_reason / usage 不缺（截断审计在压缩后仍可读）。
    assert relinked.get("stop_reason") == "stop", relinked
    assert relinked["usage"]["prompt_tokens"] == SERVER_TOKENS[2], relinked
    final.assert_chain_invariants()


def _no_usage_script() -> tuple[Turn, ...]:
    """剧本：压缩换入之后那一轮**不带 usage**（模拟不回带 usage 的兼容网关）。

    前五轮与 ``_script`` 同构（主调用 / 后台压缩共用同一段文本，消除到达顺序的
    竞态）；换入之后的那一轮（``post compact reply``）``usage`` 缺省 = 全零——落链
    的 assistant 的 ``prompt_tokens`` 为 0，服务端口径里"最后一条有 usage 的
    assistant"因此仍是保留区里那条**压缩前**的回复。最后一轮回到真实 usage
    （口径自愈）。
    """
    return (
        Turn.of(text="reply one", usage=_usage(0)),
        Turn.of(text="reply two", usage=_usage(1)),
        Turn.of(text=SUMMARY_LOOKING_TEXT, usage=_usage(2)),
        Turn.of(text=SUMMARY_LOOKING_TEXT, usage=_usage(2)),
        Turn.of(text="post compact reply"),
        Turn.of(text="delta reply", usage=Usage(prompt_tokens=RECOVERED_TOKENS)),
    )


def _boundary_of(probe: Probe, session: Session) -> tuple[dict, dict | None]:
    """取活跃链根（压缩节点）与它的 usage 边界记录。"""
    chain = probe.history(session).active_chain()
    compact_node = chain[0]
    boundary = probe.history(session).find(compact_node["usage_boundary_uuid"])
    return compact_node, boundary


@pytest.mark.probe_env(
    models=[STALE_MODEL],
    context_window_tokens=CONTEXT_WINDOW,
    keep_recent_tokens=KEEP_RECENT,
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_applied_compact_does_not_trust_pre_compact_tokens(probe: Probe) -> None:
    """压缩换入后的 token 口径不得回落到压缩前的大值（issue #247 红线）。

    WHEN 后台压缩换入，而紧接着的那一轮**没有真实 usage**（兼容网关不回带 /
    中断收场）——链上最后一条带 usage 的 assistant 于是仍是保留区里那条压缩前
    的回复（``prompt_tokens = 1100``，那个窗口里含已被摘要掉的 head）
    THEN `/api/session/info` 的 `context_stats.total_tokens` 是**压缩后**窗口的
    口径（< compact_window），不是 1100；下一轮请求不会因那个陈旧值再起一次压缩
    （``_compact_calls`` 仍是 1），整条链也不会被下一个摘要换掉；真实 usage 落链
    后口径回到服务端值。

    压缩节点的 `usage_boundary_uuid` 是这条口径的唯一依据（= 换入时刻的链尖，
    不是"压缩节点在哪"——保留区在链序上位于压缩节点之后，但它的 usage 同样是
    压缩前的）。
    """
    probe.register(STALE_MODEL, *_no_usage_script())
    session = await probe.session(model=STALE_MODEL)

    await session.chat("alpha")
    await session.chat("beta")
    await session.chat("gamma")
    await wait_pending(probe, session)

    # 换入（delta 轮）+ 这一轮没有真实 usage。
    before_apply = probe.history(session)
    info = await session.info()
    assert info["total_tokens"] == SERVER_TOKENS[2]
    assert info["context_stats"] == {
        "message_count": len(before_apply.messages()),
        "total_tokens": SERVER_TOKENS[2],
    }

    result = await session.chat("delta")
    assert result.data["result"] == "post compact reply", result.data
    _assert_applied(probe, session, before_apply, model=STALE_MODEL)

    # 口径：压缩后窗口的估算，不是压缩前的 1100（两个阈值都不该被跨过）。
    info = await session.info()
    total = info["context_stats"]["total_tokens"]
    assert total < COMPACT_WINDOW, info["context_stats"]

    # 边界 = 换入时刻的链尖：换入那一轮请求的最后一条消息（delta）。
    final = probe.history(session)
    assert info["total_tokens"] == total
    assert info["context_stats"]["message_count"] == len(final.messages())
    compact_node, boundary = _boundary_of(probe, session)
    assert compact_node["content"] == COMPACT_CONTENT, compact_node
    assert boundary is not None, compact_node
    assert boundary["content"] == "delta", boundary
    assert final.messages()[-2]["uuid"] == compact_node["usage_boundary_uuid"]

    # 下一轮：不得再压一次、不得把整条链换成摘要。
    result = await session.chat("epsilon")
    assert result.data["result"] == "delta reply", result.data
    assert len(_compact_calls(probe, STALE_MODEL)) == 1, probe.requests.summary()
    assert probe.history(session).aux(PENDING_KEY) is None

    settled = probe.history(session)
    assert [message["content"] for message in settled.messages()] == [
        COMPACT_CONTENT,
        "reply two",
        "gamma",
        SUMMARY_LOOKING_TEXT,
        "delta",
        "post compact reply",
        "epsilon",
        "delta reply",
    ], settled.describe()

    # 真实 usage 落链 → 口径回到服务端值（边界没有把之后的一切一起否掉）。
    info = await session.info()
    assert info["total_tokens"] == RECOVERED_TOKENS, info
    assert info["context_stats"]["total_tokens"] == RECOVERED_TOKENS, info


@pytest.mark.probe_env(
    models=[BASELINE_RESTART_MODEL],
    context_window_tokens=CONTEXT_WINDOW,
    keep_recent_tokens=KEEP_RECENT,
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_compact_token_baseline_survives_restart(probe: Probe) -> None:
    """压缩后的 token 口径跨**进程重启**仍成立（红线）。

    WHEN 换入 + 一轮无 usage 之后杀掉网关进程、在同一 ``WING_HOME`` 上重启
    THEN ``usage_boundary_uuid`` 是链上事实（不是内存态）：resume 之后
    `context_stats.total_tokens` 仍是压缩后的口径（不是 1100），且下一轮不会
    因陈旧值再起一次压缩。
    """
    probe.register(BASELINE_RESTART_MODEL, *_no_usage_script())
    session = await probe.session(model=BASELINE_RESTART_MODEL)

    await session.chat("alpha")
    await session.chat("beta")
    await session.chat("gamma")
    await wait_pending(probe, session)
    before_apply = probe.history(session)
    await session.chat("delta")
    _assert_applied(probe, session, before_apply, model=BASELINE_RESTART_MODEL)
    assert (await session.info())["context_stats"]["total_tokens"] < COMPACT_WINDOW

    compact_before, boundary_before = _boundary_of(probe, session)
    assert boundary_before is not None, compact_before
    chain_before = [record["uuid"] for record in probe.history(session).active_chain()]

    await probe.restart_gateway()
    resumed = await probe.resume(session.session_id)

    # 重启后（新进程、重建 CM）：边界与链一字不差，口径不回落到大值。
    assert [record["uuid"] for record in probe.history(resumed).active_chain()] == (
        chain_before
    )
    compact_after, boundary_after = _boundary_of(probe, resumed)
    assert (
        compact_after["usage_boundary_uuid"] == (compact_before["usage_boundary_uuid"])
    )
    assert boundary_after is not None
    info = await resumed.info()
    assert info["context_stats"]["total_tokens"] < COMPACT_WINDOW, info["context_stats"]

    result = await resumed.chat("epsilon")
    assert result.data["result"] == "delta reply", result.data
    request = probe.last_request(BASELINE_RESTART_MODEL).context()
    assert [message.content for message in request.messages] == [
        COMPACT_CONTENT,
        "reply two",
        "gamma",
        SUMMARY_LOOKING_TEXT,
        "delta",
        "post compact reply",
        "epsilon",
    ], request.describe()
    assert len(_compact_calls(probe, BASELINE_RESTART_MODEL)) == 1, (
        probe.requests.summary()
    )
    settled = probe.history(resumed)
    assert settled.aux(PENDING_KEY) is None
    assert [message["content"] for message in settled.messages()] == [
        COMPACT_CONTENT,
        "reply two",
        "gamma",
        SUMMARY_LOOKING_TEXT,
        "delta",
        "post compact reply",
        "epsilon",
        "delta reply",
    ], settled.describe()
    assert (await resumed.info())["context_stats"]["total_tokens"] == (RECOVERED_TOKENS)


# ── 切点 = 触发那次测量覆盖的前缀（600k / 100k 的设计本体） ──────────

#: 切点场景的私有 model 名。
CUT_WINDOW_MODEL = "probe/auto-compact-cut-window"

#: 每轮（真实）请求的服务端口径增量：微缩版 600k / 100k 的一个刻度。
CUT_TURN_TOKENS = 100

#: 触发轮 / 换入轮：第 7 轮组装时口径 600 跨过 early，第 11 轮组装时口径 1000
#: 跨过 apply（两个阈值见 `CONTEXT_WINDOW` / `KEEP_RECENT`）。
CUT_TRIGGER_TURN = 7
CUT_LAST_TURN = 11


def _cut_window_script() -> tuple[Turn, ...]:
    """11 轮真实对话（usage 每轮 +100），第 7 轮带一份并发的压缩 Turn。

    第 7 轮组装时后台压缩启动，压缩请求与这一轮的主调用并发：谁先到假 Provider 由
    事件循环调度决定。两份 Turn 因此同文本同 usage（压缩要 ``<summary>``，主调用也
    就回这段文本）——这不是"断言宽松"，是消除一个与红线无关的竞态。
    """
    turns: list[Turn] = []
    for index in range(1, CUT_LAST_TURN + 1):
        usage = Usage(prompt_tokens=index * CUT_TURN_TOKENS)
        text = SUMMARY_LOOKING_TEXT if index == CUT_TRIGGER_TURN else f"reply {index}"
        turns.append(Turn.of(text=text, usage=usage))
        if index == CUT_TRIGGER_TURN:
            turns.append(Turn.of(text=text, usage=usage))
    return tuple(turns)


def _measured_prefix_contents() -> list[str]:
    """ "turn 1" → "turn 6"：触发用的 600 度量覆盖的全部内容（11 条）。

    `"reply 6"` 的 `prompt_tokens` 是触发用的那个数，它只度量**自己之前**的窗口——
    正文不在区间里。独立写一份期望（不拿剧本自己算），改 `_cut_window_script` 时必须
    同步改这里。
    """
    contents: list[str] = []
    for index in range(1, CUT_TRIGGER_TURN - 1):
        contents.extend([f"turn {index}", f"reply {index}"])
    # 区间以最后一次输入的 user 消息收尾：它的回复（"reply 6"）正是触发用的那条
    # usage，正文不在区间里。
    contents.append(f"turn {CUT_TRIGGER_TURN - 1}")
    return contents


def _trigger_window_contents() -> list[str]:
    """触发时刻的窗口（第 7 轮组装时）：测量前缀 + "reply 6" + 本轮输入 "turn 7"。"""
    return [
        *_measured_prefix_contents(),
        f"reply {CUT_TRIGGER_TURN - 1}",
        f"turn {CUT_TRIGGER_TURN}",
    ]


@pytest.mark.probe_env(
    models=[CUT_WINDOW_MODEL],
    context_window_tokens=CONTEXT_WINDOW,
    keep_recent_tokens=KEEP_RECENT,
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_cut_stops_where_the_trigger_measurement_stops(probe: Probe) -> None:
    """切点停在触发那次测量的末端，换入后只留下"测量之后新增的那段"（红线）。

    这是双阈值设计的本体（600k / 100k 缩小到千级）：

    WHEN 上下文在 600 触发异步压缩（这个 600 是 "reply 6" 的 prompt_tokens，
         它只度量 "turn 1" → "turn 6"），在 1000 换入
    THEN 压缩请求恰好覆盖那 11 条——`"reply 6"` 自己（reasoning / content /
         tool_calls）与它之后的工具结果、本轮输入都不进摘要；换入后链上只剩
         「摘要节点 + 测量之后新增的那段」，保留区按服务端口径 = 1000 − 600 = 400
         = `keep_recent`，而不是被多压的那段吃掉一截。

    失败时的两类签名：压缩请求越过了测量末端（多压了"reply 6"，保留区随之小于
    keep_recent），或压缩请求没到测量末端（摘要少了已被度量的内容）。
    """
    probe.register(CUT_WINDOW_MODEL, *_cut_window_script())
    session = await probe.session(model=CUT_WINDOW_MODEL)

    # 设计算术（场景自己的前提）：触发 = early 阈值，换入 = apply 阈值，两者之差
    # 就是换入后保留区的大小。
    trigger_total = (CUT_TRIGGER_TURN - 1) * CUT_TURN_TOKENS
    apply_total = (CUT_LAST_TURN - 1) * CUT_TURN_TOKENS
    assert trigger_total == COMPACT_WINDOW, trigger_total
    assert apply_total == CONTEXT_WINDOW, apply_total
    assert apply_total - trigger_total == KEEP_RECENT

    for index in range(1, CUT_TRIGGER_TURN):
        await session.chat(f"turn {index}")
    # 六轮之后口径 600 = early 阈值：触发发生在**下一轮**的请求组装里。
    assert probe.history(session).aux(PENDING_KEY) is None

    await session.chat(f"turn {CUT_TRIGGER_TURN}")
    pending = await wait_pending(probe, session)

    # 触发时刻的窗口：测量前缀 + "reply 6" + 本轮输入（本轮回复在此之后才落链，
    # 末条因此是它）。
    landed = probe.history(session).messages()
    assert [message["content"] for message in landed] == [
        *_trigger_window_contents(),
        SUMMARY_LOOKING_TEXT,
    ], probe.history(session).describe()
    trigger_window = landed[:-1]
    # 区间末端 = 测量到的最后一条（"turn 6"）——"reply 6" 的产出不随摘要走。
    assert pending["start_uuid"] == trigger_window[0]["uuid"], pending
    assert pending["end_uuid"] == trigger_window[-3]["uuid"], pending

    # 压缩请求 = 测量覆盖的那 11 条（`[:-1]` 去掉末尾的压缩 prompt）。
    compact = _compact_calls(probe, CUT_WINDOW_MODEL)[0].context()
    assert [message.content for message in compact.messages[:-1]] == (
        _measured_prefix_contents()
    ), compact.describe()

    # 走到第 11 轮：组装时口径 1000 跨过 apply → 换入。
    for index in range(CUT_TRIGGER_TURN + 1, CUT_LAST_TURN):
        await session.chat(f"turn {index}")
    result = await session.chat(f"turn {CUT_LAST_TURN}")
    assert result.data["result"] == f"reply {CUT_LAST_TURN}", result.data

    # 换入后的链 = 摘要节点 + 测量之后新增的那段：换入发生在第 11 轮的组装里，那一刻
    # 的保留区从 "reply 6" 起（本轮输入 + 第 7–10 轮的问答），最后一轮的回复在此之后
    # 落链。
    retained = [
        f"reply {CUT_TRIGGER_TURN - 1}",
        f"turn {CUT_TRIGGER_TURN}",
        SUMMARY_LOOKING_TEXT,
    ]
    for index in range(CUT_TRIGGER_TURN + 1, CUT_LAST_TURN + 1):
        retained.extend([f"turn {index}", f"reply {index}"])
    final = probe.history(session)
    assert [message["content"] for message in final.messages()] == [
        compact_node_text(SUMMARY_TEXT, last_user=f"turn {CUT_TRIGGER_TURN - 1}"),
        *retained,
    ], final.describe()
    final.assert_chain_invariants()
    final.assert_tool_pairing()


@pytest.mark.probe_env(
    models=[EARLY_MODEL],
    context_window_tokens=CONTEXT_WINDOW,
    keep_recent_tokens=KEEP_RECENT,
)
@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("response", "output_format", "summary"),
    [
        (
            Turn.of(text="prefix <summary>usable</summary> suffix"),
            "noncanonical",
            "usable",
        ),
        (
            Turn.of(text="<summary>first</summary><summary>second</summary>"),
            "noncanonical",
            "first",
        ),
        (Turn.of(text="<summary> </summary>"), "empty_summary", ""),
        (
            Turn.of(
                text="<summary>usable</summary>",
                tool_calls=[ToolCall("Read", {"path": "unused.txt"})],
            ),
            "tool_attempted",
            "usable",
        ),
        (
            Turn.of(http_error=ScriptedHTTPError(400, "provider rejected request")),
            None,
            None,
        ),
    ],
    ids=["extra-text", "duplicate", "empty", "tool", "provider-error"],
)
async def test_auto_compact_observes_provider_output(
    probe: Probe,
    monkeypatch: pytest.MonkeyPatch,
    response: Turn,
    output_format: str | None,
    summary: str | None,
) -> None:
    register_compaction_script(
        probe,
        monkeypatch,
        EARLY_MODEL,
        [
            Turn.of(text="reply one", usage=_usage(0)),
            Turn.of(text="reply two", usage=_usage(1)),
            Turn.of(text="reply three", usage=_usage(2)),
            Turn.of(text="after compaction", usage=_usage(3)),
        ],
        response,
    )
    session = await probe.session(model=EARLY_MODEL)
    await session.chat("alpha")
    await session.chat("beta")
    before = await compaction_metrics(probe)
    turn = await session.chat("gamma")
    assert turn.data["subtype"] == "success"

    if summary is None:
        async with asyncio.timeout(15):
            while True:
                after = await compaction_metrics(probe)
                if after.samples.get(
                    (
                        "wing_compactions_total",
                        (("mode", "auto"), ("outcome", "failed")),
                    )
                ):
                    break
                await asyncio.sleep(0.02)
        assert_compaction_delta(
            before,
            after,
            mode="auto",
            started=1,
            generation="provider_error",
            disposition="failed",
        )
        logs = await wait_for_log(probe, "Model call failed")
        assert "provider rejected request" not in logs
        (failure,) = [line for line in logs.splitlines() if "Model call failed" in line]
        assert f"[{session.session_id} {turn.data['request_id']}]" in failure
        assert '"operation"="compact"' in failure and '"status"="400"' in failure
        history = probe.history(session)
        assert history.aux(PENDING_KEY) is None
        assert [message["content"] for message in history.messages()][:2] == [
            "alpha",
            "reply one",
        ]
    else:
        pending = await wait_pending(probe, session)
        expected = compact_node_text(summary, last_user="beta")
        assert pending["compact_content"] == expected
        generated = await compaction_metrics(probe)
        assert_compaction_delta(
            before,
            generated,
            mode="auto",
            started=1,
            generation="generated",
            output_format=output_format,
        )
        assert (await session.chat("delta")).data["result"] == "after compaction"
        assert_compaction_delta(
            generated,
            await compaction_metrics(probe),
            mode="auto",
            disposition="applied",
        )
        history = probe.history(session)
        assert history.aux(PENDING_KEY) is None
        assert history.messages()[0]["content"] == expected
        assert all(message["role"] != "tool" for message in history.messages())

    assert len(_compact_calls(probe, EARLY_MODEL)) == 1
    history.assert_chain_invariants()
