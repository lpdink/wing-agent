"""共享传输面（HTTP / SSE / 重试）在两套协议上的整机行为。

被守的契约（假 Provider 扮演"坏上游"，全部经公开 HTTP / WS 断言）：

- **SSE 噪声不打断流**：注释行（keep-alive）、非 JSON 载荷、无冒号行、未知事件类型
  一律跳过——正文完整、不重试、无错误事件；
- **首块（响应头）超时**：``timeout_first_chunk`` 到点即失败并重试，重试提示可见
  （``notice`` 的 attempt / max_attempts 跟随 provider 配置），重试耗尽后整轮上报
  ``error``；**退避期间**中途加入的订阅者拿到 ``working`` 与空的内容投影（不崩、
  不假报内容）；
- **流中 error 事件**（Anthropic）：抛错触发重试，截断轮次绝不作为成功轮提交；
- **非流式总超时**：``timeout_total`` 到点即失败，压缩不半提交（链零变更）；
- **无效轮次的重试预算**：持续空响应最终上报错误，不是无限重试；
- **重试开关与连接池**：``max_retries: 0`` 单次尝试即上报，``max_connections: null``
  沿用 httpx 默认池（不写死 connections/keepalive 口径）。
"""

from __future__ import annotations

import asyncio
import json
from collections.abc import AsyncGenerator
from contextlib import asynccontextmanager
from typing import Any

import pytest

from wing_probe import Driver, Probe, Turn
from wing_probe.driver import DriverHttpError

OPENAI_MODEL = "probe/transport-openai"
ANTHROPIC_MODEL = "probe/transport-anthropic"
TIMEOUT_MODEL = "probe/transport-timeout"
BACKOFF_MODEL = "probe/transport-backoff"
BACKOFF_ANTHROPIC_MODEL = "probe/transport-backoff-anthropic"
TOTAL_TIMEOUT_MODEL = "probe/transport-total-timeout"
EXHAUST_MODEL = "probe/transport-exhaust"
SINGLE_ATTEMPT_MODEL = "probe/transport-single-attempt"
UPSTREAM_500_MODEL = "probe/transport-upstream-500"
UPSTREAM_500_ANTHROPIC_MODEL = "probe/transport-upstream-500-anthropic"

#: 首块超时（秒）：比流内停顿短，于是"响应头都到不了"。
HEADER_TIMEOUT = 0.2
#: 响应头前的停顿：撑开「请求在飞、头还没到」的窗口（远大于 HEADER_TIMEOUT）。
HOLD = 5.0
#: 退避窗口里的定位点（HEADER_TIMEOUT 之后、首次重试之前，两侧都有余量）。
BACKOFF_SAMPLE_DELAY = 0.5

ERROR_EVENT = (
    'event: error\ndata: {"type": "error", "error": '
    '{"type": "overloaded_error", "message": "Overloaded"}}\n\n'
)


def protocol_env(**extra: Any) -> dict[str, Any]:
    """``provider_extra``：把协议与旋钮拼成一份 provider 条目覆盖。"""
    return {"protocol": extra.pop("protocol", "openai"), **extra}


@asynccontextmanager
async def midjoin(
    probe: Probe, session_id: str
) -> AsyncGenerator[dict[str, Any], None]:
    """第二个 client 中途订阅，产出它收到的 ``sync_session`` 快照。"""
    other = await Driver.connect(probe.env)
    try:
        joined = await other.attach(session_id)
        sync = await joined.watch.expect("sync_session", within=5.0)
        yield dict(sync.data)
    finally:
        await other.close()


# ── SSE 噪声 ────────────────────────────────────────────────────

NOISE = (
    ": keep-alive ping\n\n",  # 注释行
    "data: {not json at all\n\n",  # 非 JSON 载荷
    "data\n\n",  # 无冒号行（字段名无值）
    'id: 42\nretry: 100\ndata: {"type": "unknown_event"}\n\n',  # 未知类型 + 无关字段
)


@pytest.mark.parametrize(
    "protocol",
    [
        pytest.param(
            "openai",
            marks=pytest.mark.probe_env(
                models=[OPENAI_MODEL], provider_extra=protocol_env()
            ),
        ),
        pytest.param(
            "anthropic",
            marks=pytest.mark.probe_env(
                models=[ANTHROPIC_MODEL],
                provider_extra=protocol_env(protocol="anthropic"),
            ),
        ),
    ],
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_sse_noise_frames_are_skipped_without_failing_the_turn(
    probe: Probe, protocol: str
) -> None:
    """注释行 / 非 JSON / 无冒号行 / 未知事件类型：全部跳过，正文完整且不重试。"""
    model = OPENAI_MODEL if protocol == "openai" else ANTHROPIC_MODEL
    probe.register(model, Turn.of(text="clean answer", noise=NOISE))
    session = await probe.session(model=model)

    result = await session.chat("go")

    assert result.data["subtype"] == "success", result.data
    assert result.data["result"] == "clean answer", result.data
    session.watch.assert_never("error")
    # 噪声不触发重试：只有一次上游请求（剧本也只有一轮，多一次就是 5xx）。
    assert probe.requests.count(model) == 1, probe.requests.summary()
    # 噪声不进上下文：落盘只有正文
    view = probe.history(session)
    assert [message["role"] for message in view.messages()] == ["user", "assistant"]
    assert view.messages()[1]["content"] == "clean answer"


# ── 流中 error 事件（Anthropic 协议） ────────────────────────────


@pytest.mark.probe_env(
    models=[ANTHROPIC_MODEL], provider_extra=protocol_env(protocol="anthropic")
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_stream_error_event_is_retried_then_succeeds(probe: Probe) -> None:
    """流中 ``error`` 事件 → 抛错 → 重试成功；重试提示可见，截断轮不落链。"""
    probe.register(
        ANTHROPIC_MODEL,
        # ① 流在正文之前就报 overloaded（error 事件）——整轮作废。
        Turn.of(text="never committed", noise=(ERROR_EVENT,)),
        # ② 重试成功。
        Turn.of(text="recovered"),
    )
    session = await probe.session(model=ANTHROPIC_MODEL)

    result = await session.chat("go")

    assert result.data["result"] == "recovered", result.data
    session.watch.assert_never("error")
    notices = session.watch.events("notice")
    assert len(notices) == 1, [event.type for event in session.timeline.all()]
    assert notices[0].data["attempt"] == 1, notices[0].data
    assert notices[0].data["max_attempts"] == 2, notices[0].data
    assert probe.requests.count(ANTHROPIC_MODEL) == 2, probe.requests.summary()

    view = probe.history(session)
    assert [message["role"] for message in view.messages()] == ["user", "assistant"]
    assert view.messages()[1]["content"] == "recovered"
    # 重试请求的上下文与首轮一致（被中断的流没有留下任何消息）
    assert (
        probe.request(ANTHROPIC_MODEL, 1).body["messages"]
        == (probe.request(ANTHROPIC_MODEL, 0).body["messages"])
    )


# ── 首块（响应头）超时 ───────────────────────────────────────────


@pytest.mark.parametrize(
    "model",
    [
        pytest.param(
            BACKOFF_MODEL,
            marks=pytest.mark.probe_env(
                models=[BACKOFF_MODEL],
                provider_extra=protocol_env(
                    timeout_first_chunk=HEADER_TIMEOUT,
                    max_retry_delay=1.0,
                ),
            ),
        ),
        pytest.param(
            BACKOFF_ANTHROPIC_MODEL,
            marks=pytest.mark.probe_env(
                models=[BACKOFF_ANTHROPIC_MODEL],
                provider_extra=protocol_env(
                    protocol="anthropic",
                    timeout_first_chunk=HEADER_TIMEOUT,
                    max_retry_delay=1.0,
                ),
            ),
        ),
    ],
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_header_timeout_retries_then_reports_the_failure(
    probe: Probe, model: str
) -> None:
    """响应头不到：退避期间中途加入看到 ``working`` + 空投影；三次尝试后上报错误。"""
    # 三轮都在响应头之前停顿：每次尝试都会撞上首块超时。
    probe.register(model, *(Turn.of(text="late", header_delay=HOLD) for _ in range(3)))
    session = await probe.session(model=model)

    await session.send("go")
    await session.watch.expect("turn_started", within=10)
    # 定位到**退避窗口**（首块超时之后、下一次尝试之前）：用"上游只收到一次请求"
    # 与 status=working 共同证明此刻确实在两个尝试之间。窗口约 1s（首块超时 0.2s
    # 之后到首次重试），这里取 0.5s——两侧都有余量。
    await asyncio.sleep(BACKOFF_SAMPLE_DELAY)
    async with midjoin(probe, session.session_id) as snapshot:
        assert probe.requests.count(model) == 1, probe.requests.summary()
        assert snapshot["status"] == "working", snapshot
        # 空投影：没有已生成内容、没有未终结调用（wire 省略空值）
        assert snapshot.get("uncommitted") is None, snapshot
        assert snapshot.get("uncommitted_tools") in (None, []), snapshot
        # 链上只有已提交的用户消息，没有任何 assistant 轮
        assert [m["role"] for m in snapshot["messages"]] == ["user"], snapshot

    failure = await session.watch.expect("error", within=30)
    message = json.dumps(failure.data, ensure_ascii=False)
    assert "timeout" in message.lower(), failure.data
    # 一次逻辑调用的剧本消费上界 = 1 + max_retries(=2)
    assert probe.requests.count(model) == 3, probe.requests.summary()
    notices = session.watch.events("notice")
    assert [notice.data["attempt"] for notice in notices] == [1, 2], [
        notice.data for notice in notices
    ]


# ── 非流式总超时（压缩调用） ─────────────────────────────────────


@pytest.mark.probe_env(
    models=[TOTAL_TIMEOUT_MODEL],
    provider_extra=protocol_env(
        protocol="anthropic",
        timeout_total=1.0,
        max_retries=0,
    ),
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_non_streaming_call_times_out_and_leaves_the_chain_untouched(
    probe: Probe,
) -> None:
    """``timeout_total`` 到点即失败（不等上游吐字），压缩不半提交。"""
    probe.register(
        TOTAL_TIMEOUT_MODEL,
        Turn.of(text="reply one"),
        # 压缩调用（非流式）：上游 2s 后才应答，超过 timeout_total=1s。
        Turn.of(text="<summary>never used</summary>", first_delay=2.0),
    )
    session = await probe.session(model=TOTAL_TIMEOUT_MODEL)
    await session.chat("alpha")
    before = probe.history(session).describe()

    with pytest.raises(DriverHttpError) as failure:
        await session.compact()

    assert failure.value.status >= 400, failure.value
    assert "timeout" in json.dumps(failure.value.call.response).lower(), failure.value
    session.watch.assert_never("compact_done")
    assert probe.history(session).describe() == before
    # 单次尝试（max_retries=0）：chat 一次 + 压缩一次
    assert probe.requests.count(TOTAL_TIMEOUT_MODEL) == 2, probe.requests.summary()


# ── 无效轮次的重试预算耗尽 ──────────────────────────────────────


@pytest.mark.probe_env(
    models=[EXHAUST_MODEL], provider_extra=protocol_env(protocol="anthropic")
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_invalid_generation_exhausts_the_generation_retry_budget(
    probe: Probe,
) -> None:
    """持续空响应：重试预算（max_retries=2）用尽后整轮上报错误，不无限重试。

    Anthropic 协议的"空响应"是没有 ``message_stop`` 的空流：首 token 从未出现，
    一个轮次里连 usage 的时间口径都只能用响应头时刻兜底。
    """
    probe.register(EXHAUST_MODEL, *(Turn.of() for _ in range(3)))
    session = await probe.session(model=EXHAUST_MODEL)

    await session.send("go")
    failure = await session.watch.expect("error", within=30)
    assert "invalid" in json.dumps(failure.data, ensure_ascii=False).lower(), (
        failure.data
    )
    # 轮有效性重试的预算与 provider 重试彼此独立：3 次尝试（1 + 2）
    assert probe.requests.count(EXHAUST_MODEL) == 3, probe.requests.summary()
    notices = session.watch.events("notice")
    assert len(notices) == 2, [notice.data for notice in notices]
    # 空轮不落链：链上只有用户消息
    view = probe.history(session)
    assert [message["role"] for message in view.messages()] == ["user"], view.describe()


# ── 重试开关 + 连接池默认口径 ───────────────────────────────────


@pytest.mark.probe_env(
    models=[SINGLE_ATTEMPT_MODEL],
    provider_extra=protocol_env(
        protocol="anthropic",
        max_retries=0,
        max_connections=None,
    ),
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_single_attempt_and_default_pool_still_run_a_turn(probe: Probe) -> None:
    """``max_retries: 0`` 只尝试一次就上报；``max_connections: null`` 走默认池。"""
    probe.register(SINGLE_ATTEMPT_MODEL, Turn.of(text="one shot"))
    session = await probe.session(model=SINGLE_ATTEMPT_MODEL)

    result = await session.chat("go")

    assert result.data["result"] == "one shot", result.data
    assert probe.requests.count(SINGLE_ATTEMPT_MODEL) == 1, probe.requests.summary()
    session.watch.assert_never("error")


@pytest.mark.probe_env(
    models=[SINGLE_ATTEMPT_MODEL],
    provider_extra=protocol_env(
        protocol="anthropic",
        max_retries=0,
    ),
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_disabled_retries_report_the_first_failure(probe: Probe) -> None:
    """重试关闭时流中错误立刻上报（不消费第二轮剧本）。"""
    probe.register(
        SINGLE_ATTEMPT_MODEL,
        Turn.of(text="doomed", noise=(ERROR_EVENT,)),
        Turn.of(text="must not be reached"),
    )
    session = await probe.session(model=SINGLE_ATTEMPT_MODEL)

    await session.send("go")
    failure = await session.watch.expect("error", within=30)

    assert "overloaded" in json.dumps(failure.data, ensure_ascii=False).lower(), (
        failure.data
    )
    assert probe.requests.count(SINGLE_ATTEMPT_MODEL) == 1, probe.requests.summary()
    assert session.watch.events("notice") == []


# ── 上游 5xx ────────────────────────────────────────────────────


@pytest.mark.parametrize(
    "model",
    [
        pytest.param(
            UPSTREAM_500_MODEL,
            marks=pytest.mark.probe_env(
                models=[UPSTREAM_500_MODEL], provider_extra=protocol_env()
            ),
        ),
        pytest.param(
            UPSTREAM_500_ANTHROPIC_MODEL,
            marks=pytest.mark.probe_env(
                models=[UPSTREAM_500_ANTHROPIC_MODEL],
                provider_extra=protocol_env(protocol="anthropic"),
            ),
        ),
    ],
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_upstream_http_error_is_retried_then_reported_with_its_body(
    probe: Probe, model: str
) -> None:
    """上游 5xx（没有剧本 = 每次请求 500）：传输层重试到预算耗尽，错误里带上游报告。

    错误文本必须能让用户看出"是上游"，而不是一句无上下文的 500——上游 body 的
    片段（这里是剧本未注册的可读报告）必须出现在上报的错误里。
    """
    session = await probe.session(model=model)

    await session.send("go")
    failure = await session.watch.expect("error", within=30)

    message = json.dumps(failure.data, ensure_ascii=False)
    assert model in message, failure.data
    assert "500" in message, failure.data
    # 一次逻辑调用的剧本消费上界 = 1 + max_retries(=2)
    assert probe.requests.count(model) == 3, probe.requests.summary()
    view = probe.history(session)
    assert [m["role"] for m in view.messages()] == ["user"], view.describe()
