"""rewind 红线场景。

覆盖的断言点：

- ``test_middle_rewind_chain_shape_and_draft``：中间回退——返回 draft 等于目标消息
  内容；活跃链末端为复制行（等价于目标 parent、uuid 全新、parent 为祖父）；
  目标及其后续不在活跃链、仍在记录集；
- ``test_rewind_then_continue_chain_order``：回退后再发送——新消息链序接在复制行
  之后（下轮请求上下文与"分叉点"语义一致）；不变量自动检查通过；
- ``test_rewind_skips_event_ancestors``：回退边界跳过事件节点——目标消息的直接
  parent 是事件记录时，复制源取最近 Message 而非事件节点；
- ``test_rewind_to_root``：回退到根——对首条用户消息回退得到 ``[rewind_to_root]``
  语义（形态以实跑为准并在场景中记录）；后续可继续对话且不变量通过。
"""

from __future__ import annotations

import json

import pytest

from wing_probe import (
    PENDING_KEY,
    Probe,
    Session,
    Turn,
    Usage,
    assert_rewind_transition,
    is_event,
    wait_pending,
)

MIDDLE_MODEL = "probe/rewind-middle"
CONTINUE_MODEL = "probe/rewind-continue"
EVENT_PARENT_MODEL = "probe/rewind-event-parent"
ROOT_MODEL = "probe/rewind-root"
ORIGIN_MODEL = "probe/rewind-origin"

#: 模型请求里的归属行首（`wing/attribution.py` 的同一份字面量）。
ATTRIBUTION_PREFIX = "[wing] comes from wing session: "


async def _three_turns(probe: Probe, model: str) -> Session:
    """三轮对话（alpha / beta / gamma），返回会话句柄。

    第 1 轮带 ``usage``（假 Provider 是 usage 的驱动源）——落盘的 assistant 行
    因此携带 provider 审计字段，rewind 的"复制行不复制 usage / stop_reason"
    断言才有实证对象（见 :func:`test_middle_rewind_chain_shape_and_draft`）。
    """
    probe.register(
        model,
        Turn.of(
            text="reply one",
            usage=Usage(prompt_tokens=1234, completion_tokens=56, cached_tokens=7),
        ),
        Turn.of(text="reply two"),
        Turn.of(text="reply three"),
        Turn.of(text="reply four"),
    )
    session = await probe.session(model=model)
    for text in ("alpha", "beta", "gamma"):
        await session.chat(text)
    return session


@pytest.mark.probe_env(models=[MIDDLE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_middle_rewind_chain_shape_and_draft(probe: Probe) -> None:
    """中间回退的链形状与 draft（spec: 中间回退的链形状与 draft）。

    WHEN 对一张多轮历史的中间消息执行 rewind
    THEN 断言通过：返回 draft 等于目标消息内容；活跃链末端为复制行（等价于目标
    parent、uuid 全新、parent 为祖父）；目标及其后续不在活跃链、仍在记录集。
    """
    session = await _three_turns(probe, MIDDLE_MODEL)
    before = probe.history(session)
    messages = before.messages()
    assert [message["content"] for message in messages] == [
        "alpha",
        "reply one",
        "beta",
        "reply two",
        "gamma",
        "reply three",
    ], before.describe()

    target = messages[2]  # 中间的用户消息 "beta"
    source = messages[1]  # 目标的最近 Message 祖先 "reply one"
    before_chain_uuids = [record["uuid"] for record in before.active_chain()]

    response = await session.rewind(target["uuid"])
    after = probe.history(session)

    assert response["ok"] is True, response
    material = assert_rewind_transition(before, after, target["uuid"])
    assert response["draft"] == material["expected_draft"] == "beta"
    assert material["mode"] == "copy", material
    assert material["source_uuid"] == source["uuid"], material
    rewind_call = probe.last_http_call(path="/api/session/rewind")
    assert rewind_call is not None and rewind_call.status == 200, rewind_call

    # 活跃链末端 = 复制行（tip 即复制行；rewind 是"移动 tip + 追加复制行"）。
    chain = after.active_chain()
    copy = chain[-1]
    assert copy["uuid"] == material["copy_uuid"] == after.tip_uuid
    assert copy["uuid"] not in before.by_uuid, "复制行必须是全新 uuid"
    assert copy["role"] == source["role"] == "assistant", copy
    assert copy["content"] == source["content"] == "reply one", copy
    assert copy["parent_uuid"] == source["parent_uuid"], copy  # 祖父
    parent = before.by_uuid[copy["parent_uuid"]]
    assert parent["type"] == "turn_started", parent
    accepted = before.by_uuid[parent["parent_uuid"]]
    assert accepted["type"] == "user_message_accepted", accepted
    assert accepted["parent_uuid"] == messages[0]["uuid"], accepted

    # 复制行**不复制** provider 审计字段（usage / stop_reason）——实现的上下文
    # 事实口径（`HistoryView.message_semantics` 的比较口径同源）。先确认源行
    # 真的带 usage（否则这条断言是空转），再断言复制行没有它。
    assert "usage" in source and source["usage"]["prompt_tokens"] == 1234, source
    assert "usage" not in copy, copy
    assert "stop_reason" not in copy, copy
    # 新链继承原调用的模型归因；usage 边界记录链拓扑。
    assert copy["model_name"] == source["usage"]["model"], copy
    assert copy.get("usage_boundary_uuid") == copy["uuid"], copy
    # 两个方向都钉住：复制行不许凭空多键，源行**也不许有键被漏抄**——
    # 只允许"不复制"provider 审计字段与时间戳（回退行是此刻新写的行）。
    # 单向子集曾是盲区：给 Message 加字段却忘了这里的清单，断言照样通过。
    assert set(copy) - {"usage_boundary_uuid", "model_name"} <= set(source), sorted(
        set(copy) - set(source)
    )
    assert set(source) - set(copy) <= {
        "usage",
        "stop_reason",
        "ts",
    }, sorted(set(source) - set(copy))

    # 目标及其后续被移出活跃链（但仍留在记录集里）。
    after_chain_uuids = [record["uuid"] for record in chain]
    for dropped in before_chain_uuids[before_chain_uuids.index(target["uuid"]) :]:
        assert dropped not in after_chain_uuids, dropped
        assert dropped in after.by_uuid, dropped
    assert (
        material["dropped_uuids"]
        == before_chain_uuids[before_chain_uuids.index(target["uuid"]) :]
    ), material

    # 复制行之前的前缀链 = 原链中祖父（含）之前的部分；也就是说复制行**取代**
    # 了源行在活跃链上的位置（源行仍在记录集里，但不再是 tip 的祖先）。
    prefix_end = before_chain_uuids.index(source["uuid"])
    assert [record["uuid"] for record in chain[:-1]] == before_chain_uuids[
        :prefix_end
    ], after.describe()
    assert source["uuid"] in after.by_uuid, "源行必须留在记录集里"
    assert source["uuid"] not in after_chain_uuids, after.describe()
    after.assert_chain_invariants()
    assert [message["content"] for message in after.messages()] == [
        "alpha",
        "reply one",
    ], after.describe()


@pytest.mark.probe_env(models=[CONTINUE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_rewind_then_continue_chain_order(probe: Probe) -> None:
    """回退后继续发送的链序（spec: 回退后继续发送的链序）。

    WHEN rewind 后发送一条新消息并完成一轮
    THEN 断言通过：新消息链序接在复制行之后（下轮请求上下文与"分叉点"语义一致）；
    不变量自动检查通过。
    """
    session = await _three_turns(probe, CONTINUE_MODEL)
    before = probe.history(session)
    target = before.messages()[2]  # 用户消息 "beta"

    await session.rewind(target["uuid"])
    rewind_view = probe.history(session)
    material = assert_rewind_transition(before, rewind_view, target["uuid"])

    result = await session.chat("beta2")
    assert result.data["result"] == "reply four", result.data
    after = probe.history(session)

    # 链序：复制行 → （新轮的 user_message_accepted / turn_started 事件）→ 新消息
    # → 新回复；新消息是复制行的后代。
    new_user = after.messages()[2]
    assert new_user["content"] == "beta2", after.describe()
    assert new_user["uuid"] != target["uuid"], "新消息必须是新 uuid"
    from_copy = after.chain_ending_at(new_user["uuid"])
    from_copy_uuids = [record["uuid"] for record in from_copy]
    assert material["copy_uuid"] in from_copy_uuids, after.describe()
    assert from_copy_uuids[-1] == new_user["uuid"]
    copy_position = from_copy_uuids.index(material["copy_uuid"])
    assert all(is_event(record) for record in from_copy[copy_position + 1 : -1]), (
        after.describe()
    )

    assert [message["content"] for message in after.messages()] == [
        "alpha",
        "reply one",
        "beta2",
        "reply four",
    ], after.describe()
    assert after.messages()[1]["uuid"] == material["copy_uuid"]
    assert after.tip_uuid == after.last_record_uuid

    # 下轮请求上下文 = 分叉点语义前缀 + 新消息（旧分支的 beta / reply two / gamma /
    # reply three 一律不出现）。
    assert probe.requests.count(CONTINUE_MODEL) == 4, probe.requests.summary()
    context = probe.context(CONTINUE_MODEL, 3)
    context.assert_prefix_like(["user: alpha", "assistant: reply one", "user: beta2"])
    assert context.role_sequence() == ["user", "assistant", "user"], (
        context.role_sequence()
    )
    body = json.dumps(context.body, ensure_ascii=False)
    for abandoned in ("reply two", "gamma", "reply three"):
        assert abandoned not in body, (abandoned, context.describe())


@pytest.mark.probe_env(models=[EVENT_PARENT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_rewind_skips_event_ancestors(probe: Probe) -> None:
    """回退边界跳过事件节点（spec: 回退边界跳过事件节点）。

    WHEN 目标消息的直接 parent 是事件记录（如 diff / ask）
    THEN 断言通过：复制源取到最近 Message 而非事件节点；链形状断言通过。

    第二轮用户消息紧随上一轮的 ``done``，最近 Message 祖先是上一条 assistant 回复。
    """
    probe.register(
        EVENT_PARENT_MODEL,
        Turn.of(text="reply one"),
        Turn.of(text="reply two"),
    )
    session = await probe.session(model=EVENT_PARENT_MODEL)
    await session.chat("alpha")
    await session.chat("beta")

    before = probe.history(session)
    target = before.messages()[2]  # 第二轮用户消息 "beta"
    parent = before.by_uuid[target["parent_uuid"]]
    assert is_event(parent), before.describe()
    assert parent["type"] == "done", parent

    response = await session.rewind(target["uuid"])
    after = probe.history(session)
    material = assert_rewind_transition(before, after, target["uuid"])

    assert response["draft"] == "beta"
    assert material["mode"] == "copy", material
    assert material["skipped_event_uuids"], (
        "目标上方应当有事件节点被跳过：" + before.describe()
    )
    assert parent["uuid"] in material["skipped_event_uuids"], material
    for skipped in material["skipped_event_uuids"]:
        assert is_event(before.by_uuid[skipped]), skipped

    # 复制源 = 最近的 Message 祖先（而不是被跳过的事件节点）。
    source = before.messages()[1]
    assert material["source_uuid"] == source["uuid"], material
    copy = after.active_chain()[-1]
    assert copy["role"] == source["role"] == "assistant", copy
    assert copy["content"] == source["content"] == "reply one", copy
    assert copy["uuid"] != parent["uuid"], "复制行不得复用事件节点身份"
    assert copy["parent_uuid"] == source["parent_uuid"], copy
    assert [message["content"] for message in after.messages()] == [
        "alpha",
        "reply one",
    ], after.describe()


@pytest.mark.probe_env(models=[ROOT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_rewind_to_root(probe: Probe) -> None:
    """回退到根（spec: 回退到根）。

    WHEN 对首条用户消息执行 rewind
    THEN 断言通过：活跃链回到根语义（``[rewind_to_root]`` 或等价行为，形态以实跑
    为准并在场景中记录）；后续可继续对话且不变量通过。

    实跑形态（记录）：首条用户消息的最近 Message 祖先不存在（其上方只有
    ``user_message_accepted`` 事件），实现写入哨兵节点 ``role="system"`` /
    ``content="[rewind_to_root]"`` / 无 parent；活跃链消息层面只剩这一个节点。
    """
    probe.register(
        ROOT_MODEL,
        Turn.of(text="reply one"),
        Turn.of(text="reply two"),
        Turn.of(text="reply three"),
    )
    session = await probe.session(model=ROOT_MODEL)
    await session.chat("alpha")
    await session.chat("beta")

    before = probe.history(session)
    target = before.messages()[0]  # 首条用户消息 "alpha"

    response = await session.rewind(target["uuid"])
    after = probe.history(session)
    material = assert_rewind_transition(before, after, target["uuid"])

    assert response["draft"] == material["expected_draft"] == "alpha"
    assert material["mode"] == "root", material
    assert material["source_uuid"] is None, material
    assert material["copy_uuid"] == after.tip_uuid

    chain = after.active_chain()
    assert len(chain) == 1, after.describe()
    sentinel = chain[0]
    assert sentinel["role"] == "system", sentinel
    assert sentinel["content"] == "[rewind_to_root]", sentinel
    assert not sentinel.get("parent_uuid"), sentinel
    assert after.messages() == chain

    # 后续可继续对话：新消息接在根语义节点之后。
    result = await session.chat("fresh start")
    assert result.data["result"] == "reply three", result.data
    continued = probe.history(session)
    assert [message["content"] for message in continued.messages()] == [
        "[rewind_to_root]",
        "fresh start",
        "reply three",
    ], continued.describe()
    assert continued.messages()[0]["uuid"] == sentinel["uuid"]
    continued.assert_chain_invariants()

    # 下轮请求：旧对话（alpha / beta / reply one / reply two）全部不在上下文里。
    assert probe.requests.count(ROOT_MODEL) == 3, probe.requests.summary()
    context = probe.context(ROOT_MODEL, 2)
    body = json.dumps(context.body, ensure_ascii=False)
    for abandoned in ("alpha", "beta", "reply one", "reply two"):
        assert abandoned not in body, (abandoned, context.describe())
    assert context.messages[-1].content == "fresh start", context.describe()


COMPACT_REWIND_MODEL = "probe/rewind-after-compact"
COMPACT_REWIND_SUMMARY = "Task: answer the user."


@pytest.mark.probe_env(models=[COMPACT_REWIND_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_rewind_after_compact_keeps_region_reachable(probe: Probe) -> None:
    """压缩后回退到"压缩后的第一条消息"：候选不塌、区间不复活（红线）。

    WHEN 压缩（整窗 → 摘要节点）后回退到紧随摘要的那条消息
    THEN 回退行 = 摘要节点的副本且**带上 unzip**：压缩前区间与 `[Compact]`
    标记仍是回退 / 分叉候选（旧实现丢 unzip → 候选塌成只剩 `(current)`）；
    同时活跃链只有回退行——被压缩区间在记录里、不在链上。
    """
    probe.register(
        COMPACT_REWIND_MODEL,
        Turn.of(text="reply one"),
        Turn.of(text=f"<summary>{COMPACT_REWIND_SUMMARY}</summary>"),
        Turn.of(text="post compact reply"),
        Turn.of(text="restart reply"),
    )
    session = await probe.session(model=COMPACT_REWIND_MODEL)
    await session.chat("alpha")
    await session.compact()
    await session.watch.expect("compact_done", within=15)
    await session.chat("gamma")  # 压缩后的第一条消息（parent = 摘要节点）

    before = probe.history(session)
    targets_before = [
        target["content"] for target in (await session.branches())["targets"]
    ]
    gamma = next(
        target
        for target in (await session.branches())["targets"]
        if target["content"] == "gamma"
    )

    response = await session.rewind(gamma["uuid"])
    assert response["draft"] == "gamma"
    after = probe.history(session)
    material = assert_rewind_transition(before, after, gamma["uuid"])
    assert material["mode"] == "copy", material

    rewind_row = after.by_uuid[material["copy_uuid"]]
    assert rewind_row["content"].startswith("[Compact]"), rewind_row
    assert rewind_row.get("unzip_last_uuid") is not None, rewind_row
    # usage 边界跟着走：回退行是新链的根，边界重设为自己——继承压缩节点那份旧边界
    # 会指向已被这次回退剪掉的节点，让 token 口径永久退回估算（issue #247）。
    assert rewind_row.get("usage_boundary_uuid") == rewind_row["uuid"], rewind_row

    # 候选保持完整：压缩前的 User Message 与 [Compact] 标记都还在
    targets_after = [
        target["content"] for target in (await session.branches())["targets"]
    ]
    assert "alpha" in targets_after, (targets_before, targets_after)
    assert any(target.startswith("[Compact]") for target in targets_after), (
        targets_before,
        targets_after,
    )

    # 活跃链 = 回退行（区间在记录里，不上链）
    assert [message["content"] for message in after.messages()] == [
        rewind_row["content"]
    ], after.describe()

    # 回退后继续：新消息接在回退行之后，区间始终不进链
    await session.chat("restart")
    request = probe.last_request(COMPACT_REWIND_MODEL).context()
    assert [message.content for message in request.messages] == [
        rewind_row["content"],
        "restart",
    ], request.describe()
    assert [message["content"] for message in probe.history(session).messages()] == [
        rewind_row["content"],
        "restart",
        "restart reply",
    ], probe.history(session).describe()


REWIND_TOKENS_MODEL = "probe/rewind-token-baseline"
REWIND_TOKENS_SUMMARY = "Task: answer the user. State: two turns done."

#: 双阈值（apply = 窗口，early = 窗口 − 保留区 = 600）。
TOKENS_CONTEXT_WINDOW = 1000
TOKENS_KEEP_RECENT = 400
TOKENS_COMPACT_WINDOW = TOKENS_CONTEXT_WINDOW - TOKENS_KEEP_RECENT

#: 压缩前窗口 / 回退之后那一轮的服务端口径。
PRE_COMPACT_TOKENS = 1100
POST_REWIND_TOKENS = 300


@pytest.mark.probe_env(
    models=[REWIND_TOKENS_MODEL],
    context_window_tokens=TOKENS_CONTEXT_WINDOW,
    keep_recent_tokens=TOKENS_KEEP_RECENT,
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_rewind_keeps_token_baseline_recoverable(probe: Probe) -> None:
    """压缩后回退：口径不信压缩前的 usage，但下一轮真实 usage 立刻生效（红线）。

    回退是用户最常见的动作之一，它的代价必须有界：回退行边界"信任从我之后恢复"
    （`usage_boundary_uuid` = 自己），所以

    - 回退当下：链上残留的保留区 usage 是**压缩前**窗口的，`/api/session/info` 的
      `context_stats.total_tokens` 必须是压缩后窗口的估算（不是 1100）；
    - 下一轮服务端回带 usage 之后：口径立刻回到服务端值（不是永久停在估算）。
    """
    script = (
        Turn.of(text="reply one", usage=Usage(prompt_tokens=PRE_COMPACT_TOKENS)),
        Turn.of(
            text=f"<summary>{REWIND_TOKENS_SUMMARY}</summary>",
            usage=Usage(prompt_tokens=PRE_COMPACT_TOKENS),
        ),
        Turn.of(
            text=f"<summary>{REWIND_TOKENS_SUMMARY}</summary>",
            usage=Usage(prompt_tokens=PRE_COMPACT_TOKENS),
        ),
        Turn.of(
            text="post compact reply", usage=Usage(prompt_tokens=PRE_COMPACT_TOKENS)
        ),
        Turn.of(
            text="after rewind reply", usage=Usage(prompt_tokens=POST_REWIND_TOKENS)
        ),
    )
    probe.register(REWIND_TOKENS_MODEL, *script)
    session = await probe.session(model=REWIND_TOKENS_MODEL)
    await session.chat("alpha")
    await session.chat("beta")
    await wait_pending(probe, session)
    await session.chat("gamma")  # 换入 + 本轮回复

    gamma = next(
        target
        for target in (await session.branches())["targets"]
        if target["content"] == "gamma"
    )
    response = await session.rewind(gamma["uuid"])
    assert response["draft"] == "gamma", response
    after = probe.history(session)
    rewind_row = after.active_chain()[-1]
    assert rewind_row["usage_boundary_uuid"] == rewind_row["uuid"], rewind_row

    info = await session.info()
    assert info["context_stats"]["total_tokens"] < TOKENS_COMPACT_WINDOW, info[
        "context_stats"
    ]

    result = await session.chat("delta")
    assert result.data["result"] == "after rewind reply", result.data
    info = await session.info()
    assert info["context_stats"]["total_tokens"] == POST_REWIND_TOKENS, info[
        "context_stats"
    ]


#: pending 期间 rewind 场景的私有 model 名。
PENDING_REWIND_MODEL = "probe/rewind-discards-pending"
PENDING_REWIND_SUMMARY = "Task: answer the user. State: two turns done."


def _summary_looking() -> str:
    """压缩调用与主调用**共用**的一段文本（两者并发，谁先到假 Provider 不确定）。"""
    return f"<summary>{PENDING_REWIND_SUMMARY}</summary>"


@pytest.mark.probe_env(
    models=[PENDING_REWIND_MODEL],
    context_window_tokens=TOKENS_CONTEXT_WINDOW,
    keep_recent_tokens=TOKENS_KEEP_RECENT,
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_rewind_discards_the_pending_compaction(probe: Probe) -> None:
    """待生效的摘要被 rewind 剪断 → 下一次组装就作废，不让 early 压缩停摆（红线）。

    pending 的区间是"触发那次测量覆盖的前缀"，回退到区间里的一条会让它的末端离链
    （`rewind` 用父节点的副本替换父节点）。这个 pending 再也不可能换入，但换入判定要等
    窗口涨到 `context_window`——在那之前"有 pending 就提前返回"的组装路径会一直挡着新的
    early 压缩，于是回退之后这一轮压缩停摆，直到上下文已经顶满窗口。

    WHEN 后台压缩待生效时 rewind，随后两轮重新把口径顶过 early 阈值
    THEN 第一次组装就丢掉悬空的 pending（aux 清空）；第二次组装按新窗口重新触发压缩
         （第二次非流式调用），而不是一路空等到 apply 阈值。
    """
    script = (
        Turn.of(text="reply one", usage=Usage(prompt_tokens=300)),
        Turn.of(text="reply two", usage=Usage(prompt_tokens=900)),
        Turn.of(text=_summary_looking(), usage=Usage(prompt_tokens=1200)),
        Turn.of(text=_summary_looking(), usage=Usage(prompt_tokens=1200)),
        Turn.of(text="reply delta", usage=Usage(prompt_tokens=700)),
        Turn.of(text=_summary_looking(), usage=Usage(prompt_tokens=800)),
        Turn.of(text=_summary_looking(), usage=Usage(prompt_tokens=800)),
    )
    probe.register(PENDING_REWIND_MODEL, *script)
    session = await probe.session(model=PENDING_REWIND_MODEL)
    await session.chat("alpha")
    await session.chat("beta")
    await session.chat("gamma")
    await wait_pending(probe, session)

    # 回退到 "beta"（区间里的一条）：回退行是 "reply one" 的副本 —— 被摘要区间的末端
    # （"beta"）因此离链，pending 再也不可能换入。
    beta = next(
        target
        for target in (await session.branches())["targets"]
        if target["content"] == "beta"
    )
    await session.rewind(beta["uuid"])

    def compact_calls() -> list:
        return [
            request
            for request in probe.requests_for(PENDING_REWIND_MODEL)
            if not request.stream
        ]

    # 回退重置了口径（边界在回退行上），这一轮还没有可采信的 usage → 只丢 pending。
    await session.chat("delta")
    assert probe.history(session).aux(PENDING_KEY) is None
    assert len(compact_calls()) == 1, probe.requests.summary()

    # 这一轮口径 700 跨过 early（600）→ 重新触发压缩（而不是被悬空的 pending 挡住）。
    await session.chat("epsilon")
    await wait_pending(probe, session)
    assert len(compact_calls()) == 2, probe.requests.summary()


@pytest.mark.probe_env(models=[ORIGIN_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_rewind_copy_keeps_the_sender_fact(probe: Probe) -> None:
    """回退行照抄**消息属性**：发送方（origin）跟着走，模型请求仍有归属行。

    WHEN 一条带 `origin_session_id` 的 user 消息之后收到回复，再回退到那条回复
    THEN 复制行（= 那条 user 消息）带同一个 origin；回退后的模型请求里该 user
         文本仍以归属行开头——「事实随消息走」在 /rewind 之后依然成立。
    """
    probe.register(ORIGIN_MODEL, *[Turn.of(text=f"ack {index}") for index in range(3)])
    session = await probe.session(model=ORIGIN_MODEL)
    caller = "20261015-211837-caller"
    await probe.driver_required.http.request(
        "POST",
        "/api/session/send",
        body={
            "session_id": session.session_id,
            "content": "report back",
            "origin_session_id": caller,
        },
    )
    result = await session.watch.expect(["turn_result", "error"], within=60)
    assert result.type == "turn_result", result.data
    await session.chat("keep going")

    before = probe.history(session)
    origin_row = before.messages()[0]
    assert (origin_row["origin_session_id"], origin_row["sender"]) == (caller, "agent")
    reply = before.messages()[1]

    await session.rewind(reply["uuid"])

    copy = probe.history(session).active_chain()[-1]
    assert copy["role"] == "user", copy
    assert copy["content"] == "report back", copy
    assert (copy["origin_session_id"], copy["sender"]) == (caller, "agent")
    # 与 `test_middle_rewind_chain_shape_and_draft` 同一判据（两个方向都钉）。
    assert set(copy) - {"usage_boundary_uuid"} <= set(origin_row), sorted(
        set(copy) - set(origin_row)
    )
    assert set(origin_row) - set(copy) <= {"usage", "stop_reason", "ts"}, sorted(
        set(origin_row) - set(copy)
    )

    # 模型侧：回退之后的请求里，那条 user 文本仍以归属行开头。
    await session.chat("after rewind")
    wire_users = [
        message.content
        for message in probe.last_request(ORIGIN_MODEL).context().messages
        if message.role == "user"
    ]
    assert any(
        user.startswith(f"{ATTRIBUTION_PREFIX}{caller}\n\n") for user in wire_users
    ), wire_users
