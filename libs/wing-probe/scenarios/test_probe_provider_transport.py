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
- **上游 4xx 是终态**：除 408 / 425 / 429 外的 4xx 一次即抛（不进退避阶梯、不发
  重试 notice），上游 body 原样上报；**5xx 照旧重试**到预算耗尽；
- **重试开关与连接池配置**：``max_retries: 0`` 单次尝试即上报，``max_connections:
  null`` 是合法配置（池形态在 HTTP 面不可观测，只钉接受面）。
"""

from __future__ import annotations

import json
from typing import Any

import pytest
from _session_helpers import midjoin_snapshot

from wing_probe import Probe, ScriptedHTTPError, Turn
from wing_probe.driver import DriverHttpError

OPENAI_MODEL = "probe/transport-openai"
ANTHROPIC_MODEL = "probe/transport-anthropic"
BACKOFF_MODEL = "probe/transport-backoff"
BACKOFF_ANTHROPIC_MODEL = "probe/transport-backoff-anthropic"
TOTAL_TIMEOUT_MODEL = "probe/transport-total-timeout"
EXHAUST_MODEL = "probe/transport-exhaust"
SINGLE_ATTEMPT_MODEL = "probe/transport-single-attempt"
UPSTREAM_500_MODEL = "probe/transport-upstream-500"
UPSTREAM_500_ANTHROPIC_MODEL = "probe/transport-upstream-500-anthropic"
UPSTREAM_400_MODEL = "probe/transport-upstream-400"
UPSTREAM_400_ANTHROPIC_MODEL = "probe/transport-upstream-400-anthropic"

#: 上游 4xx 的 body（短：``ProviderHTTPError`` 只截前 1000 字符进错误文本）。
UPSTREAM_400_BODY = (
    '{"error":{"message":"model not found","type":"invalid_request_error"}}'
)

#: 首块超时（秒）：比流内停顿短，于是"响应头都到不了"。
HEADER_TIMEOUT = 0.2
#: 响应头前的停顿：撑开「请求在飞、头还没到」的窗口（远大于 HEADER_TIMEOUT）。
HOLD = 1.0

ERROR_EVENT = (
    'event: error\ndata: {"type": "error", "error": '
    '{"type": "overloaded_error", "message": "Overloaded"}}\n\n'
)


def protocol_env(**extra: Any) -> dict[str, Any]:
    """``provider_extra``：把协议与旋钮拼成一份 provider 条目覆盖。"""
    return {"protocol": extra.get("protocol", "openai"), **extra}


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
    await session.watch.expect("notice", where={"attempt": 1}, within=10)
    async with midjoin_snapshot(probe, session.session_id) as snapshot:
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
        # 非流式没有分片可断，"慢"只能由响应头之前的等待表达（header_delay）。
        Turn.of(text="<summary>never used</summary>", header_delay=2.0),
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

    压的是「有 ``message_stop``、但权威块数组为空 ⇒ 判无效轮次」这条路径（空轮仍
    走完 ``message_start → message_delta → message_stop``）；「流里根本没有
    ``message_stop``」由 ``test_truncated_tool_stream_retries_and_runs_the_call``
    承担。空轮里首 token 从未出现，usage 的首 token 口径只能用响应头时刻兜底。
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
async def test_retry_disabled_and_unlimited_pool_are_accepted_configs(
    probe: Probe,
) -> None:
    """``max_retries: 0`` 与 ``max_connections: null`` 都是合法配置，轮次照常跑通。

    口径声明：连接池的**形态**（是否真的不传 ``limits=``、keepalive 取多少）在
    HTTP 面不可观测，这里只钉"配置被接受、链路不炸"；池的并发语义由
    ``test_provider_pool_limits.py`` 承担，"只尝试一次"由下一个用例承担。
    """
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


# ── 上游 4xx（终态） ────────────────────────────────────────────


@pytest.mark.parametrize(
    "model",
    [
        pytest.param(
            UPSTREAM_400_MODEL,
            marks=pytest.mark.probe_env(
                models=[UPSTREAM_400_MODEL], provider_extra=protocol_env()
            ),
        ),
        pytest.param(
            UPSTREAM_400_ANTHROPIC_MODEL,
            marks=pytest.mark.probe_env(
                models=[UPSTREAM_400_ANTHROPIC_MODEL],
                provider_extra=protocol_env(protocol="anthropic"),
            ),
        ),
    ],
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_upstream_4xx_is_terminal_and_reported_on_the_first_failure(
    probe: Probe, model: str
) -> None:
    """上游 4xx（model 名写错 / key 过期 / 路径写错）：一发即止，不进退避阶梯。

    与上一个用例（5xx 重试到预算耗尽）成对：4xx 是上游对**请求本身**的终态拒绝，
    重试不会改变结果——只会把报错时间拖成 11 次尝试 / 909 秒。用户必须立刻看见
    上游的说法（body 原样上报），而不是一排「x 秒后重试」的 notice。
    """
    probe.register(model, Turn.of(http_error=ScriptedHTTPError(400, UPSTREAM_400_BODY)))
    session = await probe.session(model=model)

    await session.send("go")
    failure = await session.watch.expect("error", within=30)

    message = json.dumps(failure.data, ensure_ascii=False)
    # 上游 body 原样进 ProviderHTTPError 的错误文本（截前 1000 字符）
    assert "LLM API error 400" in message, failure.data
    assert "model not found" in message, failure.data
    # 一发即止：1 次上游请求（对照 5xx 的 1 + max_retries = 3 次）、0 条重试 notice
    assert probe.requests.count(model) == 1, probe.requests.summary()
    assert session.watch.events("notice") == []
    view = probe.history(session)
    assert [m["role"] for m in view.messages()] == ["user"], view.describe()
