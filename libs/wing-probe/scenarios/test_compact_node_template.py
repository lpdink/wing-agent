"""压缩节点模板：槽位渲染的红线场景。

- **模板**：节点正文 = ``[Compact]`` 摘要 + ``last-user-message`` / ``read-files`` /
  ``modified-files`` 三个可选块，块间一个空行、顺序固定；
- **空槽整块省略**（不是渲染成空标签）——没有文件就没有那两个块，没有可继承的
  原话就没有 last-user 块；
- **last-user 三态**：本轮区间内有真实 user 消息 → 替换；没有 → 继承上一节点同名块；
  上一节点也没有 → 消失（节点不因此变长）；
- **文件清单**：只收成功的 ``Read`` / ``Write`` / ``Edit``、读改互斥（改过的不进
  read-files）、去重、``path`` 原样（不绝对化）、最近触碰在前；
- **单轮长任务**：区间首条就是上一轮压缩节点时，不得把整份摘要抄进 last-user 槽
  （否则节点随压缩次数线性膨胀）。自动压缩与手动压缩共用同一条渲染实现；
- **缓存红线**：压缩请求的消息序列仍是 ``[system] + msgs[:cut]`` **逐字节原样** +
  末尾一条 prompt，tools 声明与模型不变。

本文件用**字面量**钉住模板字节（不靠 `compact_node_text` 自证）；`compact_node_text`
只给既有场景做整节点等值断言用。
"""

from __future__ import annotations

import json

import pytest

from wing_probe import (
    COMPACT_LAST_USER_TAG,
    ContextView,
    Probe,
    ToolCall,
    Turn,
    Usage,
    compact_node_text,
)

# ── 模型旋钮（场景之间零共享） ──────────────────────────────────

EMPTY_MODEL = "probe/compact-node-empty"
TAG_MODEL = "probe/compact-node-tags"
REMINDER_MODEL = "probe/compact-node-reminder"
SLOTS_MODEL = "probe/compact-node-slots"
REPLACE_MODEL = "probe/compact-node-replace"
LONG_TASK_MODEL = "probe/compact-node-long-task"

#: 场景私有文件（相对 workspace 的路径）。
NOTES_FILE = "notes.md"
EXTRA_FILE = "extra.md"
GHOST_FILE = "ghost.md"
OUT_FILE = "out.py"

#: `Read` 的**原样**路径（模型写下的是什么，节点里就是什么）。
EXTRA_ARG = f"./{EXTRA_FILE}"

NOTES_OLD = "alpha\nbeta\n"
NOTES_NEW = "alpha\nBETA\n"


def _message_signature(context: ContextView) -> list[tuple[object, ...]]:
    """请求里每条消息的语义签名（role / 正文 / 工具配对）。

    ``cache_control`` 断点与它带来的 content 数组形态是**请求期**的序列化细节
    （每个请求各自给末条消息打标），不是上下文事实——签名取归一化后的视图。
    """
    return [
        (message.role, message.content, message.tool_call_id, message.call_ids)
        for message in context.all_messages
    ]


# ══════════════════════════════════════════════════════════════
# 1. 空槽：没有文件、没有原话 → 一个标签都不出现
# ══════════════════════════════════════════════════════════════


@pytest.mark.probe_env(models=[EMPTY_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_empty_slots_render_no_tags(probe: Probe) -> None:
    """空会话压缩：节点只有 ``[Compact]`` 摘要一行；再压一次仍然如此。

    WHEN 空会话连续手动压缩两次（第一次区间为空、第二次区间只有上一轮节点）
    THEN 两次的节点正文都只有 ``[Compact] <summary>``——没有文件就没有文件块，
    没有真实 user 原话也没有可继承的值，last-user 块随之消失。
    """
    probe.register(
        EMPTY_MODEL,
        Turn.of(text="<summary>first summary</summary>"),
        Turn.of(text="<summary>second summary</summary>"),
    )
    session = await probe.session(model=EMPTY_MODEL)

    await session.compact()
    await session.watch.expect("compact_done", within=15)
    first = probe.history(session).messages()
    assert [message["sender"] for message in first] == ["compaction"]
    assert [message["content"] for message in first] == ["[Compact] first summary"]

    await session.compact()
    await session.watch.expect("compact_done", within=15)
    second = probe.history(session).messages()
    assert [message["sender"] for message in second] == ["compaction"]
    assert [message["content"] for message in second] == ["[Compact] second summary"]
    assert "<" not in second[0]["content"], second[0]


@pytest.mark.probe_env(models=[EMPTY_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_old_history_without_sender_is_quoted_and_can_title(probe: Probe) -> None:
    probe.register(EMPTY_MODEL, Turn.of(text="<summary>new summary</summary>"))
    sid = "old-history-without-sender"
    directory = probe.env.session_dir(sid)
    directory.mkdir(parents=True)
    (directory / "metadata.json").write_text(
        json.dumps(
            {
                "model_id": EMPTY_MODEL,
                "model_name": EMPTY_MODEL,
                "provider_name": "probe",
            }
        ),
        encoding="utf-8",
    )
    words = "[Compact] ordinary text in an old record"
    (directory / "history.jsonl").write_text(
        json.dumps({"role": "user", "content": words, "uuid": "old-user"}) + "\n",
        encoding="utf-8",
    )
    session = await probe.resume(sid)

    (message,) = (await session.get())["messages"]
    assert message["content"] == words
    assert "sender" not in message
    listing = await probe.driver_required.http.request("GET", "/api/session/list")
    assert {row["id"]: row["name"] for row in listing["sessions"]}[sid] == words

    await session.compact()
    await session.watch.expect("compact_done", within=15)
    (node,) = probe.history(session).messages()
    assert node["sender"] == "compaction"
    assert node["content"] == (
        f"[Compact] new summary\n\n<last-user-message>\n{words}\n</last-user-message>"
    )


@pytest.mark.probe_env(models=[TAG_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_summary_tags_do_not_leak_into_the_node(probe: Probe) -> None:
    """模型把模板标签写进摘要：节点里只应留下模板自己生成的那一处。

    WHEN 压缩调用的响应在 ``<summary>`` 里复述了 ``<last-user-message>`` /
    ``<read-files>`` 等标签
    THEN 摘要嵌入前被剥干净：节点里 ``<last-user-message>`` 恰好一个（模板自己的，
    正文是用户原话）、``read-files`` 块压根不出现、``<summary>`` 一个都不剩——
    下一轮的继承解析因此不会被污染。
    """
    probe.register(
        TAG_MODEL,
        Turn.of(text="reply one"),
        Turn.of(
            text="<summary>Task: x <last-user-message>FAKE</last-user-message> "
            "<read-files>fake.py</read-files></summary>"
        ),
    )
    session = await probe.session(model=TAG_MODEL)
    await session.chat("alpha")

    await session.compact()
    await session.watch.expect("compact_done", within=15)

    content = probe.history(session).messages()[0]["content"]
    assert content == (
        "[Compact] Task: x FAKE fake.py\n"
        "\n"
        "<last-user-message>\n"
        "alpha\n"
        "</last-user-message>"
    ), content
    assert content.count(f"<{COMPACT_LAST_USER_TAG}>") == 1, content
    assert "<read-files>" not in content, content
    assert "<summary>" not in content, content


@pytest.mark.probe_env(models=[REMINDER_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_system_reminder_is_not_a_user_words_slot(probe: Probe) -> None:
    """工具热切换注入的 System Reminder 不进 last-user 槽：用户原话才是原话。

    WHEN 一轮对话之后热切工具集（网关以 ``role="user"`` 往链上追加一条
    ``[System Reminder]`` + 全部工具 schema），随后手动压缩
    THEN 节点正文的 last-user 槽逐字等于用户原话；reminder 的正文一个字都不出现
    （它是机器文本，几 KB 的工具清单进了槽位就等于把上下文预算钉在一段注脚上）。
    """
    user_words = "please fix the parser"
    probe.register(
        REMINDER_MODEL,
        Turn.of(text="reply one"),
        Turn.of(text="<summary>Task: fix the parser.</summary>"),
    )
    session = await probe.session(model=REMINDER_MODEL, tools=["Read", "Write", "Edit"])
    await session.chat(user_words)

    # 热切换（链非空）→ 链尾追加 System Reminder（含完整工具 schema）。
    await session.set_tools(["Read"])
    reminder = probe.history(session).messages()[-1]
    assert reminder["role"] == "user", reminder
    assert reminder["sender"] == "system"
    assert (await session.get())["messages"][-1]["sender"] == "system"
    assert reminder["content"].startswith("[System Reminder]"), reminder

    await session.compact()
    await session.watch.expect("compact_done", within=15)
    wire_messages = probe.last_request(REMINDER_MODEL).body["messages"]
    assert any(message["content"] == reminder["content"] for message in wire_messages)
    assert all("sender" not in message for message in wire_messages)

    content = probe.history(session).messages()[0]["content"]
    assert content == (
        "[Compact] Task: fix the parser.\n"
        "\n"
        "<last-user-message>\n"
        f"{user_words}\n"
        "</last-user-message>"
    ), content
    assert "System Reminder" not in content, content
    assert "Available tools (full schema)" not in content, content


# ══════════════════════════════════════════════════════════════
# 2. 槽位齐全：文件清单口径 + last-user 原话 + 请求前缀不变
# ══════════════════════════════════════════════════════════════


@pytest.mark.probe_env(models=[SLOTS_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
@pytest.mark.parametrize(
    "paths",
    [(NOTES_FILE, GHOST_FILE), (GHOST_FILE, NOTES_FILE)],
    ids=["success-first", "failure-first"],
)
async def test_compact_file_list_with_reused_call_id(
    probe: Probe, paths: tuple[str, str]
) -> None:
    """WHEN 两批 Read 复用同一 ID，一次成功、一次失败，顺序互换后分别压缩。
    THEN read-files 只含成功路径，重启后回放相同的压缩节点。
    """
    (probe.workspace / NOTES_FILE).write_text(NOTES_OLD, encoding="utf-8")
    probe.register(
        SLOTS_MODEL,
        Turn.of(tool_calls=[ToolCall("Read", {"path": paths[0]}, id="lookup")]),
        Turn.of(tool_calls=[ToolCall("Read", {"path": paths[1]}, id="lookup")]),
        Turn.of(text="finished"),
        Turn.of(text="<summary>checked</summary>"),
    )
    session = await probe.session(model=SLOTS_MODEL, tools=["Read"])
    assert (await session.chat("check files")).data["result"] == "finished"
    await session.watch.expect("done")
    messages = (await session.get())["messages"]
    assert [
        (m["tool_call_id"], m["tool_success"]) for m in messages if m["role"] == "tool"
    ] == [("lookup", path == NOTES_FILE) for path in paths]
    assert probe.check_invariants() == []

    assert (await session.compact())["ok"]
    await session.watch.expect("compact_done")
    probe.last_request(SLOTS_MODEL).context().assert_tool_pairing()
    (summary,) = (await session.get())["messages"]
    assert summary["content"] == (
        "[Compact] checked\n\n<last-user-message>\ncheck files\n</last-user-message>\n\n"
        f"<read-files>\n{NOTES_FILE}\n</read-files>"
    )
    await probe.restart_gateway()
    resumed = await probe.resume(session.session_id)
    assert (await resumed.watch.expect("sync_session")).data["messages"] == [summary]


@pytest.mark.probe_env(models=[SLOTS_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_file_list_and_last_user_slots(probe: Probe) -> None:
    """一轮真实工具调用之后手动压缩：清单口径与 last-user 原话逐字节可断言。

    WHEN 同一轮里依次 Read 存在的文件 → Read 不存在的文件（失败）→ Write 新文件
    → 再 Read 第一个文件 → Edit 它 → Read 一个 ``./`` 开头的路径，然后手动压缩
    THEN 节点正文 == 模板字面量：``read-files`` 只有那个 ``./`` 原样路径，
    ``modified-files`` 按最近触碰倒序（notes.md → out.py，读改互斥把 notes.md
    从 read 挪走），失败调用的路径不出现，路径不被展开成绝对路径，last-user 是
    用户原话；
    并且压缩请求的 messages 是最后一次主调用 messages 的**逐字节前缀** +
    末尾 prompt，tools 声明与模型一字不改（KV 缓存红线）。
    """
    prose = "Answer the user."
    probe.register(
        SLOTS_MODEL,
        Turn.of(tool_calls=[ToolCall("Read", {"path": NOTES_FILE})]),
        Turn.of(tool_calls=[ToolCall("Read", {"path": GHOST_FILE})]),
        Turn.of(
            tool_calls=[
                ToolCall("Write", {"path": OUT_FILE, "content": "print('hi')\n"})
            ]
        ),
        Turn.of(tool_calls=[ToolCall("Read", {"path": NOTES_FILE})]),
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Edit",
                    {
                        "path": NOTES_FILE,
                        "old_string": "beta",
                        "new_string": "BETA",
                    },
                )
            ]
        ),
        Turn.of(tool_calls=[ToolCall("Read", {"path": EXTRA_ARG})]),
        Turn.of(text=prose),
        Turn.of(text="<summary>Task: wire slots. Next: continue.</summary>"),
    )
    (probe.workspace / NOTES_FILE).write_text(NOTES_OLD, encoding="utf-8")
    (probe.workspace / EXTRA_FILE).write_text("extra\n", encoding="utf-8")

    session = await probe.session(model=SLOTS_MODEL, tools=["Read", "Write", "Edit"])
    await session.chat("alpha")

    main_calls = [request for request in probe.requests_for(SLOTS_MODEL)]
    assert len(main_calls) == 7, probe.requests.summary()

    await session.compact()
    await session.watch.expect("compact_done", within=15)

    node = probe.history(session).messages()[0]
    expected = (
        "[Compact] Task: wire slots. Next: continue.\n"
        "\n"
        "<last-user-message>\n"
        "alpha\n"
        "</last-user-message>\n"
        "\n"
        "<read-files>\n"
        f"{EXTRA_ARG}\n"
        "</read-files>\n"
        "\n"
        "<modified-files>\n"
        f"{NOTES_FILE}\n"
        f"{OUT_FILE}\n"
        "</modified-files>"
    )
    assert node["content"] == expected, node
    # 失败调用的路径不出现；路径没被展开成绝对路径。
    assert GHOST_FILE not in node["content"], node
    assert str(probe.workspace) not in node["content"], node
    # 文件真的被动过（清单是事实，不是模型自述）。
    assert (probe.workspace / NOTES_FILE).read_text(encoding="utf-8") == NOTES_NEW

    # ── 缓存红线：压缩请求 = 上一次主调用 + 尾部 + prompt ──
    compact_call = [r for r in probe.requests_for(SLOTS_MODEL) if not r.stream][-1]
    compact_body = compact_call.body
    main_body = main_calls[-1].body
    main_messages = main_body["messages"]
    compact_messages = compact_body["messages"]
    prefix = len(main_messages)
    # 断点之前的消息逐字节相同；末条消息两边各自带**请求期**的缓存断点（cache_control
    # 打在各自的最后一条上，并因此把该条 content 变成数组形态），所以末条按语义签名
    # （role / 正文 / tool_call_id / call_id 序列）比。
    assert compact_messages[: prefix - 1] == main_messages[: prefix - 1]
    main_signature = _message_signature(main_calls[-1].context())
    compact_signature = _message_signature(compact_call.context())
    assert compact_signature[: len(main_signature)] == main_signature
    prompt = compact_call.context().messages[-1]
    assert prompt.role == "user"
    assert "## CRITICAL: DO NOT call any tools" in prompt.content
    assert "Write a continuation summary" in prompt.content
    assert compact_body["tools"] == main_body["tools"]
    assert compact_body["model"] == main_body["model"]


# ══════════════════════════════════════════════════════════════
# 3. last-user 三态 + 节点不随压缩次数增长
# ══════════════════════════════════════════════════════════════


@pytest.mark.probe_env(models=[REPLACE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_last_user_replaced_inherited_and_bounded(probe: Probe) -> None:
    """连续六次压缩：替换 → 替换 → 不增长 → 继承 → 逐字写入 → 逐字继承。

    WHEN 手动压缩（区间含用户原话 "alpha"）→ 一轮新对话（"beta"）后压缩 → 再一轮
    同样的 "beta" 后压缩 → 不再对话直接压缩 → 带缩进与首尾空白的一条原话后压缩 →
    再压一次
    THEN 节点正文依次是：last-user=alpha；last-user=beta（**替换**，不是累积）；
    与上一次**逐字节相同**（同一份摘要、同一个原话、同样的文件清单 → 长度不随
    压缩次数增长）；没有新的真实 user 消息时沿用 "beta"（**继承**），且文件块因本轮
    区间没有工具调用而整块消失；带缩进 / 首尾空白的原话写入与继承两轮都**逐字节**
    等于原文（不重新排版）。
    """
    summary = "Task: keep going. Next: same file."
    read_call = Turn.of(tool_calls=[ToolCall("Read", {"path": NOTES_FILE})])
    probe.register(
        REPLACE_MODEL,
        read_call,
        Turn.of(text="reply one"),
        Turn.of(text=f"<summary>{summary}</summary>"),
        read_call,
        Turn.of(text="reply two"),
        Turn.of(text=f"<summary>{summary}</summary>"),
        read_call,
        Turn.of(text="reply three"),
        Turn.of(text=f"<summary>{summary}</summary>"),
        Turn.of(text=f"<summary>{summary}</summary>"),
        read_call,
        Turn.of(text="reply four"),
        Turn.of(text=f"<summary>{summary}</summary>"),
        Turn.of(text=f"<summary>{summary}</summary>"),
    )
    (probe.workspace / NOTES_FILE).write_text(NOTES_OLD, encoding="utf-8")

    session = await probe.session(model=REPLACE_MODEL, tools=["Read", "Write", "Edit"])

    def node_content() -> str:
        content = probe.history(session).messages()[0]["content"]
        assert isinstance(content, str)
        return content

    await session.chat("alpha")
    await session.compact()
    await session.watch.expect("compact_done", within=15)
    first = node_content()
    assert first == (
        f"[Compact] {summary}\n"
        "\n"
        "<last-user-message>\n"
        "alpha\n"
        "</last-user-message>\n"
        "\n"
        "<read-files>\n"
        f"{NOTES_FILE}\n"
        "</read-files>"
    ), first

    await session.chat("beta")
    await session.compact()
    await session.watch.expect("compact_done", within=15)
    second = node_content()
    assert second == compact_node_text(summary, last_user="beta", read=(NOTES_FILE,)), (
        second
    )
    assert second != first, "last-user 槽必须被本轮原话替换"

    await session.chat("beta")
    await session.compact()
    await session.watch.expect("compact_done", within=15)
    third = node_content()
    assert third == second, "第三次压缩的节点不得比上一次长一个字节"

    await session.compact()
    await session.watch.expect("compact_done", within=15)
    fourth = node_content()
    assert fourth == compact_node_text(summary, last_user="beta"), fourth
    assert fourth.count(f"<{COMPACT_LAST_USER_TAG}>") == 1, fourth
    assert len(fourth) < len(third), (fourth, third)

    # 缩进 / 首尾空白都是原话的一部分：整条链路（入站消息 → 落链 → 节点 → 下一轮继承）
    # 逐字节保留，不"重新排版"。
    indented = "\n\n   indented block\n  trailing  \n\n"
    await session.chat(indented)
    await session.compact()
    await session.watch.expect("compact_done", within=15)
    fifth = node_content()
    block = f"<{COMPACT_LAST_USER_TAG}>\n{indented}\n</{COMPACT_LAST_USER_TAG}>"
    assert block in fifth, repr(fifth)
    assert fifth == compact_node_text(summary, last_user=indented, read=(NOTES_FILE,))

    # 再压一次（本轮没有新原话 → 走继承）：块内字节与写进去的那次完全相同。
    await session.compact()
    await session.watch.expect("compact_done", within=15)
    sixth = node_content()
    assert block in sixth, repr(sixth)
    assert sixth == compact_node_text(summary, last_user=indented)


# ══════════════════════════════════════════════════════════════
# 4. 单轮长任务：区间里没有真实 user 消息（自动压缩）
# ══════════════════════════════════════════════════════════════

#: 上下文窗口旋钮：compact_window = 1000 - 400 = 600。
CONTEXT_WINDOW = 1000
KEEP_RECENT = 400

#: 每一轮服务端 usage 恒定：两个阈值每轮都成立，压缩按固定节奏触发（与切点怎么选无关）。
FLAT_TOKENS = 1200

BIG_TASK = "Refactor the whole module and keep going until it is done."


@pytest.mark.probe_env(
    models=[LONG_TASK_MODEL],
    context_window_tokens=CONTEXT_WINDOW,
    keep_recent_tokens=KEEP_RECENT,
)
@pytest.mark.timeout(180)
@pytest.mark.asyncio
async def test_single_turn_long_task_never_quotes_the_summary(probe: Probe) -> None:
    """单轮长任务里自动压缩两轮：last-user 只会是原话，绝不是上一轮的摘要。

    WHEN 一整轮里模型连续调用工具（每次请求的服务端 usage 相同 → 两个阈值每轮都
    成立、压缩按固定节奏触发），后台压缩换入后链路变成「压缩节点 + assistant/tool」，
    下一次压缩的区间里**没有任何真实 user 消息**
    THEN 换入之后链根的 last-user 槽仍逐字节等于本轮唯一那条用户原话；摘要文本
    一次都不出现在该槽里（否则节点会随压缩次数线性膨胀）。

    这同时是「自动压缩与手动压缩同形状」的证据：自动路径的节点同样满足
    ``compact_node_text`` 的模板（摘要 + last-user + read-files）。
    """
    summary = "Task: refactor. State: tools running. Next: keep going."
    # 每一轮都是"摘要文本 + 一次 Read"：压缩请求与主调用并发发出、谁先到假 Provider
    # 由事件循环调度决定——两个消费方都能吃下这一轮（主调用把它当正文 + 工具调用，
    # 压缩调用从中提取 <summary>），结论因此与到达顺序无关。
    probe.register(
        LONG_TASK_MODEL,
        *[
            Turn.of(
                text=f"<summary>{summary}</summary>",
                tool_calls=[ToolCall("Read", {"path": NOTES_FILE})],
                usage=Usage(prompt_tokens=FLAT_TOKENS),
            )
            for _ in range(14)
        ],
        Turn.of(text=f"<summary>{summary}</summary>"),
        Turn.of(text="done"),
    )
    (probe.workspace / NOTES_FILE).write_text(NOTES_OLD, encoding="utf-8")

    session = await probe.session(
        model=LONG_TASK_MODEL, tools=["Read", "Write", "Edit"]
    )
    result = await session.chat(BIG_TASK)
    assert result.data["subtype"] == "success", result.data

    # 这一轮里确实压过两次以上（后台 path 只发非流式的压缩请求），不是靠"没压缩"混过去。
    assert len([r for r in probe.requests_for(LONG_TASK_MODEL) if not r.stream]) >= 2, (
        probe.requests.summary()
    )

    root = probe.history(session).messages()[0]
    content = root["content"]
    assert isinstance(content, str)
    block = content.split(f"<{COMPACT_LAST_USER_TAG}>\n")[1].split(
        f"\n</{COMPACT_LAST_USER_TAG}>"
    )[0]
    assert block == BIG_TASK, content
    assert summary not in block, content
    assert content.count(f"<{COMPACT_LAST_USER_TAG}>") == 1, content
    assert content == compact_node_text(
        summary, last_user=BIG_TASK, read=(NOTES_FILE,)
    ), content
