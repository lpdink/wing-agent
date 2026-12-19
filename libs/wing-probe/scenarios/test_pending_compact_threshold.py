"""Early compaction stays pending until a later measurement reaches the apply threshold."""

from __future__ import annotations

import pytest

from _compact_metrics import assert_compaction_delta, compaction_metrics

from wing_probe import Probe, Turn, Usage, wait_pending

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
PENDING_MODEL = "probe/context-pending-wait"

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
    留着、前缀仍是首条原话）；直到组装时最近的 usage 跨过 apply（1200 ≥ 1000）才换入。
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
    metrics_before = await compaction_metrics(probe)
    second = await session.chat("beta")
    assert second.data["subtype"] == "success", second.data

    pending = await wait_pending(probe, session)
    metrics_pending = await compaction_metrics(probe)
    assert_compaction_delta(
        metrics_before,
        metrics_pending,
        mode="auto",
        started=1,
        generation="generated",
        output_format="valid",
    )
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
    metrics_waiting = await compaction_metrics(probe)
    assert_compaction_delta(metrics_pending, metrics_waiting, mode="auto")
    fifth = await session.chat("epsilon")
    assert_compaction_delta(
        metrics_waiting,
        await compaction_metrics(probe),
        mode="auto",
        disposition="applied",
    )
    assert fifth.data["subtype"] == "success", fifth.data
    assert probe.history(session).aux("pending_compact") is None
    applied = [
        request for request in probe.requests_for(PENDING_MODEL) if request.stream
    ][-1].context()
    assert applied.messages[0].content == pending["compact_content"], applied.describe()
    probe.history(session).assert_chain_invariants()
    session.watch.assert_never("error")
