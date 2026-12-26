"""旁路调用（`/btw`）的端到端红线：真网关 + 假 Provider，只走公开 HTTP / WS。

设计稿的两条不变量就是本文件的两组断言：

- **I1 前缀保真**：旁路请求体与主调用**只在 messages 尾部多一条**——system / tools /
  model / stream / 缓存亲和键全部相同。命中主调用写下的 KV 前缀是构造出来的，不是运气。
- **I2 零痕迹**：不进链、不进 metadata、不改 usage / turn 计数 / status、不执行工具。
  机制只产生一个返回值 + 瞬态广播事件 + 一行诊断账本。

另加三条可观测性红线：**飞行中可用**（主 turn 被假 Provider 卡住时旁路照常完成）、
**失败可见**（5xx / 空流 / 被打断都留下 `aside_failed` + HTTP 错误，绝不静默空答案）、
**缓存可归因**（账本出现 `purpose=aside:btw` 的行，且不毒化下一次主调用的归因）。

口径说明（为什么前缀断言前要做一次规范化）：probe 配置开着 ``explicit_cache_mode``，
provider 会给**本次请求最后一条消息**挂缓存断点标记（``cache_control``），并把它的
``content`` 从字符串归一成块数组（标记只能挂在块上）。这两件事都取决于「这条消息是不是
最后一条」——每轮都在移动位置，是协议行为而不是内容差异（缓存账本自己也把标记从段 hash
里剔除）。所以比较前把两边过同一个 ``_canonical_messages``：剥掉 ``cache_control``、
把字符串 content 归一成单 text 块。规范化之后逐字段相等，才说明 token 序列相同。
"""

from __future__ import annotations

import asyncio
import json
from collections.abc import Mapping, Sequence
from typing import Any

import pytest
from _metrics_helpers import scrape_metrics

from wing_probe import HistoryView, Probe, Turn, Usage, read_only_connect
from wing_probe.driver import DriverHttpError
from wing_probe.provider.script import ToolCall

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
PREFIX_MODEL = "probe/aside-prefix"
INFLIGHT_MODEL = "probe/aside-inflight"
TOOLS_MODEL = "probe/aside-tools"
EMPTY_MODEL = "probe/aside-empty"
EXHAUSTED_MODEL = "probe/aside-exhausted"
CACHE_MODEL = "probe/aside-cache"
CONCURRENT_MODEL = "probe/aside-concurrent"
SLOW_MODEL = "probe/aside-slow"

#: 事件序里的旁路簇（顺序断言用）。
ASIDE_TYPES = ("aside_started", "aside_delta", "aside_done", "aside_failed")

#: 旁路剧本里的 reasoning 原文（`aside_delta.kind=reasoning` 的对账目标）。
ASIDE_THINKING = "the build is red because the cache is stale"

#: 旁路绝不该触发的 turn 机器事件（"零痕迹"的广播面）。
TURN_TYPES = (
    "turn_started",
    "turn_result",
    "done",
    "assistant_turn",
    "llm_call_metrics",
    "tool_call",
    "tool_call_result",
    "tool_result_turn",
    "user_message_committed",
)


# ── 剧本与对账工具 ────────────────────────────────────────────────────────


def _turn(
    text: str, prompt: int, *, cached: int = 0, thinking: str | None = None
) -> Turn:
    """一轮剧本：正文 + 给定 usage（`cached` 就是 provider 报的实际命中）。

    `thinking` 让这一轮先流一段 reasoning（`aside_delta.kind=reasoning` 的来源）。
    """
    return Turn.of(
        thinking=thinking,
        text=text,
        usage=Usage(prompt_tokens=prompt, completion_tokens=5, cached_tokens=cached),
    )


def _fingerprint(view: HistoryView) -> list[str]:
    """会话落盘指纹（零变更红线用）：逐条记录逐字段 + metadata 全文。

    metadata 也要看：M3 声称「改 usage / turn 计数 / status」都不该发生，而 usage 与
    turn 字段住在 ``metadata.json``——只比链的话，把这些数字漏进 metadata 的实现照样绿。
    """
    return [
        json.dumps(record, ensure_ascii=False, sort_keys=True)
        for record in view.records
    ] + [json.dumps(view.metadata(), ensure_ascii=False, sort_keys=True)]


def _strip_cache_control(value: Any) -> Any:
    """递归剥掉协议的缓存断点标记（``cache_control``）。

    它由 provider 打在**本次请求最后一条消息**上（``explicit_cache_mode``），每轮移动
    位置——是断点而不是内容。缓存账本同样把它从 history 段 hash 里剔除。
    """
    if isinstance(value, Mapping):
        return {
            key: _strip_cache_control(item)
            for key, item in value.items()
            if key != "cache_control"
        }
    if isinstance(value, list):
        return [_strip_cache_control(item) for item in value]
    return value


def _messages(body: Mapping[str, Any]) -> list[Any]:
    messages = body.get("messages")
    assert isinstance(messages, list), body
    return messages


def _body_without_messages(body: Mapping[str, Any]) -> dict[str, Any]:
    return {key: value for key, value in body.items() if key != "messages"}


def _canonical_messages(messages: Sequence[Any]) -> list[Any]:
    """messages 的规范化投影（同一套变换作用在两侧，见文件头的口径说明）。"""
    canonical: list[Any] = []
    for message in messages:
        stripped = _strip_cache_control(message)
        if isinstance(stripped, Mapping) and isinstance(stripped.get("content"), str):
            stripped = {
                **stripped,
                "content": [{"type": "text", "text": stripped["content"]}],
            }
        canonical.append(stripped)
    return canonical


def _cache_control_positions(messages: Sequence[Any]) -> list[int]:
    """带缓存断点标记（``cache_control``）的消息下标。

    `explicit_cache_mode` 下断点恒落在**本次请求最后一条消息**上；规范化比较会把这个
    标记剥掉，所以这里单独钉一次「落点正确」（否则旁路请求完全不打标记也会绿）。
    """
    positions: list[int] = []
    for index, message in enumerate(messages):
        if not isinstance(message, Mapping):
            continue
        parts = message.get("content")
        blocks = parts if isinstance(parts, list) else [parts]
        if any(
            isinstance(block, Mapping) and "cache_control" in block for block in blocks
        ):
            positions.append(index)
    return positions


def _flatten(content: Any) -> str:
    """消息 content 的文本投影（字符串形态 + 块数组形态都吃）。"""
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        parts: list[str] = []
        for part in content:
            if isinstance(part, Mapping):
                text = part.get("text")
                if isinstance(text, str):
                    parts.append(text)
        return "\n".join(parts)
    return ""


async def _chat(session: Any, text: str) -> None:
    """发一条消息并等整轮收口（``turn_result`` 之后还有 ``done``）。

    「只见过旁路帧」这类断言从游标起算，游标必须落在上一轮完全收口之后。
    """
    await session.chat(text)
    await session.watch.expect("done", within=15)


def _aside_events(session: Any, since: int = 0) -> list[Any]:
    """``since`` 之后的旁路事件（按到达顺序）。"""
    return session.timeline.events(ASIDE_TYPES, since=since)


def _types_since(session: Any, since: int) -> list[str]:
    return [event.type for event in session.timeline.events(since=since)]


async def _ledger(probe: Probe, session_id: str) -> dict[str, Any]:
    """`GET /api/session/cache`（全量 calls）——本文件唯一的账本读取口。"""
    payload = await probe.driver_required.http.request(
        "GET", "/api/session/cache", params={"session_id": session_id, "limit": 200}
    )
    assert isinstance(payload, dict), payload
    return payload


def _head_fp(probe: Probe, session_id: str) -> str | None:
    conn = read_only_connect(probe.env.wing_home / "core" / "wing.db")
    try:
        row = conn.execute(
            "SELECT fp FROM cache_head WHERE session_id = ?", (session_id,)
        ).fetchone()
    finally:
        conn.close()
    return None if row is None else row["fp"]


# ── 1. 前缀保真 + 零痕迹 + 事件序 ─────────────────────────────────────────


@pytest.mark.probe_env(models=[PREFIX_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_aside_reuses_the_main_request_prefix(probe: Probe) -> None:
    """I1 + I2：旁路请求体与主调用只在尾部多一条，且会话零痕迹。

    WHY：这是整套机制的地基。前缀一旦漂移（system 被加一段、tools 被裁、thinking 被
    关），旁路就不再命中主调用写下的 KV 缓存——而"命中"是它存在的理由。断言逐项对账
    留档请求体，而不是相信实现。
    """
    probe.register(
        PREFIX_MODEL,
        _turn("reply one", 1000),
        # 旁路这一轮带 reasoning：卡片在答案到达前只显示最近两行思考（设计稿 §4.8）。
        _turn("aside answer", 1200, cached=1000, thinking=ASIDE_THINKING),
        _turn("reply two", 1400, cached=1200),
    )
    session = await probe.session(model=PREFIX_MODEL)
    await _chat(session, "alpha")

    before = _fingerprint(probe.history(session))
    cursor = session.watch.cursor

    response = await session.aside("why is the build red?", request_id="aside-prefix")
    after = _fingerprint(probe.history(session))
    # HTTP 返回和 WS 消费独立，收到终局帧后再读取这一轮的事件。
    await session.watch.expect(
        "aside_done", where={"request_id": "aside-prefix"}, within=15
    )
    observed = _types_since(session, cursor)

    main_first = probe.request(PREFIX_MODEL, 0).body
    aside_body = probe.request(PREFIX_MODEL, 1).body

    assert response["ok"] is True and response["request_id"] == "aside-prefix"
    assert response["content"] == "aside answer"

    # ① body 的其余字段逐字段相同（model / tools / stream / 缓存亲和键 / 开关…）
    assert _body_without_messages(aside_body) == _body_without_messages(main_first)
    assert aside_body["tools"] == main_first["tools"], "工具声明是前缀身份的一部分"
    assert aside_body["prompt_cache_key"] == main_first["prompt_cache_key"]

    # ② 主调用的 messages 是旁路 messages 的严格前缀
    main_prefix = _messages(main_first)
    aside_messages = _messages(aside_body)
    assert len(aside_messages) > len(main_prefix), "旁路必须多出至少一条"
    assert _canonical_messages(aside_messages[: len(main_prefix)]) == (
        _canonical_messages(main_prefix)
    )

    # ③ 缓存断点标记仍在**最后一条消息**上（规范化剥离之前先钉住真实形态）
    assert _cache_control_positions(aside_messages) == [len(aside_messages) - 1], (
        "explicit_cache_mode 的断点必须落在本次请求最后一条消息上"
    )
    assert _cache_control_positions(main_prefix) == [len(main_prefix) - 1]

    # ④ 尾部恰好一条 user 消息，携带用户原话
    tail = aside_messages[-1]
    assert tail["role"] == "user", tail
    assert "why is the build red?" in _flatten(tail["content"])

    # ⑤ 零痕迹：链逐条记录逐字段 + metadata 全文不变
    assert after == before, "旁路不得写链 / 写 metadata / 改 usage"

    # ⑥ 事件序：aside_started → aside_delta* → aside_done，且没有任何 turn 机器事件
    assert observed[0] == "aside_started"
    assert observed[-1] == "aside_done"
    assert set(observed) == {"aside_started", "aside_delta", "aside_done"}, observed
    assert not set(observed) & set(TURN_TYPES), observed
    events = _aside_events(session, cursor)
    assert {event.get("request_id") for event in events} == {"aside-prefix"}
    assert events[0].get("purpose") == "btw"
    assert events[-1].data["content"] == response["content"], "事件与 HTTP 响应同源"

    # ⑥′ 两条增量通道：reasoning 先到（卡片靠它撑住等待态），正文只带正文，
    #     两条流的拼合各自与终局一致（reasoning 不进 content）。
    deltas = [event.data for event in events if event.type == "aside_delta"]
    kinds = [delta.get("kind") for delta in deltas]
    assert kinds and all(kind in ("text", "reasoning") for kind in kinds), kinds
    assert "reasoning" in kinds, f"thinking 必须以 kind=reasoning 的增量到达：{kinds}"
    first_text = kinds.index("text")
    assert "reasoning" in kinds[:first_text], f"reasoning 必须写在正文之前：{kinds}"
    reasoning = "".join(
        delta["content"] for delta in deltas if delta.get("kind") == "reasoning"
    )
    text = "".join(
        delta["content"] for delta in deltas if delta.get("kind", "text") == "text"
    )
    assert reasoning == ASIDE_THINKING, reasoning
    assert text == "aside answer", text
    assert events[-1].data["reasoning_content"] == ASIDE_THINKING, (
        "终局的 reasoning 是权威副本（与流里的拼接一致）"
    )

    # ⑦ 紧接着的主调用仍以「当时的前缀」为前缀（旁路只多一条、不多别的）
    await session.chat("beta")
    main_next = probe.request(PREFIX_MODEL, 2).body
    next_messages = _messages(main_next)
    assert _canonical_messages(aside_messages[:-1]) == _canonical_messages(
        next_messages[: len(aside_messages) - 1]
    ), "旁路 messages 去掉尾消息后 == 同一时刻主路径窗口"


# ── 2. 飞行中可用 ────────────────────────────────────────────────────────


@pytest.mark.probe_env(models=[INFLIGHT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_aside_works_while_the_turn_is_in_flight(probe: Probe) -> None:
    """主 turn 被 first-content gate 卡住时，旁路正常完成；主 turn 不受影响。

    WHY：`/btw` 的核心使用场景就是「agent 正在跑」。走 inbox 排队或在 status 上做
    互斥都会让这条路径失效——所以这里用 gate 把主 turn 钉在流中，验证旁路完全正交。

    顺带钉住 I1 的**字面形态**：此刻主调用的请求体已经留档，旁路的 messages 恰好是
    它 + 一条尾消息（"严格多一条"）。
    """
    probe.register(
        INFLIGHT_MODEL,
        _turn("reply one", 1000),
        _turn("aside answer", 1200, cached=1000),
    )
    session = await probe.session(model=INFLIGHT_MODEL)

    with probe.provider.hold_first_content(INFLIGHT_MODEL) as reached:
        turn = asyncio.create_task(session.chat("alpha"))
        await asyncio.wait_for(reached.wait(), timeout=30)

        response = await session.aside("what is happening?", request_id="aside-flight")
        assert response["content"] == "aside answer"

        main_messages = _messages(probe.request(INFLIGHT_MODEL, 0).body)
        aside_messages = _messages(probe.request(INFLIGHT_MODEL, 1).body)
        assert len(aside_messages) == len(main_messages) + 1, (
            "飞行中的旁路必须恰好比主调用多一条尾消息"
        )
        assert _canonical_messages(aside_messages[:-1]) == _canonical_messages(
            main_messages
        )

    result = await turn
    assert result.data.get("subtype") == "success", result.data

    messages = probe.history(session).messages()
    roles = [(message.get("role"), message.get("sender")) for message in messages]
    assert [role for role, _sender in roles] == ["user", "assistant"], roles
    assert "reply one" in (messages[-1].get("content") or "")
    flat = json.dumps(probe.history(session).records, ensure_ascii=False)
    assert "aside answer" not in flat, "旁路答案绝不进 transcript"


# ── 3. 无工具执行 ────────────────────────────────────────────────────────


@pytest.mark.probe_env(models=[TOOLS_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_aside_never_executes_tools(probe: Probe) -> None:
    """模型吐工具调用时：永不执行、点名报告；只有工具调用没正文 → 失败可见。

    WHY：请求里保留完整工具声明是缓存需要，不是可执行许可。runner 的依赖集里没有
    执行器，所以"永不执行"是结构性的；这里验证它在端到端面上留下的事实（零工具事件、
    零工具记录、被丢弃的调用点名）与失败口径。
    """
    probe.register(
        TOOLS_MODEL,
        _turn("reply one", 1000),
        Turn.of(
            text="let me look",
            tool_calls=[ToolCall("Bash", {"command": "echo hi"})],
            usage=Usage(prompt_tokens=1200, completion_tokens=10, cached_tokens=1000),
        ),
        Turn.of(
            tool_calls=[ToolCall("Bash", {"command": "rm -rf /tmp/never"})],
            usage=Usage(prompt_tokens=1200, completion_tokens=10),
        ),
    )
    session = await probe.session(model=TOOLS_MODEL, yolo=True)
    await _chat(session, "alpha")
    cursor = session.watch.cursor

    response = await session.aside("check the build", request_id="aside-tools")

    assert response["tools_ignored"] == ["Bash"]
    assert response["content"] == "let me look"
    await session.watch.expect(
        "aside_done", where={"request_id": "aside-tools"}, within=15
    )
    observed = _types_since(session, cursor)
    assert not set(observed) & set(TURN_TYPES), f"旁路触发了 turn 机器事件: {observed}"
    assert "aside_done" in observed
    done = _aside_events(session, cursor)[-1]
    assert done.get("tools_ignored") == ["Bash"]
    records = probe.history(session).records
    assert not [
        record
        for record in records
        if record.get("type") in ("tool_call", "tool_call_result", "tool_result_turn")
    ], "旁路不得留下任何工具执行记录"

    # 只有工具调用、没有正文 → 失败可见，文案点名被尝试的工具
    with pytest.raises(DriverHttpError) as failure:
        await session.aside("again?", request_id="aside-tools-2")
    assert failure.value.status == 500
    detail = failure.value.call.response.get("detail", "")
    assert "Bash" in detail, detail

    failed = await session.watch.expect(
        "aside_failed", where={"request_id": "aside-tools-2"}, within=15
    )
    assert failed.get("request_id") == "aside-tools-2"
    assert "Bash" in failed.data["message"]
    # 失败同样零痕迹
    assert probe.history(session).records == records


# ── 4. 失败零痕迹 ────────────────────────────────────────────────────────


@pytest.mark.probe_env(models=[EXHAUSTED_MODEL, EMPTY_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_aside_failure_leaves_no_trace(probe: Probe) -> None:
    """上游 5xx / 空流 → 失败可见（HTTP 500 + aside_failed），链与 metadata 零变更。

    WHY：旁路从不预写任何东西，所以失败天然零痕迹；这条断言防的是"将来某人给旁路加了
    半截提交"。同时钉住"绝不静默空答案"。
    """
    http = probe.driver_required.http
    metrics_before = await scrape_metrics(http)
    probe.register(EXHAUSTED_MODEL, _turn("reply one", 1000))
    probe.register(EMPTY_MODEL, _turn("reply one", 1000), Turn.of(text=""))

    for model, request_id in (
        (EXHAUSTED_MODEL, "aside-5xx"),
        (EMPTY_MODEL, "aside-empty"),
    ):
        session = await probe.session(model=model)
        await _chat(session, "alpha")
        before = _fingerprint(probe.history(session))
        status_before = (await session.info())["status"]
        cursor = session.watch.cursor

        with pytest.raises(DriverHttpError) as failure:
            await session.aside("why?", request_id=request_id)

        assert failure.value.status == 500, failure.value
        assert failure.value.call.response["detail"].strip(), "500 必须带原因"
        failed = await session.watch.expect(
            "aside_failed", where={"request_id": request_id}, within=15
        )
        assert failed.get("request_id") == request_id
        assert failed.data["message"], "失败文案不得为空"

        assert _fingerprint(probe.history(session)) == before, (
            f"{model}: 失败不得改变链 / metadata / usage"
        )
        assert (await session.info())["status"] == status_before
        observed = _types_since(session, cursor)
        assert "aside_started" in observed and "aside_done" not in observed

    metrics_after = await scrape_metrics(http)
    labels = {"purpose": "btw", "outcome": "error"}
    assert (
        metrics_after.value("wing_aside_finished_total", **labels)
        - metrics_before.value("wing_aside_finished_total", **labels)
        == 2
    )


# ── 5. 缓存归因（head 不被旁路推进）─────────────────────────────────────


@pytest.mark.probe_env(models=[CACHE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_aside_cache_attribution_does_not_poison_the_head(probe: Probe) -> None:
    """账本出现 `aside:btw` 行（expected == 参照主调用的 prompt）；下一次主调用仍命中主参照。

    WHY：旁路要记账（"旁路也命中缓存"的唯一证据面），但它是请求链的**叶子**——推进
    head 会让下一次主调用拿旁路的段列表当分叉对照（判 prefix_broken / 命中错水位）。
    """
    probe.register(
        CACHE_MODEL,
        _turn("reply one", 1000),
        _turn("aside answer", 1200, cached=1000),
        _turn("reply two", 1400, cached=1200),
    )
    session = await probe.session(model=CACHE_MODEL)
    await _chat(session, "alpha")

    aside = await session.aside("why?", request_id="aside-cache")
    await session.chat("beta")

    report = await _ledger(probe, session.session_id)
    calls = report["calls"]  # 新→旧
    assert [call["purpose"] for call in calls] == ["main", "aside:btw", "main"], calls
    latest, aside_row, first = calls
    assert first["verdict"] == "cold"

    # 旁路行：理论水位 = 参照主调用的 prompt；剧本报的 cached 兑现整段 → hit
    assert aside_row["expected"] == first["prompt"], aside_row
    assert aside_row["cached"] == first["prompt"], aside_row
    assert aside_row["verdict"] == "hit", aside_row
    assert aside["cache_expected_tokens"] == first["prompt"], aside
    assert aside["cache_verdict"] == "hit", aside

    # 之后的主调用仍以**主参照**归因（不被旁路毒化）
    assert latest["verdict"] == "hit", latest
    assert latest["expected"] == first["prompt"], (
        f"主调用必须拿上一次主调用当参照（不是旁路）: {latest} / {aside_row}"
    )
    assert report["forks"] == [], "旁路不是分叉"
    assert _head_fp(probe, session.session_id) == latest["fp"], (
        "head 只由链上的调用推进：最后一次主调用"
    )


@pytest.mark.probe_env(models=[CACHE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_repeating_the_same_question_keeps_the_attribution(probe: Probe) -> None:
    """同一句话连问两次：两次都判 `hit`，不由第二次凭空长出分叉。

    WHY：旁路的段列表比链尖（上次主调用）长，「最近一条调用」的 twin 回退会把上一次
    旁路当成参照——于是第二次被误判成 `prefix_broken`（并给出一条 `tokens_lost` 的假
    分叉）。归因是 `/btw` 唯一的省钱证据面，失真会让人去查一个不存在的 bug。
    """
    probe.register(
        CACHE_MODEL,
        _turn("reply one", 1000),
        _turn("same answer", 1200, cached=1000),
        _turn("same answer", 1200, cached=1000),
    )
    session = await probe.session(model=CACHE_MODEL)
    await _chat(session, "alpha")

    first = await session.aside("why?", request_id="aside-twin-1")
    second = await session.aside("why?", request_id="aside-twin-2")

    assert first["cache_verdict"] == "hit", first
    assert second["cache_verdict"] == "hit", second
    assert first["cache_expected_tokens"] == 1000, first
    assert second["cache_expected_tokens"] == 1000, second

    report = await _ledger(probe, session.session_id)
    rows = [call for call in report["calls"] if call["purpose"] == "aside:btw"]
    assert len(rows) == 2, rows
    assert {row["verdict"] for row in rows} == {"hit"}, rows
    assert report["forks"] == [], f"同问题连问两次不是分叉: {report['forks']}"


# ── 6. 并发与打断 ────────────────────────────────────────────────────────


@pytest.mark.probe_env(models=[CONCURRENT_MODEL, SLOW_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_concurrent_asides_and_interrupt(probe: Probe) -> None:
    """两个并发旁路各自完成、事件按 request_id 不串台；interrupt 取消在飞旁路 → 409 + 零痕迹。

    WHY：机制不设并发上限（purpose 会分叉），所以"各自认领自己的帧"必须成立；
    而 Esc 打断主 turn 时不能留下悬空的旁路请求（取消要有界、要留失败信号）。
    """
    http = probe.driver_required.http
    metrics_before = await scrape_metrics(http)
    probe.register(
        CONCURRENT_MODEL,
        _turn("reply one", 1000),
        _turn("answer one", 1200, cached=1000),
        _turn("answer two", 1200, cached=1000),
    )
    session = await probe.session(model=CONCURRENT_MODEL)
    await _chat(session, "alpha")
    cursor = session.watch.cursor

    first, second = await asyncio.gather(
        session.aside("q1", request_id="aside-a"),
        session.aside("q2", request_id="aside-b"),
    )
    assert {first["content"], second["content"]} == {"answer one", "answer two"}
    assert {first["request_id"], second["request_id"]} == {"aside-a", "aside-b"}

    pending = {"aside-a", "aside-b"}
    while pending:
        done = await session.watch.expect(
            "aside_done",
            where=lambda event: event.get("request_id") in pending,
            within=15,
        )
        pending.remove(done["request_id"])

    by_id: dict[str, list[Any]] = {}
    for event in _aside_events(session, cursor):
        by_id.setdefault(event.get("request_id"), []).append(event)
    assert set(by_id) == {"aside-a", "aside-b"}
    for request_id, events in by_id.items():
        assert events[0].type == "aside_started", request_id
        assert events[-1].type == "aside_done", request_id
        response = first if request_id == "aside-a" else second
        assert events[-1].data["content"] == response["content"], request_id
    assert probe.history(session).messages()[-1]["role"] == "assistant"

    # interrupt 取消在飞旁路 → 409 + aside_failed(interrupted)，链零变更
    probe.register(
        SLOW_MODEL,
        _turn("reply one", 1000),
        Turn.of(
            text="a very slow answer",
            usage=Usage(prompt_tokens=1200, completion_tokens=10, cached_tokens=1000),
            first_delay=5.0,
        ),
    )
    slow = await probe.session(model=SLOW_MODEL)
    await _chat(slow, "alpha")
    before_records = probe.history(slow).records
    before_messages = probe.history(slow).messages()
    status_before = (await slow.info())["status"]
    cursor = slow.watch.cursor

    in_flight = asyncio.create_task(
        slow.aside("slow question", request_id="aside-slow")
    )
    started = await slow.watch.expect(
        "aside_started", where={"request_id": "aside-slow"}, within=15
    )
    assert started.get("request_id") == "aside-slow"

    await slow.interrupt()

    with pytest.raises(DriverHttpError) as failure:
        await in_flight
    assert failure.value.status == 409, failure.value
    failed = await slow.watch.expect(
        "aside_failed", where={"request_id": "aside-slow"}, within=15
    )
    assert failed.get("request_id") == "aside-slow"
    assert failed.data["message"] == "interrupted"
    # 取消零痕迹：链上的消息一条都没变；新增的落盘记录只有 interrupt 自己的事实
    # （`interrupted` 是 persist=True 的链上事件，不属于旁路）。
    after = probe.history(slow)
    assert after.messages() == before_messages, "取消不得改变会话消息"
    new_records = after.records[len(before_records) :]
    assert [record.get("type") for record in new_records] == ["interrupted"], [
        record.get("type") for record in new_records
    ]
    assert (await slow.info())["status"] == status_before
    assert not set(_types_since(slow, cursor)) & set(TURN_TYPES)

    metrics_after = await scrape_metrics(http)
    assert (
        metrics_after.value("wing_aside_started_total", purpose="btw")
        - metrics_before.value("wing_aside_started_total", purpose="btw")
        == 3
    )
    for outcome, count in (("success", 2), ("cancelled", 1), ("error", 0)):
        assert (
            metrics_after.value(
                "wing_aside_finished_total", purpose="btw", outcome=outcome
            )
            - metrics_before.value(
                "wing_aside_finished_total", purpose="btw", outcome=outcome
            )
            == count
        )
    assert metrics_after.value("wing_dream_started_total") == metrics_before.value(
        "wing_dream_started_total"
    )


# ── 7. 旁路飞行中逐出被拒 ────────────────────────────────────────────────


@pytest.mark.probe_env(models=[SLOW_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_release_is_refused_while_an_aside_is_in_flight(probe: Probe) -> None:
    """旁路飞行中逐出被拒（原因点名 `aside`，而不是订阅之类的其它理由）。

    WHY：拆解会取消旁路并让 HTTP 调用方收到 409，而它的结果与事件本该送达仍在订阅的
    前端。钉住「status 仍是 idle，但会话不可逐出」这条新条件。
    """
    probe.register(
        SLOW_MODEL,
        _turn("reply one", 1000),
        Turn.of(
            text="a very slow answer",
            usage=Usage(prompt_tokens=1200, completion_tokens=10, cached_tokens=1000),
            first_delay=3.0,
        ),
    )
    session = await probe.session(model=SLOW_MODEL)
    await _chat(session, "alpha")

    in_flight = asyncio.create_task(session.aside("slow?", request_id="aside-pin"))
    await session.watch.expect(
        "aside_started", where={"request_id": "aside-pin"}, within=15
    )

    with pytest.raises(DriverHttpError) as failure:
        await session.release()
    assert failure.value.status == 409, failure.value
    assert "aside" in failure.value.call.response["detail"], failure.value.call.response

    response = await in_flight
    assert response["content"] == "a very slow answer"

    # 旁路结束后钉住条件随之消失：退订（此刻唯一的另一个理由）后逐出成功。
    await probe.driver_required.http.request(
        "POST",
        "/api/session/unsubscribe",
        body={"session_id": session.session_id},
        headers={"X-Client-Id": probe.driver_required.client_id},
    )
    assert (await session.release())["released"] is True
