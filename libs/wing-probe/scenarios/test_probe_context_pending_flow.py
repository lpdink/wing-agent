"""排队输入的取用时机、pending 压缩的换入时机、空闲逐出的开关。

三条都是"什么时候动状态"的时序契约，共用一条原则：**排队的东西不丢、待生效的东西
只在阈值到了才换入、开关关掉就真的不扫**。

| 场景 | 契约 |
|---|---|
| `test_steer_input_is_requeued_at_the_max_turns_boundary` | 轮次预算用尽（`max_turns=1`）时到达的输入被**放回队首**：本轮照常收尾，紧接着它驱动下一轮（`user_message_queued` → `turn_result` → 新的 `turn_started` + `user_message_committed`），`user_messages_dropped` 不为它出现 |
| `test_pending_compact_waits_for_the_apply_threshold` | early 触发产出的 pending 在 apply 阈值未到时**不换入**：请求仍是被摘要前的完整窗口、aux 里 pending 原样留着；两轮都在阈值之下后，第三轮才换入 |
| `test_disabled_eviction_keeps_sessions_materialized` | `sessions.eviction.enabled=false` 时巡检不逐出（会话保持 `idle`）；**热重载打开**后同一个空闲会话按 TTL 被逐出（`inactive`） |
"""

from __future__ import annotations

import asyncio
import time
from typing import Any

import pytest

from wing_probe import Probe, ToolCall, Turn, Usage, wait_pending

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
STEER_MODEL = "probe/context-steer-requeue"
PENDING_MODEL = "probe/context-pending-wait"
EVICT_MODEL = "probe/context-evict-switch"

#: 压缩双阈值（模型声明）：early = 1000 − 400 = 600，apply = 1000。
CONTEXT_WINDOW = 1000
KEEP_RECENT = 400

SUMMARY_TEXT = "Task: keep going."


def _usage(prompt: int) -> Usage:
    """一轮的服务端口径。"""
    return Usage(prompt_tokens=prompt, completion_tokens=5)


def _summary_turn(prompt: int) -> Turn:
    """压缩调用 / 主调用共用的一轮（带标签，谁消费都无害）。"""
    return Turn.of(text=f"<summary>{SUMMARY_TEXT}</summary>", usage=_usage(prompt))


@pytest.mark.probe_env(models=[STEER_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_steer_input_is_requeued_at_the_max_turns_boundary(probe: Probe) -> None:
    """轮次预算用尽时到达的输入被放回队首，下一轮取用（不丢、不重复）。

    WHEN `max_turns=1` 的会话里模型发起一次耗时工具调用，工具执行期间投递一条消息
    THEN 本轮不再调用模型（预算已尽）→ 那条消息被**放回队首**：本轮以
    `error_max_turns` 收尾，紧接着新的 `turn_started`，它的 `origin_request_ids` 里就是那条消息；
    第二轮请求的上下文末尾就是这条输入；`user_messages_dropped` 从未为它出现。
    """
    probe.register(
        STEER_MODEL,
        Turn.of(
            tool_calls=[ToolCall("Bash", {"command": "sleep 0.4"})], usage=_usage(0)
        ),
        Turn.of(text="second turn reply", usage=_usage(900)),
    )
    session = await probe.session(model=STEER_MODEL, max_turns=1, yolo=True)

    await session.send("begin")
    await session.watch.expect("tool_call", within=20.0)
    steer_id = await session.send("keep this input")

    first_result = await session.watch.expect("turn_result", within=30.0)
    # 预算用尽的那一轮以 `error_max_turns` 收尾（不是 success）——这不是失败，
    # 而是"这一轮不再调用模型"的对外说法。
    assert first_result.data["subtype"] == "error_max_turns", first_result.data

    # 放回队首的那条输入驱动了下一轮（同一 request id 出现在 committed 里）。
    queued = session.watch.events(type="user_message_queued")
    assert any(event.data.get("origin_request_id") == steer_id for event in queued), [
        event.raw for event in queued
    ]
    second_started = await session.watch.expect("turn_started", within=30.0)
    assert second_started.index > first_result.index, second_started.raw
    committed = session.watch.events(type="user_message_committed")
    assert any(
        steer_id in (event.data.get("origin_request_ids") or []) for event in committed
    ), [event.raw for event in committed]
    second_result = await session.watch.expect("turn_result", within=30.0)
    assert second_result.data["subtype"] == "success", second_result.data
    session.watch.assert_never("user_messages_dropped")

    # 第二轮请求：输入进上下文（一次，不是两次）。
    contexts = [
        request for request in probe.requests_for(STEER_MODEL) if request.stream
    ]
    assert len(contexts) == 2, probe.requests.summary()
    context = contexts[1].context()
    assert context.texts("user")[-1] == "keep this input", context.describe()
    assert context.texts("user").count("keep this input") == 1, context.describe()

    history = probe.history(session)
    history.assert_chain_invariants()
    history.assert_tool_pairing()


@pytest.mark.probe_env(
    models=[PENDING_MODEL],
    context_window_tokens=CONTEXT_WINDOW,
    keep_recent_tokens=KEEP_RECENT,
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_pending_compact_waits_for_the_apply_threshold(probe: Probe) -> None:
    """pending 在 apply 阈值未到时不换入：窗口原样、aux 仍在，之后才换入。

    WHEN 第二轮组装跨过 early 阈值（700 ≥ 600）但离 apply（1000）还远，后台压缩
    因此产出 pending；此后两轮的服务端 usage 分别只有 700 / 800
    THEN 这两轮的请求仍是**被摘要前的完整窗口**（链上零变更、aux 里 pending 原样
    留着、前缀仍是首条原话）；直到某轮组装时上一条测量跨过 apply（1200 ≥ 1000）
    才换入——"待生效"与"已生效"之间隔着一次**新的**测量，而不是触发那一次。
    """
    probe.register(
        PENDING_MODEL,
        Turn.of(text="reply one", usage=_usage(700)),
        # 第二轮主调用与后台压缩并发：两者同文本（带 <summary>，对主调用无害）。
        _summary_turn(700),
        _summary_turn(700),
        Turn.of(text="reply three", usage=_usage(800)),
        Turn.of(text="reply four", usage=_usage(1200)),
        Turn.of(text="reply five", usage=_usage(1500)),
    )
    session = await probe.session(model=PENDING_MODEL)

    first = await session.chat("alpha")
    assert first.data["subtype"] == "success", first.data
    second = await session.chat("beta")
    assert second.data["subtype"] == "success", second.data

    pending = await wait_pending(probe, session)
    chain_before = [record["uuid"] for record in probe.history(session).active_chain()]

    # 度量 700 跨不过 apply：这一轮沿用旧窗口。
    third = await session.chat("gamma")
    assert third.data["subtype"] == "success", third.data
    assert probe.history(session).aux("pending_compact") == pending, (
        "pending 必须原样留到 apply 阈值到达"
    )
    assert [record["uuid"] for record in probe.history(session).active_chain()][
        : len(chain_before)
    ] == chain_before
    contexts = [
        request for request in probe.requests_for(PENDING_MODEL) if request.stream
    ]
    unapplied = contexts[-1].context()
    assert unapplied.messages[0].content == "alpha", unapplied.describe()
    assert all(
        not (message.content or "").startswith("[Compact]")
        for message in unapplied.messages
    ), unapplied.describe()

    # 再一轮：这次度量是 800，仍跨不过 apply。
    fourth = await session.chat("delta")
    assert fourth.data["subtype"] == "success", fourth.data
    assert probe.history(session).aux("pending_compact") == pending, (
        "apply 判据必须用触发之后、换入之前的最后一次测量"
    )

    # 跨过 apply（1200 ≥ 1000 → 下一轮组装时换入）。
    fifth = await session.chat("epsilon")
    assert fifth.data["subtype"] == "success", fifth.data
    assert probe.history(session).aux("pending_compact") is None
    applied = [
        request for request in probe.requests_for(PENDING_MODEL) if request.stream
    ][-1].context()
    assert applied.messages[0].content == pending["compact_content"], applied.describe()
    probe.history(session).assert_chain_invariants()
    session.watch.assert_never("error")


@pytest.mark.probe_env(
    models=[EVICT_MODEL],
    sessions={
        "eviction": {
            "enabled": False,
            "idle_ttl_seconds": 1.0,
            "sweep_interval_seconds": 0.4,
        }
    },
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_disabled_eviction_keeps_sessions_materialized(probe: Probe) -> None:
    """逐出开关：关着就不扫（会话保持 idle），热重载打开后按 TTL 逐出。

    WHEN `sessions.eviction.enabled=false` + TTL 1s：把会话从订阅表里摘掉，等过两个
    巡检周期
    THEN 会话仍在内存（`/api/session/list` 的 status 是 `idle`，不是 `inactive`）；
    经 Setting API 打开开关（HOT）后，同一个空闲会话在下几个周期内变成 `inactive`
    ——开关真的在这条路径上。
    """
    probe.register(
        EVICT_MODEL,
        Turn.of(text="reply one", usage=_usage(1000)),
    )
    session = await probe.session(model=EVICT_MODEL)
    http = probe.driver_required.http
    first = await session.chat("alpha")
    assert first.data["subtype"] == "success", first.data

    # 退订：逐出的三条判据里"无订阅"这一条必须先成立。
    await http.request(
        "POST",
        "/api/session/unsubscribe",
        body={"session_id": session.session_id},
        headers={"X-Client-Id": probe.driver_required.client_id},
    )

    deadline = time.monotonic() + 2.0
    while time.monotonic() < deadline:
        assert await _status(http, session.session_id) == "idle", (
            "逐出关闭时会话不得被回收"
        )
        await asyncio.sleep(0.2)

    current = await http.request("GET", "/api/settings/get")
    document = current["values"]
    document.setdefault("sessions", {}).setdefault("eviction", {})["enabled"] = True
    receipt = await http.request(
        "POST",
        "/api/settings/set",
        body={"base": current["fingerprint"], "document": document},
    )
    assert receipt["ok"] is True, receipt
    assert "sessions.eviction.enabled" in receipt["changed"], receipt["changed"]

    deadline = time.monotonic() + 20.0
    observed = None
    while time.monotonic() < deadline:
        observed = await _status(http, session.session_id)
        if observed == "inactive":
            break
        await asyncio.sleep(0.2)
    assert observed == "inactive", f"打开开关后仍未被逐出：status={observed}"


async def _status(http: Any, session_id: str) -> str | None:
    """`/api/session/list` 里该会话的 status（逐出与否的唯一外部观测面）。"""
    listing = await http.list_sessions()
    rows = [row for row in listing.get("sessions", []) if row.get("id") == session_id]
    assert rows, listing
    return rows[0].get("status")
