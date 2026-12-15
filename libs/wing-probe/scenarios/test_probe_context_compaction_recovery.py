"""自动 / 手动压缩的**失败与恢复**路径：失败不留痕、退避、被抢占时让位。

既有场景钉住的是成功路径的链形状与切点（`test_auto_compact.py` / `test_compact.py`）；
本文件钉的是同一条链在"压缩没成功"时的事实：

| 场景 | 契约 |
|---|---|
| `test_failed_background_compact_backs_off_and_notifies` | 后台压缩失败 → aux 无 pending、活跃链零变更、`wing_compactions_total{mode="auto",outcome="failed"}` 计数、前端收到一条 warning 级 `notice`（attempt=1 / 60s 后重试 / 无 `max_attempts`）；**退避窗内**水位仍过线也不再发起压缩（压缩请求仍只有 1 次）；网关重启（新 CM，退避记忆是内存态）后立刻重试并成功，随后换入 |
| `test_manual_compact_discards_a_running_background_compact` | 手动压缩抢占在飞的后台压缩：后台任务被取消且其结果不会换入；手动压缩自己的链形状成立 |
| `test_tool_switch_during_manual_compact_aborts_the_compaction` | 压缩期间改链（工具集热切换注入 System Reminder）→ 409「session chain changed during compaction; retry」，链上零压缩痕迹、提醒消息保留 |
| `test_corrupt_pending_compact_is_dropped_on_resume` | aux 里的 pending 载荷坏掉 → 加载期丢弃（删 aux）且会话照常可用，坏载荷绝不换入 |
| `test_thresholds_fall_back_to_local_estimate_without_usage` | 一条服务端 usage 都没有 → 阈值与切点共用**本地估算**：切点 = 整窗末端（本轮输入除外） |

时序确定性来自两件事：假 Provider 的**剧本按到达顺序消费**，且非流式压缩响应可以把
首帧延迟当作"压缩在飞"的窗口（`Turn(first_delay=…)`）。要"等后台压缩真的跑完"时
用 `wait_pending`（落盘即确定）；要"等它失败"时轮询计数指标 + `notice` 事件，而不是
猜时长。
"""

from __future__ import annotations

import asyncio
import json
import time

import pytest

from wing_probe import (
    DriverHttpError,
    LoggedRequest,
    Probe,
    Session,
    Turn,
    Usage,
    assert_compact_transition,
    wait_pending,
)
from wing_probe import COMPACT_PREFIX
from wing_probe.metrics_text import MetricsText, parse

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
FAILURE_MODEL = "probe/context-compact-failure"
PREEMPT_MODEL = "probe/context-compact-preempt"
ABORT_MODEL = "probe/context-compact-abort"
CORRUPT_MODEL = "probe/context-compact-corrupt"
ESTIMATE_MODEL = "probe/context-compact-estimate"

#: 压缩双阈值（模型声明）：early = 1000 − 400 = 600，apply = 1000。
CONTEXT_WINDOW = 1000
KEEP_RECENT = 400

#: 摘要正文（假 Provider 的压缩调用返回带 ``<summary>`` 的文本）。
SUMMARY_TEXT = "Task: keep going. State: two turns done."

#: 合法压缩响应（主调用共用同一段文本也无害：`<summary>` 标签对非压缩请求只是正文）。
SUMMARY_TURN_TEXT = f"<summary>{SUMMARY_TEXT}</summary>"
BROKEN_SUMMARY_TEXT = "This summary is missing its protocol tag."

#: 不合法压缩响应：没有 ``<summary>`` 标签 → 提取失败 → 后台压缩记 failed。


def _usage(prompt: int, completion: int = 5) -> Usage:
    """一轮的服务端口径（剧本与断言共用同一份数字）。

    `completion_tokens` 非零：压缩回执的 ``compressed_tokens`` 就是它的
    `completion_tokens`（端点把这次压缩调用自己的 usage 报出来）。
    """
    return Usage(prompt_tokens=prompt, completion_tokens=completion)


def _compact_requests(probe: Probe, model: str) -> list[LoggedRequest]:
    """该 model 的**非流式**留档（压缩调用是唯一非流式路径）。"""
    return [request for request in probe.requests_for(model) if not request.stream]


def _streamed(probe: Probe, model: str) -> list[LoggedRequest]:
    """该 model 的**主调用**留档（流式；压缩调用不在这里）。

    请求留档的全局下标会把压缩调用算进去，所以按"主调用第几个"取上下文时先过滤。
    """
    return [request for request in probe.requests_for(model) if request.stream]


async def _wait_non_stream_requests(
    probe: Probe, model: str, *, count: int, deadline: float = 20.0
) -> list[LoggedRequest]:
    """等到假 Provider 收到第 ``count`` 条非流式（= 压缩）请求。

    等待点选在**请求已到达**而不是「结果已落盘」：抢占类场景要的正是"压缩还挂在
    Provider 上"的那个窗口，结果何时回来由剧本的延迟决定。
    """
    expires = time.monotonic() + deadline
    while True:
        observed = _compact_requests(probe, model)
        if len(observed) >= count:
            return observed
        if time.monotonic() >= expires:
            raise AssertionError(
                f"expected {count} compaction request(s) for {model!r} within "
                f"{deadline:.0f}s, got {len(observed)}; "
                f"requests: {probe.requests.summary()}"
            )
        await asyncio.sleep(0.02)


async def _metric(
    probe: Probe, name: str, *, deadline: float = 20.0, **labels: str
) -> float:
    """轮询一个指标值（计数为 0 时该序列可能还没出现在暴露面上）。"""
    expires = time.monotonic() + deadline
    while True:
        text = await _scrape(probe)
        try:
            return text.value(name, **labels)
        except KeyError:
            if time.monotonic() >= expires:
                raise AssertionError(
                    f"metric {name}{labels} never appeared; families: "
                    f"{sorted(text.families())}"
                )
            await asyncio.sleep(0.05)


async def _scrape(probe: Probe) -> MetricsText:
    """`GET /metrics` 的独立解析结果（Prometheus text 0.0.4）。"""
    call, body = await probe.driver_required.http.request_raw("GET", "/metrics")
    assert call.status == 200, call.render()
    return parse(body.decode("utf-8"))


async def _wait_notices(
    session: Session, *, count: int, deadline: float = 20.0
) -> list:
    """等到会话收到第 ``count`` 条 ``notice``（失败在后台 task 里，与主调用并发）。

    等待点选在**事件已到达 WS**：后台压缩的失败时刻不可预测，而「记了 failed 计数」
    与「notice 帧到达客户端」之间还隔着一次广播。
    """
    expires = time.monotonic() + deadline
    while True:
        notices = session.watch.events("notice")
        if len(notices) >= count:
            return notices
        if time.monotonic() >= expires:
            raise AssertionError(
                f"expected {count} notice event(s) within {deadline:.0f}s, got "
                f"{len(notices)}; timeline: "
                f"{[event.type for event in session.timeline.all()]}"
            )
        await asyncio.sleep(0.05)


async def _metric_or_zero(probe: Probe, name: str, **labels: str) -> float:
    """单次读计数；序列还没出现在暴露面上（KeyError）按 0 算。

    只服务「某个计数**不该**出现」的断言：调用点在收口之后，那之后没有新的写入路径，
    因此不需要观察窗（不带被测语义的固定延迟一律砍掉）。
    """
    try:
        return (await _scrape(probe)).value(name, **labels)
    except KeyError:
        return 0.0


def _chain_uuid_sequence(probe: Probe, session: Session) -> list[str]:
    """活跃链的 uuid 序列（"链零变更"的指纹）。"""
    return [record["uuid"] for record in probe.history(session).active_chain()]


@pytest.mark.probe_env(
    models=[FAILURE_MODEL],
    context_window_tokens=CONTEXT_WINDOW,
    keep_recent_tokens=KEEP_RECENT,
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_failed_background_compact_backs_off_and_notifies(
    probe: Probe,
) -> None:
    """后台压缩失败 → 无 pending、链零变更、计数 +1、一条 notice；退避窗内不重发。

    WHEN 第 3 轮组装跨过 early 阈值、后台压缩拿到的响应没有 ``<summary>`` 标签
    THEN ① 计数 `mode="auto", outcome="failed"` 为 1；② aux 里没有 pending（失败不
    落待生效状态）、活跃链逐 uuid 未变；③ 前端收到一条 warning 级 `notice`
    （`attempt=1` / `retry_in_s=60` / **没有** `max_attempts`——重试无上限）；④ 退避
    窗内的下一轮虽然 token 水位仍过线（1200 ≥ 600），**不再**发起压缩请求（压缩
    请求总数仍是 1）；⑤ 网关重启（新 CM：退避记忆是内存态，不在盘上）后的下一轮
    立刻重试一次并成功 → pending 落盘，再下一轮换入（红线过渡照旧成立）。

    ④ 是本场景的核心：失败没有记忆时，水位过线会让**每一个** round 都重发一次全
    上下文压缩请求（生产实测 35 个 round → 35 次）。⑤ 顺带把「退避是实例状态，重启
    即清零」钉成事实——那是预期行为，不是退避失效。

    剧本的第 3、4 轮都写成"无标签正文"、第 7、8 轮都带标签：主调用与压缩请求并发
    到达，谁先消费哪一轮由事件循环决定，结论因此与到达顺序无关（这是既有自动压缩
    场景的同一条纪律）。

    剧本长度必须覆盖后台压缩的**每一次**调用：它的失败被 `_run` 的 `except` 吞成一条
    WARNING，少写一轮不会立刻撞红，只会在网关日志里留一条 `LLM API error 500`——
    probe 的「多一次调用就 5xx」纪律在后台路径上失效，只能靠剧本长度自己兜住。
    """
    probe.register(
        FAILURE_MODEL,
        # ① 两轮真实对话：第 3 轮组装时 last usage 900 ≥ early(600) → 触发后台压缩。
        Turn.of(text="reply one", usage=_usage(300)),
        Turn.of(text="reply two", usage=_usage(900)),
        # ② 主调用 / 失败压缩共用：两者都不带 <summary> 标签（压缩那一侧因此提取失败）。
        Turn.of(text=BROKEN_SUMMARY_TEXT, usage=_usage(1200)),
        Turn.of(text=BROKEN_SUMMARY_TEXT, usage=_usage(1200)),
        # ③ 退避窗内的两轮：只有主调用（压缩请求被退避挡住，不消费剧本）。
        Turn.of(text="reply three", usage=_usage(1500)),
        Turn.of(text="reply four", usage=_usage(1800)),
        # ④ 重启之后：重试压缩 + 并发的主调用共用（都带标签）。
        Turn.of(text=SUMMARY_TURN_TEXT, usage=_usage(1800)),
        Turn.of(text=SUMMARY_TURN_TEXT, usage=_usage(1800)),
        # ⑤ 换入之后的一轮。
        Turn.of(text="post compact reply", usage=_usage(2100)),
    )
    session = await probe.session(model=FAILURE_MODEL)

    first = await session.chat("alpha")
    assert first.data["subtype"] == "success", first.data
    second = await session.chat("beta")
    assert second.data["subtype"] == "success", second.data

    third = await session.chat("gamma")
    assert third.data["subtype"] == "success", third.data
    before_trigger = probe.history(session)
    before_uuids = _chain_uuid_sequence(probe, session)

    # ① 失败被计数。`started` 是后面那条**真实时钟**前提的起点（见 ④）。
    started = time.monotonic()
    await _wait_non_stream_requests(probe, FAILURE_MODEL, count=1)
    failed = await _metric(
        probe, "wing_compactions_total", mode="auto", outcome="failed"
    )
    assert failed == 1, failed

    # ② 失败不落待生效状态：aux 无 pending，活跃链零变更。
    assert probe.history(session).aux("pending_compact") is None
    assert _chain_uuid_sequence(probe, session) == before_uuids
    after_failure = probe.history(session)
    assert len(after_failure.messages()) == len(before_trigger.messages())
    after_failure.assert_chain_invariants()

    # ③ 用户看得见：一条 warning 级 notice（第 1 次失败，最早 60s 后重试，无次数上限）。
    notices = await _wait_notices(session, count=1)
    assert len(notices) == 1, [event.type for event in session.timeline.all()]
    notice = notices[0].data
    assert notice["level"] == "warning", notice
    assert notice["attempt"] == 1, notice
    assert notice["retry_in_s"] == 60.0, notice
    assert "max_attempts" not in notice, notice
    assert "can't extract summary" in notice["message"], notice
    assert "最早 60s 后于下一轮重试" in notice["message"], notice

    # ④ 退避窗内：水位仍过线（usage 1200 / 1500 ≥ early 600），但不再发起压缩。
    fourth = await session.chat("delta")
    assert fourth.data["subtype"] == "success", fourth.data
    fifth = await session.chat("epsilon")
    assert fifth.data["subtype"] == "success", fifth.data
    # 退避用的是**真实** monotonic（BASE=60s，不加配置面）：下面 ⑤ 的「重启后才
    # 重试」成立的前提是这两轮在 60s 窗内跑完。把这条隐含时限显式断言掉——真超了
    # 要报的是时限，而不是一句莫名的「压缩请求多了一次」。
    elapsed = time.monotonic() - started
    assert elapsed < 60.0, (
        f"scenario outran the 60s backoff window ({elapsed:.1f}s): the backoff gate "
        "has expired, so the next round legitimately retries — see the module "
        "docstring's timing premise"
    )
    assert len(_compact_requests(probe, FAILURE_MODEL)) == 1, probe.requests.summary()
    assert probe.history(session).aux("pending_compact") is None
    assert _chain_uuid_sequence(probe, session) != before_uuids, "主对话照常落链"
    session.watch.assert_never("error")

    # ⑤ 重启 = 新 CM：退避记忆（内存态）清零 → 立刻重试一次，这一次成功。
    await probe.restart_gateway()
    resumed = await probe.resume(session.session_id)
    sixth = await resumed.chat("zeta")
    assert sixth.data["subtype"] == "success", sixth.data
    pending = await wait_pending(probe, resumed)
    assert pending["compact_content"].startswith(COMPACT_PREFIX), pending
    await _wait_non_stream_requests(probe, FAILURE_MODEL, count=2)

    # ⑥ 换入：红线过渡断言（压缩节点取代被摘要区间、tail 重链接、aux 清空）。
    before_apply = probe.history(resumed)
    seventh = await resumed.chat("eta")
    assert seventh.data["subtype"] == "success", seventh.data
    after_apply = probe.history(resumed)
    material = assert_compact_transition(before_apply, after_apply, allow_trailing=True)
    assert material["compressed_messages"] >= 1, material
    assert probe.history(resumed).aux("pending_compact") is None
    after_apply.assert_chain_invariants()
    after_apply.assert_tool_pairing()

    context = _streamed(probe, FAILURE_MODEL)[-1].context()
    assert context.messages[0].content == pending["compact_content"], context.describe()
    assert context.messages[0].role == "user", context.describe()
    applied = await _metric(
        probe, "wing_compactions_total", mode="auto", outcome="applied"
    )
    assert applied == 1, applied
    resumed.watch.assert_never("error")


@pytest.mark.probe_env(
    models=[PREEMPT_MODEL],
    context_window_tokens=CONTEXT_WINDOW,
    keep_recent_tokens=KEEP_RECENT,
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_manual_compact_discards_a_running_background_compact(
    probe: Probe,
) -> None:
    """手动压缩抢占在飞的后台压缩：后台 task 被取消、结果永不换入。

    WHEN 第 3 轮触发的后台压缩还挂在 Provider 上（首帧延迟 1s）时下发手动压缩
    THEN ① 尚未产出摘要的后台任务被取消；② 手动压缩自己成功
    （`mode="manual", outcome="applied"`），链上出现它写入的压缩节点；③ 之后再跑
    一轮：后台压缩的摘要**没有**换入（aux 始终为空），请求前缀就是手动压缩的节点。
    """
    slow_summary = Turn.of(text=SUMMARY_TURN_TEXT, usage=_usage(1500), first_delay=1.0)
    probe.register(
        PREEMPT_MODEL,
        Turn.of(text="reply one", usage=_usage(300)),
        Turn.of(text="reply two", usage=_usage(900)),
        # ③ 主调用（与后台压缩并发）：正文无害。
        Turn.of(text="reply three", usage=_usage(1200)),
        # ④ 后台压缩：慢响应（压缩在飞窗口 = 1s）。
        slow_summary,
        # ⑤ 手动压缩的响应（快）。
        Turn.of(text=SUMMARY_TURN_TEXT, usage=_usage(1200)),
        # ⑥ 抢占之后的一轮。
        Turn.of(text="reply after manual", usage=_usage(1500)),
    )
    session = await probe.session(model=PREEMPT_MODEL)

    first = await session.chat("alpha")
    assert first.data["subtype"] == "success", first.data
    second = await session.chat("beta")
    assert second.data["subtype"] == "success", second.data
    third = await session.chat("gamma")
    assert third.data["subtype"] == "success", third.data

    # 等后台压缩的请求到达 Provider（此刻它还挂在延迟上，结果未回）。
    await _wait_non_stream_requests(probe, PREEMPT_MODEL, count=1)
    assert probe.history(session).aux("pending_compact") is None

    before_manual = probe.history(session)
    receipt = await session.compact()
    assert receipt["ok"] is True, receipt
    assert receipt["original_tokens"] > 0, receipt
    assert receipt["compressed_tokens"] > 0, receipt

    # ① 手动压缩记 applied；后台那一轮不该留下任何压缩计数（它被取消了）。被取消的
    #    task 收口后不会再补记，所以单次读即可——这里不需要观察窗。
    manual_applied = await _metric(
        probe, "wing_compactions_total", mode="manual", outcome="applied"
    )
    assert manual_applied == 1, manual_applied
    for outcome in ("applied", "discarded", "failed"):
        assert (
            await _metric_or_zero(
                probe, "wing_compactions_total", mode="auto", outcome=outcome
            )
            == 0
        ), f"取消一条在飞 task 不该产生 auto/{outcome} 计数"

    after_manual = probe.history(session)
    material = assert_compact_transition(before_manual, after_manual)
    compact_uuid = material["compact_uuid"]
    assert compact_uuid is not None, material
    assert material["compressed_messages"] >= 1, material

    # ③ 再跑一轮：后台压缩的结果没有换入（aux 空），前缀就是手动压缩节点。
    fourth = await session.chat("after the manual compact")
    assert fourth.data["subtype"] == "success", fourth.data
    assert probe.history(session).aux("pending_compact") is None
    final = probe.history(session)
    assert final.by_uuid[compact_uuid]["content"].startswith(COMPACT_PREFIX)
    context = _streamed(probe, PREEMPT_MODEL)[-1].context()
    assert context.messages[0].content == final.by_uuid[compact_uuid]["content"], (
        context.describe()
    )
    final.assert_chain_invariants()
    final.assert_tool_pairing()
    session.watch.assert_never("error")

    # 压缩调用恰好两次：被取消的那一次 + 手动那一次（取消不重发、手动不重试）。
    assert len(_compact_requests(probe, PREEMPT_MODEL)) == 2, probe.requests.summary()


@pytest.mark.probe_env(
    models=[ABORT_MODEL],
    context_window_tokens=CONTEXT_WINDOW,
    keep_recent_tokens=KEEP_RECENT,
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_tool_switch_during_manual_compact_aborts_the_compaction(
    probe: Probe,
) -> None:
    """压缩期间改链（工具集热切换）→ 409，链上零压缩痕迹，提醒消息保留。

    WHEN 手动压缩在飞（慢响应）时 `POST /api/session/update` 改工具集（热切换会向
    链上注入 System Reminder）
    THEN 压缩端点回 409 + 「session chain changed during compaction; retry」——
    绝不落半份摘要、也不静默覆盖那条提醒；随后链上仍只有提醒消息、没有压缩节点，
    下一轮照常收尾（模型能看到提醒里声明的新工具集）。
    """
    probe.register(
        ABORT_MODEL,
        Turn.of(text="reply one", usage=_usage(300)),
        Turn.of(text="reply two", usage=_usage(500)),
        # 手动压缩的慢响应。
        Turn.of(text=SUMMARY_TURN_TEXT, usage=_usage(1200), first_delay=1.0),
        # 压缩被放弃之后的一轮（声明集已同步为缩减后的工具集）。
        Turn.of(text="reply after abort", usage=_usage(1500)),
        # 这一轮的组装会再触发一次后台压缩（usage 900 ≥ early 600）——剧本要备着，
        # 否则它撞 `script_exhausted`，而那次 500 只会留在网关日志里。
        Turn.of(text=SUMMARY_TURN_TEXT, usage=_usage(1500)),
    )
    session = await probe.session(model=ABORT_MODEL)
    first = await session.chat("alpha")
    assert first.data["subtype"] == "success", first.data
    second = await session.chat("beta")
    assert second.data["subtype"] == "success", second.data

    before = probe.history(session)
    http = probe.driver_required.http
    compact_call = asyncio.create_task(
        http.request(
            "POST", "/api/session/compact", body={"session_id": session.session_id}
        )
    )
    try:
        await _wait_non_stream_requests(probe, ABORT_MODEL, count=1)
        # 压缩拿的是窗口快照：此刻改链就是它要防的那一类竞态。
        await http.request(
            "POST",
            "/api/session/update",
            body={"session_id": session.session_id, "tools": ["Bash", "Read"]},
        )
        with pytest.raises(DriverHttpError) as failure:
            await compact_call
    finally:
        if not compact_call.done():
            compact_call.cancel()

    assert failure.value.call.status == 409, failure.value.call.render()
    assert "session chain changed during compaction" in json.dumps(
        failure.value.call.response, ensure_ascii=False
    ), failure.value.call.render()

    after = probe.history(session)
    # 链上只多了一条 System Reminder（工具变更），没有压缩节点。
    new_records = [
        record
        for record in after.active_chain()
        if record["uuid"] not in {record["uuid"] for record in before.active_chain()}
    ]
    assert len(new_records) == 1, after.describe()
    reminder = new_records[0]
    assert reminder["role"] == "user", reminder
    assert reminder["sender"] == "system", reminder
    reminder_text = reminder["content"]
    assert reminder_text.startswith(
        "[System Reminder] Your available tools have changed."
    ), reminder
    assert "Write (namespace: " in reminder_text, reminder
    assert "Edit (namespace: " in reminder_text, reminder
    assert "Bash (namespace: " not in reminder_text, reminder
    assert "Available tools (full schema):" in reminder_text, reminder
    assert all(
        record.get("sender") != "compaction" for record in after.active_chain()
    ), after.describe()
    assert after.aux("pending_compact") is None
    after.assert_chain_invariants()

    # 放弃之后会话照常可用：声明集仍是热切换**冻结**的那一份（前缀保护），
    # 模型只经那条 System Reminder 得知工具集变了。
    third = await session.chat("after the aborted compaction")
    assert third.data["subtype"] == "success", third.data
    context = _streamed(probe, ABORT_MODEL)[-1].context()
    assert "Write" in context.tool_names, context.describe()
    assert any(
        (message.content or "").startswith("[System Reminder]")
        for message in context.messages
    ), context.describe()
    session.watch.assert_never("error")


@pytest.mark.probe_env(
    models=[CORRUPT_MODEL],
    context_window_tokens=CONTEXT_WINDOW,
    keep_recent_tokens=KEEP_RECENT,
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_corrupt_pending_compact_is_dropped_on_resume(probe: Probe) -> None:
    """aux 里的 pending 载荷坏掉 → 恢复时丢弃（删 aux），坏载荷绝不换入。

    WHEN 后台压缩成功、pending 已落盘，随后网关重启且 aux 载荷被写成缺字段的 JSON
    THEN `resume` 时的加载把它当损坏数据丢弃（删掉 aux、返回无 pending），会话照常
    跑下一轮：恢复后那一轮的请求前缀里没有压缩节点——坏载荷不会以"换个进程继续用"
    的形式复活。恢复后那一轮还会**再触发**一次后台压缩，所以剧本必须多备一轮：
    否则那次压缩撞 `script_exhausted`，下面的断言就只是因为"压缩失败"才成立。
    """
    fresh_summary = "Summary generated after resuming the session."
    fresh_reply = Turn.of(
        text=f"<summary>{fresh_summary}</summary>", usage=_usage(1500)
    )
    probe.register(
        CORRUPT_MODEL,
        Turn.of(text="reply one", usage=_usage(300)),
        Turn.of(text="reply two", usage=_usage(900)),
        Turn.of(text=SUMMARY_TURN_TEXT, usage=_usage(1200)),
        Turn.of(text=SUMMARY_TURN_TEXT, usage=_usage(1200)),
        # The chat and fresh background compact can reach the provider in either order.
        fresh_reply,
        fresh_reply,
    )
    session = await probe.session(model=CORRUPT_MODEL)
    first = await session.chat("alpha")
    assert first.data["subtype"] == "success", first.data
    second = await session.chat("beta")
    assert second.data["subtype"] == "success", second.data
    third = await session.chat("gamma")
    assert third.data["subtype"] == "success", third.data
    await wait_pending(probe, session)

    aux_path = probe.history(session).aux_path("pending_compact")
    assert aux_path.exists(), aux_path

    await probe.restart_gateway()
    # 合法的 JSON、坏掉的形状（缺 compact_content）——MessageLog 的 JSON 层放行，
    # 领域层拒绝。
    aux_path.write_text(json.dumps({"start_uuid": 1, "end_uuid": 2}), encoding="utf-8")

    resumed = await probe.resume(session.session_id)
    info = await resumed.info()
    assert info["context_stats"]["message_count"] == len(
        probe.history(resumed).messages()
    ), info

    # 恢复后 aux 已被删（加载期丢弃），且链上没有压缩节点。
    assert probe.history(resumed).aux("pending_compact") is None
    assert not aux_path.exists(), aux_path
    fourth = await resumed.chat("after the corrupt resume")
    assert fourth.data["subtype"] == "success", fourth.data
    context = _streamed(probe, CORRUPT_MODEL)[-1].context()
    assert not any(
        record.get("sender") == "compaction"
        for record in probe.history(resumed).active_chain()
    ), context.describe()
    fresh = await wait_pending(probe, resumed)
    assert fresh_summary in fresh["compact_content"]
    assert probe.requests.count(CORRUPT_MODEL) == 6
    probe.history(resumed).assert_chain_invariants()
    resumed.watch.assert_never("error")


@pytest.mark.probe_env(
    models=[ESTIMATE_MODEL],
    context_window_tokens=100,
    keep_recent_tokens=40,
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_thresholds_fall_back_to_local_estimate_without_usage(
    probe: Probe,
) -> None:
    """一条服务端 usage 都没有时阈值走本地估算，切点 = 整窗（本轮输入除外）。

    WHEN Provider 从不回报 `prompt_tokens`（剧本不带 usage），本地估算在第二轮就
    跨过 early（system + 两条长输入 ≫ 60）
    THEN 后台压缩照常触发，切点是"整窗末端"——`pending.end_uuid` 是**当前输入之前**
    的那条消息（本轮输入的原话留在链上，不当成摘要素材），压缩请求体里因此有前两条
    消息、没有本轮输入；这说明阈值与切点都退回同一份估算口径（不是"没 usage 就不压"）。
    """
    probe.register(
        ESTIMATE_MODEL,
        Turn.of(text="reply one"),
        # 第二轮主调用与后台压缩并发：两者同文本（带 <summary>，对主调用无害）。
        Turn.of(text=SUMMARY_TURN_TEXT),
        Turn.of(text=SUMMARY_TURN_TEXT),
    )
    session = await probe.session(model=ESTIMATE_MODEL)

    first_text = "alpha " + "a" * 300
    second_text = "beta " + "b" * 300
    first = await session.chat(first_text)
    assert first.data["subtype"] == "success", first.data
    second = await session.chat(second_text)
    assert second.data["subtype"] == "success", second.data

    pending = await wait_pending(probe, session)
    messages = probe.history(session).messages()
    assert pending["start_uuid"] == messages[0]["uuid"], (pending, messages[0])
    assert pending["end_uuid"] == messages[1]["uuid"], (pending, messages[1])

    calls = await _wait_non_stream_requests(probe, ESTIMATE_MODEL, count=1)
    body = json.dumps(calls[0].body, ensure_ascii=False)
    assert "alpha" in body, body[:400]
    assert "reply one" in body, body[:400]
    assert "beta" not in body, body[:400]
    # 估算口径下没有服务端 usage 可记：账本不发明 token 数（压缩调用 prompt 为 0）。
    assert any(
        call.get("purpose") == "compact" and call.get("prompt") == 0
        for call in (
            await probe.driver_required.http.request(
                "GET",
                "/api/session/cache",
                params={"session_id": session.session_id, "limit": 50},
            )
        )["calls"]
    ), probe.requests.summary()
    session.watch.assert_never("error")
