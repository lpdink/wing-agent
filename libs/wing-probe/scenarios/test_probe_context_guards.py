"""上下文 / 会话控制面的**守卫**与运行期策略开关（拒绝路径也要有对外证据）。

这一批的共同点：都是"操作被拒绝或被降级，但状态必须保持不变"的格子。没有断言时
这些分支是幽灵——代码在，但没人证明它拒绝的是该拒绝的那件事，也没人证明拒绝之后
会话还干净。

| 场景 | 契约 |
|---|---|
| `test_invalid_tool_references_are_rejected_without_touching_the_chain` | 未知工具引用 / 重复工具名 → 400 + 精确文案；链零变更、声明集不变（下一轮请求仍是原工具集） |
| `test_second_compact_is_refused_while_one_is_running` | 压缩在飞时再来一次 → 409「compaction already in progress」；在飞那次照常成功，链上恰好一个压缩节点 |
| `test_compaction_failing_at_the_provider_is_counted_and_keeps_the_chain` | 压缩调用撞上 provider 5xx → 500、`wing_compactions_total{mode="manual",outcome="failed"}` +1、链零变更、之后仍可正常跑轮 |
| `test_rewind_rejects_unknown_uuid_and_event_nodes` | rewind 到不存在的 uuid / 事件节点 → 400 + 精确文案，链零变更 |
| `test_unsubscribing_an_unknown_route_is_idempotent` | 退订一个从没订阅过的 (client, session) → 200（路由表不动），重复退订同样 200 |
| `test_tool_result_truncation_policy_switches_at_runtime` | `tool_result_truncate` 三个档位：超限截断（头尾 + 落盘提示，落盘文件是完整结果）→ `max_length: null` 关闭（逐字等于完整结果）→ 落盘失败（提示改成"could not be saved to disk"） |
"""

from __future__ import annotations

import asyncio
import json
import re
import shutil
import time
from pathlib import Path
from typing import Any

import pytest
from _compact_metrics import assert_compaction_delta
from _metrics_helpers import scrape_metrics

from wing_probe import (
    COMPACT_PREFIX,
    DriverHttpError,
    Probe,
    Session,
    ToolCall,
    Turn,
    Usage,
    assert_compact_transition,
)

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
TOOLS_MODEL = "probe/context-guard-tools"
COMPACT_MODEL = "probe/context-guard-compact"
#: 失败之后换模型重试压缩（同一会话换 model_id，压缩调用因此走另一个剧本）。
RECOVER_MODEL = "probe/context-guard-compact-recover"
REWIND_MODEL = "probe/context-guard-rewind"
ROUTE_MODEL = "probe/context-guard-route"
TRUNCATE_MODEL = "probe/context-guard-truncate"

#: 超限截断的参数：阈值压到百字节级，让一次普通 Bash 输出就超限。阈值**小于**截断后那条消息的长度（≈ 270 字符）
#: 是故意的：信封把消息顶回阈值之上，`_maybe_truncate` 若不认得「这已经是我们拆过的」就会再拆一刀。
TRUNCATE_LIMITS = {"max_length": 120, "keep_chars": 20}

#: 关闭截断：`max_length: null`（配置文档里 "null 或负数 = 关闭"）。
TRUNCATE_OFF = {"max_length": None}

#: 长输出的固定形状（头 / 尾各一段可断言的内容，中间是填充）。
LONG_HEAD = "HEAD-" + "h" * 60
LONG_TAIL = "t" * 60 + "-TAIL"
LONG_OUTPUT = f"{LONG_HEAD}{'m' * 240}{LONG_TAIL}"

#: 截断标记（`wing.common.truncate.head_tail_marker` 的字节契约）。
MARKER_RE = re.compile(
    r"\.\.\. \[truncated, original length: (?P<length>\d+) chars, (?P<note>[^\]]*)\]"
)

#: 摘要响应（压缩场景的唯一剧本素材）。
SUMMARY_TURN = "<summary>folded</summary>"


def _usage(prompt: int) -> Usage:
    """一轮的服务端口径。"""
    return Usage(prompt_tokens=prompt, completion_tokens=5)


def _last_main_context(probe: Probe, model: str) -> Any:
    """最近一次**主调用**的上下文视图（压缩调用是非流式，按 stream 过滤掉）。"""
    streamed = [request for request in probe.requests_for(model) if request.stream]
    assert streamed, f"no streaming request recorded for {model!r}"
    return streamed[-1].context()


def _tool_texts(session: Session) -> list[str]:
    """本会话落盘链上的 tool 消息正文（截断策略的观测面之一）。"""
    return [
        record["content"] or ""
        for record in session.history.messages()
        if record["role"] == "tool"
    ]


async def _wait_compact_requests(
    probe: Probe, model: str, *, count: int = 1, deadline: float = 20.0
) -> None:
    """等到假 Provider 收到第 ``count`` 条**非流式**（= 压缩）请求。

    等待点选在"请求已到达"：压缩在飞的窗口由剧本的延迟决定，抢占类断言要的正是
    那个窗口，而不是"结果已落盘"。
    """
    expires = time.monotonic() + deadline
    while True:
        observed = [
            request for request in probe.requests_for(model) if not request.stream
        ]
        if len(observed) >= count:
            return
        assert time.monotonic() < expires, probe.requests.summary()
        await asyncio.sleep(0.02)


# ── 守卫：工具集变更 ──────────────────────────────────────────────


@pytest.mark.probe_env(models=[TOOLS_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_invalid_tool_references_are_rejected_without_touching_the_chain(
    probe: Probe,
) -> None:
    """Reject malformed, unknown, or duplicate tools without mutating the session."""
    probe.register(
        TOOLS_MODEL,
        Turn.of(text="reply one", usage=_usage(1000)),
        Turn.of(text="reply two", usage=_usage(1200)),
    )
    session = await probe.session(model=TOOLS_MODEL)
    http = probe.driver_required.http
    first = await session.chat("alpha")
    assert first.data["subtype"] == "success", first.data

    before = probe.history(session)
    before_uuids = [record["uuid"] for record in before.active_chain()]
    declared_before = probe.context(TOOLS_MODEL, index=0).tool_names

    for ref in ("", ".Bash", "Bash.", "Nope.Missing"):
        with pytest.raises(DriverHttpError) as unknown:
            await http.set_session_tools(session.session_id, ["Bash", ref])
        assert unknown.value.status == 400, unknown.value.call.render()
        assert (
            unknown.value.call.response["detail"]
            == f"cannot resolve tool reference: '{ref}'"
        )

    with pytest.raises(DriverHttpError) as duplicate:
        await http.set_session_tools(session.session_id, ["Bash", "Bash"])
    assert duplicate.value.call.status == 400, duplicate.value.call.render()
    assert "LLM name collision: 'Bash'" in duplicate.value.call.response["detail"]

    after = probe.history(session)
    assert [record["uuid"] for record in after.active_chain()] == before_uuids
    after.assert_chain_invariants()

    second = await session.chat("beta")
    assert second.data["subtype"] == "success", second.data
    context = probe.context(TOOLS_MODEL, index=1)
    assert context.tool_names == declared_before, context.describe()
    assert not any(
        (message.content or "").startswith("[System Reminder]")
        for message in context.messages
    ), context.describe()
    session.watch.assert_never("error")


# ── 守卫：压缩的独占与失败 ────────────────────────────────────────


@pytest.mark.probe_env(models=[COMPACT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_second_compact_is_refused_while_one_is_running(probe: Probe) -> None:
    """压缩在飞时的第二次压缩回 409；在飞那次照常成功，链上恰好一个压缩节点。

    WHEN 第一次 `POST /api/session/compact` 的请求已挂在 Provider 上（慢响应）时
    再发一次
    THEN 第二次回 409「compaction already in progress」；第一次返回 ok 并把链换成
    单个压缩节点（没有第二份摘要、没有失败的半截痕迹）；`context_stats` 与新请求
    前缀都以那条节点为根。
    """
    probe.register(
        COMPACT_MODEL,
        Turn.of(text="reply one", usage=_usage(1000)),
        Turn.of(text="reply two", usage=_usage(1200)),
        Turn.of(text=SUMMARY_TURN, usage=_usage(1400), first_delay=1.0),
        Turn.of(text="reply three", usage=_usage(1600)),
    )
    session = await probe.session(model=COMPACT_MODEL)
    http = probe.driver_required.http
    for text in ("alpha", "beta"):
        result = await session.chat(text)
        assert result.data["subtype"] == "success", result.data

    before = probe.history(session)
    running = asyncio.create_task(
        http.request(
            "POST", "/api/session/compact", body={"session_id": session.session_id}
        )
    )
    try:
        # 等到压缩请求真的到了 Provider（首帧延迟的窗口内），再打第二次。
        await _wait_compact_requests(probe, COMPACT_MODEL)
        with pytest.raises(DriverHttpError) as busy:
            await http.request(
                "POST", "/api/session/compact", body={"session_id": session.session_id}
            )
    finally:
        receipt = await running

    assert busy.value.call.status == 409, busy.value.call.render()
    assert "compaction already in progress" in json.dumps(
        busy.value.call.response, ensure_ascii=False
    ), busy.value.call.render()
    assert receipt["ok"] is True, receipt

    after = probe.history(session)
    # 红线过渡：压缩节点取代整窗、旧节点不删、tip 自洽（恰好一次压缩形状）。
    material = assert_compact_transition(before, after)
    compact_uuid = material["compact_uuid"]
    assert compact_uuid is not None, material
    assert material["compressed_messages"] == len(before.messages()), material
    compact_nodes = [
        record
        for record in after.active_chain()
        if record.get("sender") == "compaction"
    ]
    assert len(compact_nodes) == 1, after.describe()
    after.assert_chain_invariants()

    # 压缩后照常可用：请求前缀就是那个节点。
    third = await session.chat("gamma")
    assert third.data["subtype"] == "success", third.data
    context = _last_main_context(probe, COMPACT_MODEL)
    assert context.messages[0].content == compact_nodes[0]["content"], (
        context.describe()
    )
    session.watch.assert_never("error")


@pytest.mark.probe_env(models=[COMPACT_MODEL, RECOVER_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_compaction_failing_at_the_provider_is_counted_and_keeps_the_chain(
    probe: Probe,
) -> None:
    """压缩调用撞上 provider 5xx（剧本耗尽）→ 500 + 失败计数 + 链零变更。

    WHEN 剧本只够一轮，`POST /api/session/compact` 的模型调用因此拿到 5xx（重试
    上界后放弃）
    THEN 端点回 500「compact failed」、`wing_compactions_total{mode="manual",
    outcome="failed"}` 恰好 +1；活跃链逐 uuid 未变（失败不留半份摘要、不写 usage
    边界）；随后（补上剧本）再压一次能成功——失败不是终态。
    """
    probe.register(
        COMPACT_MODEL,
        Turn.of(text="reply one", usage=_usage(1000)),
    )
    session = await probe.session(model=COMPACT_MODEL)
    http = probe.driver_required.http
    first = await session.chat("alpha")
    assert first.data["subtype"] == "success", first.data

    before_uuids = [record["uuid"] for record in probe.history(session).active_chain()]
    metrics_before = await scrape_metrics(http)
    with pytest.raises(DriverHttpError) as failure:
        await session.compact()
    assert failure.value.call.status == 500, failure.value.call.render()
    assert "compact failed" in json.dumps(
        failure.value.call.response, ensure_ascii=False
    ), failure.value.call.render()

    failed = await _metric(
        probe, "wing_compactions_total", mode="manual", outcome="failed"
    )
    assert failed == 1, failed
    assert_compaction_delta(
        metrics_before,
        await scrape_metrics(http),
        mode="manual",
        started=1,
        generation="provider_error",
        disposition="failed",
    )

    after = probe.history(session)
    assert [record["uuid"] for record in after.active_chain()] == before_uuids
    assert all(
        record.get("sender") != "compaction" for record in after.active_chain()
    ), after.describe()
    after.assert_chain_invariants()

    # 换到另一个模型（它有一轮压缩剧本）→ 再压一次成功（失败后可重试）。
    probe.register(
        RECOVER_MODEL,
        Turn.of(text=SUMMARY_TURN, usage=_usage(1400)),
        Turn.of(text="reply two", usage=_usage(1600)),
    )
    await http.update_session(session.session_id, model_id=RECOVER_MODEL)
    receipt = await session.compact()
    assert receipt["ok"] is True, receipt
    applied = await _metric(
        probe, "wing_compactions_total", mode="manual", outcome="applied"
    )
    assert applied == 1, applied
    # 压缩后仍可继续对话：链根是那条摘要节点。
    follow_up = await session.chat("beta")
    assert follow_up.data["subtype"] == "success", follow_up.data
    context = _last_main_context(probe, RECOVER_MODEL)
    assert context.messages[0].content.startswith(COMPACT_PREFIX), context.describe()
    session.watch.assert_never("error")


async def _metric(
    probe: Probe, name: str, *, deadline: float = 20.0, **labels: str
) -> float:
    """等一个计数指标出现（值为 0 的序列可能还没出现在暴露面上）。"""
    expires = time.monotonic() + deadline
    while True:
        text = await scrape_metrics(probe.driver_required.http)
        try:
            return text.value(name, **labels)
        except KeyError:
            assert time.monotonic() < expires, f"metric {name}{labels} never appeared"
            await asyncio.sleep(0.05)


# ── 守卫：rewind 的目标 ───────────────────────────────────────────


@pytest.mark.probe_env(models=[REWIND_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_rewind_rejects_unknown_uuid_and_event_nodes(probe: Probe) -> None:
    """rewind 到不存在的 uuid / 事件节点 → 400，链一点不动。

    WHEN 跑一轮（链上有 user / assistant / 若干事件节点）后，分别 rewind 到一个
    随机 uuid 与一个**事件节点**的 uuid（事件是显示注解，不是上下文状态）
    THEN 两次都回 400 且文案区分两种情形（not found / is not a message node）；
    活跃链逐 uuid 未变、可正常继续对话。
    """
    probe.register(
        REWIND_MODEL,
        Turn.of(text="reply one", usage=_usage(1000)),
        Turn.of(text="reply two", usage=_usage(1200)),
    )
    session = await probe.session(model=REWIND_MODEL)
    first = await session.chat("alpha")
    assert first.data["subtype"] == "success", first.data

    history = probe.history(session)
    before_uuids = [record["uuid"] for record in history.active_chain()]
    event_uuids = [record["uuid"] for record in history.events()]
    assert event_uuids, history.describe()

    with pytest.raises(DriverHttpError) as missing:
        await session.rewind("00000000-0000-4000-8000-000000000000")
    assert missing.value.call.status == 400, missing.value.call.render()
    assert "not found" in json.dumps(missing.value.call.response, ensure_ascii=False), (
        missing.value.call.render()
    )

    with pytest.raises(DriverHttpError) as event_node:
        await session.rewind(event_uuids[0])
    assert event_node.value.call.status == 400, event_node.value.call.render()
    assert "is not a message node" in json.dumps(
        event_node.value.call.response, ensure_ascii=False
    ), event_node.value.call.render()

    after = probe.history(session)
    assert [record["uuid"] for record in after.active_chain()] == before_uuids
    after.assert_chain_invariants()

    second = await session.chat("beta")
    assert second.data["subtype"] == "success", second.data
    session.watch.assert_never("error")


# ── 守卫：退订未知路由 ────────────────────────────────────────────


@pytest.mark.probe_env(models=[ROUTE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_unsubscribing_an_unknown_route_is_idempotent(probe: Probe) -> None:
    """退订一个从没订阅过的 (client, session) → 200、路由表不动、重复退订同样 200。

    WHEN 建一个**不订阅**的会话，然后对它连发两次 `POST /api/session/unsubscribe`
    THEN 两次都 200 `{ok:true}`；该会话照常可用（订阅关系不是"用过才能退"的
    一次性资源），已有的订阅关系不受影响（本连接仍在收自己那份事件）。
    """
    probe.register(
        ROUTE_MODEL,
        Turn.of(text="reply one", usage=_usage(1000)),
        Turn.of(text="reply two", usage=_usage(1200)),
    )
    session = await probe.session(model=ROUTE_MODEL)
    other = await probe.driver_required.session(model=ROUTE_MODEL, subscribe=False)
    http = probe.driver_required.http

    client_id = probe.driver_required.client_id
    for _ in range(2):
        payload = await http.unsubscribe(other.session_id, client_id)
        assert payload == {"ok": True}, payload

    # 本连接仍在 session 的订阅表里：一轮对话的事件照常到达。
    result = await session.chat("alpha")
    assert result.data["subtype"] == "success", result.data
    session.watch.assert_ordered(["user_message_accepted", "turn_result"], since=0)
    session.watch.assert_never("error")


# ── 运行期策略：tool result 截断 ──────────────────────────────────


async def _set_truncate(http: Any, limits: dict) -> dict:
    """改 `tool_result_truncate`（HOT 域：下一个工具结果就按新阈值走）。"""
    current = await http.request("GET", "/api/settings/get")
    document = current["values"]
    document["tool_result_truncate"] = limits
    receipt = await http.request(
        "POST",
        "/api/settings/set",
        body={"base": current["fingerprint"], "document": document},
    )
    assert receipt["ok"] is True, receipt
    assert receipt["restart_required"] == [], receipt
    return receipt


def _bash_cat(path: str) -> Turn:
    """一轮「Bash 把某个文件原样吐出来」的剧本。"""
    return Turn.of(
        tool_calls=[ToolCall("Bash", {"command": f"cat {path}"})], usage=Usage()
    )


@pytest.mark.probe_env(models=[TRUNCATE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_tool_result_truncation_policy_switches_at_runtime(probe: Probe) -> None:
    """截断阈值三个档位：关闭 → 超限 → 落盘失败，各有可观察的产物。

    截断发生在 **Bash 自己收流的时候**（`tools/builtin/bash` 的 `_Capture`）：管道里的
    输出超过阈值就边读边落盘、上下文里只留头尾，`_maybe_truncate` 拿到的是已经短了的
    字符串（no-op）。

    WHEN ①`max_length: null`（关闭）→ ②`max_length=120 / keep_chars=20`（一次长输出
    必超限）→ ③保持超限但 `$WING_HOME/core/tmp` 被一个文件占住（落盘失败）
    THEN ① tool 消息里是完整输出、没有标记；② tool 消息是「头 + 标记 + 尾」，标记里的
    原长可解析、落盘文件里是**这条流的完整原文**（逐字一致）——而且只有**一条**标记
    （信封把它顶回阈值之上，`_maybe_truncate` 认得这已经是拆过的，不会再来一刀）；
    ③ 标记仍在但提示改成「could not be saved to disk」，且没有新文件落盘
    （`$WING_HOME/core/tmp` 被一个普通文件占住）。
    """
    long_output = LONG_OUTPUT
    long_path = probe.workspace / "long.txt"
    long_path.write_text(long_output, encoding="utf-8")

    probe.register(
        TRUNCATE_MODEL,
        _bash_cat(str(long_path)),
        Turn.of(text="first done", usage=_usage(1000)),
        _bash_cat(str(long_path)),
        Turn.of(text="second done", usage=_usage(1200)),
        _bash_cat(str(long_path)),
        Turn.of(text="third done", usage=_usage(1400)),
    )
    session = await probe.session(model=TRUNCATE_MODEL, yolo=True)
    http = probe.driver_required.http
    # 落盘目录是 `get_wing_home()/tmp` = `$WING_HOME/core/tmp`（配置/存储同根）。
    tmp_dir = probe.env.wing_home / "core" / "tmp"

    # ① 关闭截断：完整输出进上下文（没有标记）。
    receipt = await _set_truncate(http, TRUNCATE_OFF)
    assert "tool_result_truncate" in json.dumps(receipt["changed"]), receipt["changed"]
    first = await session.chat("show me the file")
    assert first.data["subtype"] == "success", first.data
    full_text = _tool_texts(session)[-1]
    assert MARKER_RE.search(full_text) is None, full_text
    assert long_output in full_text, full_text
    assert full_text.endswith(LONG_TAIL), full_text

    # ② 打开截断：头 + 标记 + 尾；落盘文件是这条流的完整原文。
    await _set_truncate(http, TRUNCATE_LIMITS)
    second = await session.chat("show me the file again")
    assert second.data["subtype"] == "success", second.data
    truncated = _tool_texts(session)[-1]
    match = MARKER_RE.search(truncated)
    assert match is not None, truncated
    keep = TRUNCATE_LIMITS["keep_chars"]
    saved = re.search(r"full result saved to: (?P<path>.+?)\. Use Read tool", truncated)
    assert saved is not None, truncated
    full_path = saved.group("path")
    assert str(tmp_dir) in full_path, full_path
    stored = Path(full_path).read_text(encoding="utf-8")
    assert int(match.group("length")) == len(stored), (match.group("length"), stored)
    assert stored == long_output, stored
    header, _, body = truncated.partition("\n")
    assert header.startswith("[exit code: 0 | "), header
    assert body.startswith(stored[:keep]), (body, stored[:keep])
    assert body.endswith(stored[-keep:]), (body, stored[-keep:])
    # 只有一条标记：信封把截断后的消息顶回了阈值之上，`_maybe_truncate` 若不认得
    # 「这已经是我们拆过的」就会在标记上再套一层标记。
    assert truncated.count("[truncated,") == 1, truncated
    assert len(truncated) > TRUNCATE_LIMITS["max_length"], len(truncated)

    # 事件上的 `tool_result` 与入链 Message 是同一份：截断发生在 Bash 收流的时候，
    # 事件总线因此不再搬运整份巨量原文（今天它是 76 MB 级别的字符串）。
    events = session.watch.events(type="tool_call_result")
    assert events, "工具事件必须在时间线上"
    assert events[-1].data["tool_result"] == truncated

    # ③ 落盘目录被一个文件占住：提示降级、结果仍然截断、没有新文件。
    if tmp_dir.exists():
        shutil.rmtree(tmp_dir)
    tmp_dir.parent.mkdir(parents=True, exist_ok=True)
    tmp_dir.write_text("not a directory", encoding="utf-8")
    third = await session.chat("show me the file one more time")
    assert third.data["subtype"] == "success", third.data
    degraded = _tool_texts(session)[-1]
    match = MARKER_RE.search(degraded)
    assert match is not None, degraded
    assert match.group("note") == "full result could not be saved to disk.", degraded
    assert degraded.endswith(LONG_TAIL[-TRUNCATE_LIMITS["keep_chars"] :]), degraded
    assert tmp_dir.is_file(), tmp_dir
    session.watch.assert_never("error")
