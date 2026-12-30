"""`SubscribeRequest.kinds`：订阅时把实时事件流收窄到「我只要什么」。

`wing wait` 只读 `TurnResult`，却曾经订阅整份会话快照 + 整条 token 流
（`reasoning` / `tool_call_stream`），收到后一条条丢掉。现在订阅可以声明两件事：

- `replay`：要不要那份 `sync_session` 快照（直投给这个 client，不经路由表）；
- `kinds`：实时事件（`scope=session`）的 `type` 白名单，在 `EventBus.emit` 选
  收件人时就筛掉——下游连 `wire_dump` + `json.dumps` 都不做。

三个取值各有明确含义，反了就是静默全量 / 静默全丢：

- `kinds` 缺省 / `null` = 全部（老客户端行为逐字不变）；
- `kinds: ["turn_result"]` + `replay: false` = 只要收口通知；
- `kinds: []` = **一个实时事件都不收**（不是「全部」），但订阅关系还在；
- 未知名 → 400，不静默变成「什么都收不到」。
"""

from __future__ import annotations

import pytest
from wing_probe import Driver, DriverHttpError, Probe, ScriptedHTTPError, ToolCall, Turn

NARROW_MODEL = "probe/subscribe-kinds-narrow"
STDIO_FAILURE_MODEL = "probe/subscribe-kinds-stdio-failure"
EMPTY_MODEL = "probe/subscribe-kinds-empty"
UNKNOWN_KIND_MODEL = "probe/subscribe-kinds-unknown"
NOTICE_MODEL = "probe/subscribe-kinds-notice"

SUBSCRIBE = "/api/session/subscribe"


async def subscribe_raw(driver: Driver, session_id: str, /, **body: object) -> None:
    """按协议字面量发一次订阅（`kinds` / `replay` 的键名就是契约本身）。"""
    await driver.http.request(
        "POST",
        SUBSCRIBE,
        body={"session_id": session_id, **body},
        headers={"X-Client-Id": driver.client_id},
    )


@pytest.mark.probe_env(models=[NARROW_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_kinds_whitelist_narrows_the_live_stream(probe: Probe) -> None:
    """`kinds: ["turn_result"]` + `replay: false` 的订阅者只收到收口事件。"""
    probe.register(NARROW_MODEL, Turn.of(thinking="hmm", text="narrowed", chunk=1))
    session = await probe.session(model=NARROW_MODEL)
    sid = session.session_id

    other = await Driver.connect(probe.env)
    try:
        joined = await other.attach(sid, subscribe=False)
        await subscribe_raw(other, sid, replay=False, kinds=["turn_result"])

        result = await session.chat("hi")

        # 收口照旧送达——与全量订阅者看到的是同一条。
        assert (await joined.watch.expect("turn_result")).data == result.data
        # 同一轮里的流式增量（`thinking` → reasoning、`text`）一条都没发给它。
        assert joined.watch.events("reasoning") == []
        assert joined.watch.events("text") == []
        # replay=false：连快照都没要，这条连接上一条 sync_session 都没有。
        assert joined.watch.events("sync_session") == []

        # 对照：全量订阅者（场景 driver 自己的连接）这一轮什么都收到了。
        assert session.watch.events("reasoning")
        assert session.watch.events("text")
    finally:
        await other.close()


@pytest.mark.probe_env(models=[STDIO_FAILURE_MODEL])
@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("stream", "partial"),
    [(False, False), (True, False), (True, True)],
    ids=["text-json", "stream-json", "stream-json-partial"],
)
async def test_stdio_whitelists_route_tool_events_and_failure(
    probe: Probe, stream: bool, partial: bool
) -> None:
    """Route a tool call and subsequent provider failure through each stdio subscription."""
    diagnostic = "scripted upstream failure"
    tool_output = "stdio tool fixture"
    (probe.workspace / "sample.txt").write_text(tool_output, encoding="utf-8")
    probe.register(
        STDIO_FAILURE_MODEL,
        Turn.of(text="previous turn"),
        Turn.of(
            thinking="considering the tool",
            text="reading the file",
            chunk=4,
            tool_calls=[ToolCall("Read", {"path": "sample.txt"}, cut=4)],
        ),
        Turn.of(http_error=ScriptedHTTPError(400, diagnostic)),
    )
    session = await probe.session(model=STDIO_FAILURE_MODEL, tools=["Read"], yolo=True)
    kinds = ["turn_started", "notice", "error", "done", "interrupted", "turn_result"]
    message_kinds = ["assistant_turn", "tool_result_turn"]
    delta_kinds = ["text", "reasoning", "tool_call_stream"]
    if stream:
        kinds.extend(["session_init", *message_kinds])
    if partial:
        kinds.extend(delta_kinds)
    await session.chat("seed history")
    await session.watch.expect("done")

    other = await Driver.connect(probe.env)
    try:
        joined = await other.attach(session.session_id, subscribe=False)
        await subscribe_raw(other, session.session_id, replay=False, kinds=kinds)
        await joined.watch.expect("session_init")

        await session.send("fail this turn")
        await joined.watch.expect("turn_started")
        result = await joined.watch.expect("turn_result")
        assert result.data["is_error"] is True
        assert result.data["subtype"] == "error_during_execution"
        assert any(diagnostic in error for error in result.data["errors"])
        error = await joined.watch.expect("error")
        assert diagnostic in error.data["message"]
        await joined.watch.expect("done")
        joined.watch.assert_never("sync_session")
        for kind in [*message_kinds, *delta_kinds]:
            assert bool(joined.watch.events(kind)) == (kind in kinds), kind
        if stream:
            receipt = joined.watch.events("tool_result_turn")[0]
            assert receipt.data["is_error"] is False
            assert tool_output in receipt.data["content"]
    finally:
        await other.close()


@pytest.mark.probe_env(models=[EMPTY_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_empty_kinds_receives_no_live_event_but_stays_subscribed(
    probe: Probe,
) -> None:
    """`kinds: []` 是一个实时事件都不收——不是「全部」，但订阅关系还在。"""
    probe.register(EMPTY_MODEL, Turn.of(text="silent"))
    session = await probe.session(model=EMPTY_MODEL)
    sid = session.session_id

    other = await Driver.connect(probe.env)
    try:
        silent = await other.attach(sid, subscribe=False)
        await subscribe_raw(other, sid, replay=False, kinds=[])

        result = await session.chat("hi")
        assert result.data["subtype"] == "success"

        # 连 turn_result 都不发：这条连接这一轮一个实时事件都没有。
        await silent.watch.expect_none(("turn_result", "text"), within=0.5)
        assert silent.watch.events("turn_result") == []

        # 但订阅关系没被动过：会话仍被钉住，不许逐出（收窄事件流 ≠ 取消订阅）。
        driver = probe.driver_required
        await driver.http.unsubscribe(sid, driver.client_id)
        with pytest.raises(DriverHttpError) as pinned:
            await driver.http.release_session(sid)
        assert pinned.value.status == 409
        assert "subscribed" in pinned.value.call.response["detail"]
    finally:
        await other.close()


@pytest.mark.probe_env(models=[UNKNOWN_KIND_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_unknown_kind_is_rejected_with_400(probe: Probe) -> None:
    """白名单里的错字是 400——不静默变成「这条订阅什么都收不到」。"""
    probe.register(UNKNOWN_KIND_MODEL, Turn.of(text="rejected"))
    session = await probe.session(model=UNKNOWN_KIND_MODEL)
    sid = session.session_id

    other = await Driver.connect(probe.env)
    try:
        bystander = await other.attach(sid, subscribe=False)
        with pytest.raises(DriverHttpError) as refused:
            await subscribe_raw(other, sid, kinds=["turn_reslt"])

        assert refused.value.status == 400
        assert "turn_reslt" in refused.value.call.response["detail"]

        # 被拒的请求不留半条订阅：这一轮的事件一条也不会发给它。
        await session.chat("hi")
        await bystander.watch.expect_none("turn_result", within=0.5)
    finally:
        await other.close()


@pytest.mark.probe_env(
    models=[NOTICE_MODEL],
    provider_extra={"max_retries": 1, "max_retry_delay": 0},
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_notice_kind_filtering_uses_current_failure_notice(probe: Probe) -> None:
    """A current retry warning still follows the subscriber's `notice` filter."""
    probe.register(
        NOTICE_MODEL,
        Turn.of(http_error=ScriptedHTTPError(503, "temporary upstream failure")),
        Turn.of(text="recovered"),
    )
    session = await probe.session(model=NOTICE_MODEL)
    sid = session.session_id
    with_notice_driver = await Driver.connect(probe.env)
    without_notice_driver = await Driver.connect(probe.env)
    try:
        with_notice = await with_notice_driver.attach(sid, subscribe=False)
        without_notice = await without_notice_driver.attach(sid, subscribe=False)
        await subscribe_raw(
            with_notice_driver, sid, replay=False, kinds=["notice", "turn_result"]
        )
        await subscribe_raw(
            without_notice_driver, sid, replay=False, kinds=["turn_result"]
        )

        result = await session.chat("retry then recover")
        assert result.data["result"] == "recovered"
        notice = await with_notice.watch.expect("notice")
        assert notice.data["level"] == "warning"
        assert notice.data["attempt"] == notice.data["max_attempts"] == 1
        assert (await with_notice.watch.expect("turn_result")).data == result.data
        assert (await without_notice.watch.expect("turn_result")).data == result.data
        without_notice.watch.assert_never("notice")
    finally:
        await with_notice_driver.close()
        await without_notice_driver.close()
