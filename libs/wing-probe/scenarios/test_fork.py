"""fork 红线场景。

覆盖的断言点：

- ``test_fork_chain_integrity_and_uuid_remap``：分叉链完整性与 uuid 重映射——子链 =
  源链前缀（不含目标）、uuid 全量重映射且与源无交集、事件随行、不变量通过；
- ``test_fork_metadata_snapshot``：分叉 metadata 快照——``metadata.json`` 含
  ``forked_from`` / ``workspace`` / ``template_name`` / 模型与 provider 快照；
- ``test_fork_isolation_and_evolution_equivalence``：隔离与演进等价（双写对账）——
  双方各自请求的上下文与各自链一致（子侧首个请求 == fork 点的语义前缀）；一侧的
  继续不影响另一侧的链与请求。

metadata 断言口径（实施期事实口径 3）：子侧记录的是 **fork 时刻的快照**，源侧之后
的变更会漂移，因此这里直接断言子侧值 == 场景预期（模型 / workspace / 模板）与源
session id（``forked_from``），而不是"子侧 == 源侧当前值"。
"""

from __future__ import annotations

import json
from datetime import datetime

import pytest

from wing_probe import (
    FORK_METADATA_FIELDS,
    HistoryView,
    Probe,
    Session,
    Turn,
    Usage,
    assert_fork_of,
    compact_node_text,
    fork_metadata,
    node_semantics,
    wait_pending,
)

INTEGRITY_MODEL = "probe/fork-integrity"
METADATA_MODEL = "probe/fork-metadata"
ISOLATION_MODEL = "probe/fork-isolation"


async def _two_turns(probe: Probe, model: str) -> Session:
    """两轮对话（alpha / beta），返回会话句柄——fork 素材。"""
    probe.register(
        model,
        Turn.of(text="reply one"),
        Turn.of(text="reply two"),
        Turn.of(text="reply three"),
        Turn.of(text="reply four"),
    )
    session = await probe.session(model=model)
    await session.chat("alpha")
    await session.chat("beta")
    return session


def _fingerprint(view: HistoryView) -> list[str]:
    """全量记录指纹（隔离断言用：逐条记录逐字段对比）。"""
    return [
        json.dumps(record, ensure_ascii=False, sort_keys=True)
        for record in view.records
    ]


@pytest.mark.probe_env(models=[INTEGRITY_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_fork_chain_integrity_and_uuid_remap(probe: Probe) -> None:
    """分叉链完整性与 uuid 重映射（spec: 分叉链完整性与 uuid 重映射）。

    WHEN 在中间消息处 fork
    THEN 断言通过：子链 = 源链前缀（不含目标）；uuid 全量重映射且与源无交集；
    事件随行；不变量自动检查通过。
    """
    session = await _two_turns(probe, INTEGRITY_MODEL)
    source = probe.history(session)
    source_chain_uuids = [record["uuid"] for record in source.active_chain()]
    target = source.messages()[2]  # 第二轮用户消息 "beta"
    prefix_end = source_chain_uuids.index(target["uuid"])

    child = await session.fork(target["uuid"])
    child_view = probe.history(child)

    fork_call = probe.last_http_call(path="/api/session/fork")
    assert fork_call is not None and fork_call.status == 200, fork_call
    assert child.session_id in [item.session_id for item in probe.sessions]
    material = assert_fork_of(source, child_view, target["uuid"])
    assert child.response["draft"] == material["expected_draft"] == "beta"

    # 子链 == 源链中目标之前的完整前缀（含事件节点，共 N 个）。
    assert material["prefix_length"] == prefix_end == len(material["uuid_map"])
    assert material["chain_length"] == prefix_end, child_view.describe()
    assert [record["uuid"] for record in child_view.active_chain()] == [
        material["uuid_map"][uuid] for uuid in source_chain_uuids[:prefix_end]
    ], child_view.describe()
    assert child_view.tip_uuid == child_view.last_record_uuid

    # uuid 全量重映射：与源记录集零交集。
    assert not (set(child_view.by_uuid) & set(source.by_uuid)), sorted(
        set(child_view.by_uuid) & set(source.by_uuid)
    )

    # 事件随行：前缀窗口内的事件逐条等价（按 type + 顺序）。
    source_events = [
        record
        for record in source.active_chain()[:prefix_end]
        if record["role"] == "event"
    ]
    child_events = [
        record for record in child_view.active_chain() if record["role"] == "event"
    ]
    assert [record["type"] for record in child_events] == [
        record["type"] for record in source_events
    ], child_view.describe()
    assert child_events, "前缀里应当有事实事件（用户消息确认 / turn 边界）"
    for expected, actual in zip(source_events, child_events):
        assert node_semantics(expected) == node_semantics(actual), (expected, actual)

    # typed 写入的 assistant 经 raw fork 复制，块内容保持一致。
    source_reply = next(r for r in source.records if r["role"] == "assistant")
    child_uuid = material["uuid_map"][source_reply["uuid"]]
    child_reply = next(r for r in child_view.records if r["uuid"] == child_uuid)
    assert child_reply["content_blocks"] == source_reply["content_blocks"]
    for reply in (source_reply, child_reply):
        assert {"content", "reasoning_content", "tool_calls"}.isdisjoint(reply), reply

    # 目标及其后续不随 fork 走。
    assert target["uuid"] not in child_view.by_uuid
    assert "gamma" not in [message["content"] for message in child_view.messages()]
    child_view.assert_chain_invariants()
    child_view.assert_tool_pairing()
    child_view.assert_no_transient_records()


@pytest.mark.probe_env(models=[METADATA_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_fork_metadata_snapshot(probe: Probe) -> None:
    """分叉 metadata 快照（spec: 分叉 metadata 快照）。

    WHEN fork 出新会话
    THEN 断言通过：``metadata.json`` 含 ``forked_from``（源 id）/ ``workspace`` /
    ``template_name`` / 模型与 provider 快照。
    """
    session = await _two_turns(probe, METADATA_MODEL)
    source = probe.history(session)
    target = source.messages()[2]

    child = await session.fork(target["uuid"])

    metadata_path = child.session_dir / "metadata.json"
    assert metadata_path.is_file(), sorted(
        item.name for item in child.session_dir.iterdir()
    )
    metadata = fork_metadata(child.session_dir, require=FORK_METADATA_FIELDS)

    assert metadata["forked_from"] == session.session_id
    assert metadata["workspace"] == str(session.workspace)
    assert metadata["template_name"] == "default"
    assert metadata["model_id"] == METADATA_MODEL
    assert metadata["model_name"] == METADATA_MODEL
    assert metadata["provider_name"] == "probe"
    assert datetime.fromisoformat(metadata["last_interaction"]), metadata

    # metadata 是"fork 时刻一次写全"的快照：子侧不依赖源侧后续状态。
    assert set(FORK_METADATA_FIELDS) <= set(metadata), sorted(metadata)
    assert json.loads(metadata_path.read_text(encoding="utf-8")) == metadata

    # 链侧同样成立（metadata 与链是同一次 fork 的产物）。
    child_view = probe.history(child)
    material = assert_fork_of(source, child_view, target["uuid"])
    assert material["child_metadata"] == metadata
    assert child_view.metadata() == metadata


@pytest.mark.probe_env(models=[ISOLATION_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_fork_isolation_and_evolution_equivalence(probe: Probe) -> None:
    """隔离与演进等价（双写对账）（spec: 隔离与演进等价（双写对账））。

    WHEN fork 后源与子各继续一轮对话
    THEN 断言通过：双方各自请求的上下文与各自链一致（子侧首个请求 == fork 点的
    语义前缀）；一侧的继续不影响另一侧的链与请求。
    """
    session = await _two_turns(probe, ISOLATION_MODEL)
    source = probe.history(session)
    target = source.messages()[2]  # 用户消息 "beta"

    child = await session.fork(target["uuid"])
    child_at_fork = probe.history(child)
    source_at_fork = probe.history(session)

    # 源先继续一轮……
    assert (await session.chat("src-next")).data["result"] == "reply three"
    source_after = probe.history(session)
    child_untouched = probe.history(child)

    # ……子侧的链与请求完全没被源侧演进影响。
    assert _fingerprint(child_untouched) == _fingerprint(child_at_fork), (
        "源侧继续对话改动了子侧链"
    )
    requests = probe.requests_for(ISOLATION_MODEL)
    assert len(requests) == 3, probe.requests.summary()
    assert all("child-next" not in json.dumps(item.body) for item in requests)

    # 子侧再继续一轮……
    assert (await child.chat("child-next")).data["result"] == "reply four"
    child_after = probe.history(child)
    source_untouched = probe.history(session)

    # ……源侧的链与请求完全没被子侧演进影响。
    assert _fingerprint(source_untouched) == _fingerprint(source_after), (
        "子侧继续对话改动了源侧链"
    )

    # 双写对账：子侧首个请求 == fork 点的语义前缀 + 子侧新消息。
    requests = probe.requests_for(ISOLATION_MODEL)
    assert len(requests) == 4, probe.requests.summary()
    source_request = next(
        item for item in requests if "src-next" in json.dumps(item.body)
    )
    child_request = next(
        item for item in requests if "child-next" in json.dumps(item.body)
    )
    source_context = source_request.context()
    child_context = child_request.context()

    child_context.assert_prefix_like(
        ["user: alpha", "assistant: reply one", "user: child-next"]
    )
    assert child_context.role_sequence() == ["user", "assistant", "user"], (
        child_context.role_sequence()
    )
    source_context.assert_prefix_like(
        [
            "user: alpha",
            "assistant: reply one",
            "user: beta",
            "assistant: reply two",
            "user: src-next",
        ]
    )

    # 两侧请求的前缀（fork 点）语义等价——uuid 不同、上下文一致。
    shared = min(len(child_context.messages), len(source_context.messages)) - 1
    assert shared == 2, (child_context.describe(), source_context.describe())
    for position in range(shared):
        left = child_context.messages[position]
        right = source_context.messages[position]
        assert (left.role, left.content) == (right.role, right.content), (
            position,
            left.summary(),
            right.summary(),
        )
    assert not (set(child_at_fork.by_uuid) & set(source_at_fork.by_uuid)), (
        "fork 之后两侧记录集必须 uuid 不相交"
    )

    # 各自链与各自请求一致（最后一次请求的尾部 == 该链的 Message 投影）。
    assert [message["content"] for message in child_after.messages()] == [
        "alpha",
        "reply one",
        "child-next",
        "reply four",
    ], child_after.describe()
    assert [message["content"] for message in source_after.messages()] == [
        "alpha",
        "reply one",
        "beta",
        "reply two",
        "src-next",
        "reply three",
    ], source_after.describe()
    assert child_context.texts("user") == ["alpha", "child-next"], (
        child_context.describe()
    )
    assert source_context.texts("user") == ["alpha", "beta", "src-next"], (
        source_context.describe()
    )
    assert "reply two" not in json.dumps(child_context.body), child_context.describe()
    assert "child-next" not in json.dumps(source_context.body), (
        source_context.describe()
    )


COMPACT_FORK_MODEL = "probe/fork-after-compact"
COMPACT_FORK_SUMMARY = "Task: answer the user. State: two turns done."


@pytest.mark.probe_env(models=[COMPACT_FORK_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_fork_after_compact_keeps_region_out_of_context(probe: Probe) -> None:
    """compact 后 fork：被压缩区间随行走（回得去）但不上链 / 不进请求（红线）。

    WHEN 会话压缩（整窗 → 摘要节点）后 fork at ``current``
    THEN 断言通过：
    - 子会话**记录**含压缩前区间（fork 候选与源会话一致：仍能回到压缩前的
      User Message）；
    - 子会话**活跃链**从摘要节点起：请求里不出现压缩前区间的任何内容
      （"复活已摘要历史 / 请求前缀与源会话分叉"的回归点——旧实现按
      ``walk_full_chain`` 把区间捞回活跃链，或在内存里把拷贝列表直接当活跃链）。
    """
    probe.register(
        COMPACT_FORK_MODEL,
        Turn.of(text="reply one"),
        Turn.of(text="reply two"),
        Turn.of(text=f"<summary>{COMPACT_FORK_SUMMARY}</summary>"),
        Turn.of(text="post compact reply"),
        Turn.of(text="child reply"),
    )
    session = await probe.session(model=COMPACT_FORK_MODEL)
    await session.chat("alpha")
    await session.chat("beta")
    await session.compact()
    await session.watch.expect("compact_done", within=15)
    await session.chat("gamma")

    source = probe.history(session)
    compact_node = source.messages()[0]
    assert compact_node["content"].startswith("[Compact]"), compact_node
    assert compact_node["role"] == "user", compact_node

    source_branches = [
        target["content"] for target in (await session.branches())["targets"]
    ]
    assert "alpha" in source_branches and "beta" in source_branches, source_branches
    # 压缩节点本身也是候选（user 消息，正文带 [Compact] 前缀；候选正文按 [:100] 截断）
    assert compact_node["content"][:100] in source_branches, source_branches

    child = await session.fork("current")
    assert_fork_of(source, probe.history(child), "current")

    # 记录：压缩前区间随行走（可回退 / 可再分叉）
    child_view = probe.history(child)
    child_contents = [record["content"] for record in child_view.message_records()]
    assert {"alpha", "reply one", "beta", "reply two"} <= set(child_contents), (
        child_view.describe()
    )
    # 回得去：fork 候选与源会话一致（含压缩前的 User Message 与 [Compact] 标记）
    child_branches = [
        target["content"] for target in (await child.branches())["targets"]
    ]
    assert child_branches == source_branches, (source_branches, child_branches)

    await child.chat("child-next")
    # 活跃链 = 摘要 + tail + 子会话自己的轮次（压缩前区间不上链）
    assert [message["content"] for message in probe.history(child).messages()] == [
        compact_node["content"],
        "gamma",
        "post compact reply",
        "child-next",
        "child reply",
    ], probe.history(child).describe()

    # live == 文件：网关**内存态**上下文窗口与 history.jsonl 的活跃链一致
    # （旧实现 extend_detached 把拷来的列表直接当活跃链，正是在这里分叉：
    #  文件侧正确、内存侧复活了压缩前区间）。
    detail = await child.get()
    live = [(message["role"], message.get("content")) for message in detail["messages"]]
    on_disk = [
        (message["role"], message.get("content"))
        for message in probe.history(child).messages()
    ]
    assert live == on_disk, (live, on_disk)

    # 请求级红线：子会话请求与源会话请求共享前缀（system + 摘要），
    # 且压缩前区间（alpha / beta / reply one / reply two）一个都不出现。
    source_ctx = probe.context(COMPACT_FORK_MODEL, 3)  # 源会话 "gamma" 请求
    child_ctx = probe.context(COMPACT_FORK_MODEL, 4)  # 子会话 "child-next" 请求
    assert source_ctx.system == child_ctx.system, (
        source_ctx.describe(),
        child_ctx.describe(),
    )
    assert source_ctx.messages[0].content == child_ctx.messages[0].content, (
        source_ctx.describe(),
        child_ctx.describe(),
    )
    child_body = json.dumps(child_ctx.body, ensure_ascii=False)
    for compressed in ("alpha", "reply one", "reply two"):
        assert compressed not in child_body, (compressed, child_ctx.describe())
    # 压缩前的最后一条用户原话以 last-user 槽留在节点正文里（模板要保住的事实），
    # 被摘掉的是它作为**消息**的存在。
    assert compact_node["content"] == compact_node_text(
        COMPACT_FORK_SUMMARY, last_user="beta"
    ), compact_node
    assert child_ctx.messages[0].content == compact_node["content"], (
        child_ctx.describe()
    )
    assert [message.content for message in child_ctx.messages[1:]] == [
        "gamma",
        "post compact reply",
        "child-next",
    ], child_ctx.describe()
    assert "gamma" in child_body and "child-next" in child_body, child_ctx.describe()


PRECOMPACT_FORK_MODEL = "probe/fork-pre-compact"


@pytest.mark.probe_env(models=[PRECOMPACT_FORK_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_fork_at_pre_compact_message_ignores_the_compaction(probe: Probe) -> None:
    """从压缩前的 User Message fork：子会话里"压缩仿佛没发生过"（红线）。

    WHEN 先压缩，再选压缩前的 user 消息 fork
    THEN 子会话记录 = 该消息之前的记录（压缩节点是后来追加的 → 被切在前缀之外），
    活跃链 = 压缩前的链（不带摘要节点），draft = 目标内容——「从任何一条 User
    Message 都能 fork」的产品语义靠这条保证。
    """
    probe.register(
        PRECOMPACT_FORK_MODEL,
        Turn.of(text="reply one"),
        Turn.of(text="reply two"),
        Turn.of(text=f"<summary>{COMPACT_FORK_SUMMARY}</summary>"),
        Turn.of(text="post compact reply"),
    )
    session = await probe.session(model=PRECOMPACT_FORK_MODEL)
    await session.chat("alpha")
    await session.chat("beta")
    await session.compact()
    await session.watch.expect("compact_done", within=15)
    await session.chat("gamma")

    source = probe.history(session)
    targets = (await session.branches())["targets"]
    beta = next(target for target in targets if target["content"] == "beta")

    child = await session.fork(beta["uuid"])
    assert child.response["draft"] == "beta"
    assert_fork_of(source, probe.history(child), beta["uuid"])

    child_view = probe.history(child)
    # 活跃链 = 压缩前的链（alpha / reply one），不带摘要节点
    assert [message["content"] for message in child_view.messages()] == [
        "alpha",
        "reply one",
    ], child_view.describe()
    contents = [record["content"] for record in child_view.message_records()]
    assert not any(
        isinstance(content, str) and content.startswith("[Compact]")
        for content in contents
    ), child_view.describe()
    assert [target["content"] for target in (await child.branches())["targets"]] == [
        "alpha",
        "(current)",
    ], child_view.describe()


@pytest.mark.probe_env(models=[COMPACT_FORK_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_fork_at_compact_node_carries_the_summary_as_draft(probe: Probe) -> None:
    """fork 目标是压缩节点时，draft 把摘要正文原样交给 HTTP 面。

    压缩节点是一条 user 消息（扁平 ``content`` 是唯一存储），而 ``draft`` 走
    ``Message`` 访问器——record → draft → ``ForkSessionResponse`` 这条链路必须
    把摘要文本原样交给客户端（CLI / SDK 用它重发被 fork 的那条）。
    """
    probe.register(
        COMPACT_FORK_MODEL,
        Turn.of(text="reply one"),
        Turn.of(text=f"<summary>{COMPACT_FORK_SUMMARY}</summary>"),
    )
    session = await probe.session(model=COMPACT_FORK_MODEL)
    await session.chat("alpha")
    await session.compact()
    await session.watch.expect("compact_done", within=15)

    source = probe.history(session)
    compact_node = source.messages()[0]
    assert compact_node["content"].startswith("[Compact]"), compact_node
    assert compact_node["role"] == "user", compact_node
    # 落盘记录就是那条 user 消息：正文即摘要（不是 assistant 的块数组派生物）
    raw = next(r for r in source.records if r.get("uuid") == compact_node["uuid"])
    assert raw["content"] == compact_node["content"], raw

    child = await session.fork(compact_node["uuid"])
    assert child.response["draft"] == compact_node["content"], child.response
    # 目标自身不进前缀：子会话只有压缩之前的记录
    assert_fork_of(source, probe.history(child), compact_node["uuid"])


COMPACT_TAIL_FORK_MODEL = "probe/fork-compact-tail-tokens"
COMPACT_TAIL_FORK_SUMMARY = "Task: answer the user. State: two turns done."

#: 双阈值（apply = 窗口，early = 窗口 − 保留区 = 600）。
TAIL_CONTEXT_WINDOW = 1000
TAIL_KEEP_RECENT = 400
TAIL_COMPACT_WINDOW = TAIL_CONTEXT_WINDOW - TAIL_KEEP_RECENT

#: 各轮服务端回报的 prompt_tokens（**必须增长**：两个阈值与换入都锚在它上面；恒定值
#: 会让 early / apply 同时成立，压缩节奏失真——见 ``scenarios/test_auto_compact.py``）。
REPLY_ONE_TOKENS = 300
REPLY_TWO_TOKENS = 900
PRE_COMPACT_TOKENS = 1200
#: 换入之后各轮的真实 usage（口径落到它们身上才说明"信任"恢复了）。
PARENT_TOKENS = 300
CHILD_TOKENS = 500


@pytest.mark.probe_env(
    models=[COMPACT_TAIL_FORK_MODEL],
    context_window_tokens=TAIL_CONTEXT_WINDOW,
    keep_recent_tokens=TAIL_KEEP_RECENT,
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_fork_inside_retained_tail_keeps_token_baseline(probe: Probe) -> None:
    """fork 点在压缩后保留的 tail 中间：子会话的 token 口径不回落到压缩前（红线）。

    WHEN 自动压缩换入（压缩节点 + 重链接保留区），随后 fork at 保留区里的 user 消息
    THEN 子会话 ``/api/session/info`` 的 ``context_stats.total_tokens`` 是压缩后窗口
    的估算，不是保留区里那条 assistant 携带的**压缩前** ``prompt_tokens``（issue
    #247 的错口径，在子会话里第一条请求就会命中）；子会话第一轮不因此起压缩，真实
    usage 落链后口径回到服务端值。

    换入时刻的链尖（边界）落在 fork 点之后 → 指向前缀之外 → 钉到前缀末条记录
    （= 子会话活跃链尖）→ 一条都不采信。
    """
    # 口径：300 → 900 跨过 early（600），1200 跨过 apply（1000）；切点停在触发那次
    # 测量的末端（"beta"），"reply two" 的正文与之后的 turn 都留在链上。
    script = (
        Turn.of(text="reply one", usage=Usage(prompt_tokens=REPLY_ONE_TOKENS)),
        Turn.of(text="reply two", usage=Usage(prompt_tokens=REPLY_TWO_TOKENS)),
        Turn.of(
            text=f"<summary>{COMPACT_TAIL_FORK_SUMMARY}</summary>",
            usage=Usage(prompt_tokens=PRE_COMPACT_TOKENS),
        ),
        Turn.of(
            text=f"<summary>{COMPACT_TAIL_FORK_SUMMARY}</summary>",
            usage=Usage(prompt_tokens=PRE_COMPACT_TOKENS),
        ),
        Turn.of(text="post compact reply", usage=Usage(prompt_tokens=PARENT_TOKENS)),
        Turn.of(text="child reply", usage=Usage(prompt_tokens=CHILD_TOKENS)),
    )
    probe.register(COMPACT_TAIL_FORK_MODEL, *script)
    session = await probe.session(model=COMPACT_TAIL_FORK_MODEL)
    await session.chat("alpha")
    await session.chat("beta")
    await session.chat("gamma")
    # 等后台压缩把待生效状态落盘（apply 在下一轮请求里发生）。
    await wait_pending(probe, session)

    await session.chat("delta")
    source = probe.history(session)
    assert [message["content"] for message in source.messages()] == [
        compact_node_text(COMPACT_TAIL_FORK_SUMMARY, last_user="beta"),
        "reply two",
        "gamma",
        f"<summary>{COMPACT_TAIL_FORK_SUMMARY}</summary>",
        "delta",
        "post compact reply",
    ], source.describe()

    # fork 点 = 保留区里的 user 消息（活跃链上的那条，uuid 已重链接）。
    delta = next(
        target
        for target in (await session.branches())["targets"]
        if target["content"] == "delta"
    )
    child = await session.fork(delta["uuid"])

    child_view = probe.history(child)
    assert [message["content"] for message in child_view.messages()] == [
        compact_node_text(COMPACT_TAIL_FORK_SUMMARY, last_user="beta"),
        "reply two",
        "gamma",
        f"<summary>{COMPACT_TAIL_FORK_SUMMARY}</summary>",
    ], child_view.describe()
    chain = child_view.active_chain()
    # 边界钉在子会话的链尖上（指向前缀之外时不得删键——删键会退回"信任保留区"）。
    assert chain[0]["usage_boundary_uuid"] == chain[-1]["uuid"], child_view.describe()
    # 保留区里那条 assistant 的压缩前 usage 照旧随行（审计事实，不是口径）。
    assert chain[-1]["usage"]["prompt_tokens"] == PRE_COMPACT_TOKENS, (
        child_view.describe()
    )

    info = await child.info()
    assert info["context_stats"]["total_tokens"] < TAIL_COMPACT_WINDOW, info[
        "context_stats"
    ]

    await child.chat("delta")
    info = await child.info()
    assert info["context_stats"]["total_tokens"] == CHILD_TOKENS, info["context_stats"]
    # 全程只该有一次压缩调用（子会话第一轮不得因陈旧口径再压一次）。
    compact_calls = [
        request
        for request in probe.requests_for(COMPACT_TAIL_FORK_MODEL)
        if not request.stream
    ]
    assert len(compact_calls) == 1, probe.requests.summary()
    assert probe.history(child).aux("pending_compact") is None
