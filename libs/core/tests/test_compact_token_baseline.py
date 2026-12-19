"""压缩换入后的 token 口径（issue #247）。

`_apply_pending_compact` 重链接保留区时整条复制消息，`usage` 随行（审计事实，有意保留）。
于是「换入之后、下一次带真实 usage 的 assistant 落链之前」，链上最后一条带 usage 的
assistant 携带的是**压缩前**窗口的 `prompt_tokens`——那个窗口里还包含刚被摘要掉的整段
head。`_last_prompt_tokens` 是 `resolve_context_tokens` 的唯一来源（early 阈值 +
`context_stats` 同源；换入判定另取 `max(服务端口径, 本地估算)`，见
`_try_apply_pending_compact`），读到它就等于把压缩前的 window 当成当前 context 大小：

- `need_early_trigger` 假阳性 → 起一次多余的后台压缩，链其实已被压小、整窗再被压成
  一条摘要；
- 那个值同时 ≥ `context_window_tokens` → 换入判定也假阳性 → 下一个请求把当时的整条链
  换成一个摘要节点（用户可感知为「对话被吞掉」）。

本文件用真实的请求组装路径（`get_messages_for_llm` → `_last_prompt_tokens`）复现这条
序列，不手工摆私有状态。阈值按千级设置，让 early / apply 在几步内确定性触发。

文件末尾另有一组用例守换入判定的**另一侧**：服务端口径只量到上一次调用为止，锚点还在
窗口内、而这一轮新增的输入 / 工具结果把本地估算顶过窗口时，待换入的摘要必须在**这一发
请求发出之前**换入（`_try_apply_pending_compact` 取 `max(服务端口径, 本地估算)`）——
否则每个压缩周期都会先发出一发越过声明窗口的请求。
"""

from __future__ import annotations

import uuid
from unittest.mock import patch
from pathlib import Path
from typing import Any, AsyncIterator

import pytest

from _support import make_cm
from wing.context import Compactor, ContextManager
from wing.event import DiffContentEvent
from wing.schema import ChainNode, LLMResponse, LLMUsage, Message, TextBlock

#: 双阈值（apply = 窗口，early = 窗口 − 保留区 = 600）。
CONTEXT_WINDOW = 1000
KEEP_RECENT = 400
COMPACT_WINDOW = CONTEXT_WINDOW - KEEP_RECENT

#: 压缩前窗口的服务端口径（跨过两个阈值）。
PRE_COMPACT_TOKENS = 1100

#: 压缩产物（`do_compact` 产出的内容形状：`[Compact] <summary>` + 槽位）。
COMPACT_SUMMARY = "[Compact] head summary"


def _applied_node(last_user: str) -> str:
    """换入后的压缩节点正文（区间里最后一条原话进 last-user 槽）。"""
    return (
        f"{COMPACT_SUMMARY}\n\n<last-user-message>\n{last_user}\n</last-user-message>"
    )


#: 第一轮自动压缩换入后的节点正文（区间里唯一的 user 原话是 "alpha"）。
APPLIED_NODE = _applied_node("alpha")

SESSION_ID = "test-compact-tokens"

#: 本文件构造的 CM（用例失败时会留下后台 task，teardown 统一收尾）。
_CREATED: list[ContextManager] = []


@pytest.fixture(autouse=True)
def _cancel_leftover_tasks():
    yield
    for cm in _CREATED:
        task = cm._pending_compact_task
        if task is not None and not task.done():
            task.cancel()
    _CREATED.clear()


def _make_cm(tmp_dir: Path) -> ContextManager:
    cm = make_cm(
        tmp_dir,
        session_id=SESSION_ID,
        compactor=Compactor(
            context_window_tokens=CONTEXT_WINDOW, keep_recent_tokens=KEEP_RECENT
        ),
    )
    _CREATED.append(cm)
    return cm


def _provider() -> Any:
    """压缩调用的 provider 替身（只服务后台 compact 的非流式请求）。"""

    async def _gen(
        self,
        messages: list[Message],
        model: str,
        tools: list | None = None,
        stream: bool = False,
        options: object = None,
    ) -> AsyncIterator[LLMResponse]:
        yield LLMResponse(
            content="<summary>head summary</summary>",
            usage=LLMUsage(prompt_tokens=200, completion_tokens=20),
        )

    return type("MockProvider", (), {"generate": _gen})()


async def _assemble(cm: ContextManager) -> list[Message]:
    """一次请求组装（走真实路径，返回本次要给 LLM 的窗口）。"""
    result = await cm.get_messages_for_llm(
        model="m", model_provider=_provider(), current_tools=lambda: []
    )
    return result.messages


def _turn_reply(text: str, prompt_tokens: int = PRE_COMPACT_TOKENS) -> Message:
    """一轮主调用的 assistant 落链（真实 usage = 服务端回带的 prompt_tokens）。"""
    return Message(
        role="assistant",
        content_blocks=[TextBlock(text=text)],
        usage=LLMUsage(prompt_tokens=prompt_tokens, completion_tokens=20),
    )


async def _drive_to_applied(cm: ContextManager) -> None:
    """把链推进到「摘要已换入」，且保留区里带着压缩前的 usage。

    时间线（与真实自动压缩一致）：

    1. 首轮：无服务端 usage → 估算远低于阈值，不触发；
    2. 第二轮组装：口径 1100 ≥ compact_window(600) → 起后台 early compact；
    3. 这一轮的回复落链（**压缩前**窗口的 usage，1100）；
    4. 第三轮组装：1100 ≥ context_window(1000) → 换入摘要 → 压缩节点 + 重链接
       保留区，保留区里那条 assistant 仍带 1100。
    """
    cm.add_message(Message(role="user", content="alpha"))
    await _assemble(cm)  # 1

    cm.add_message(_turn_reply("reply one"))
    await _assemble(cm)  # 2 → early compact 触发
    assert cm._pending_compact_task is not None, "early compact 没被触发"
    await cm._pending_compact_task
    assert cm._pending_compact_result is not None

    cm.add_message(Message(role="user", content="beta"))
    cm.add_message(_turn_reply("beta reply"))

    window = await _assemble(cm)  # 3 → 换入摘要
    contents = [m.content for m in window]
    assert contents[1] == APPLIED_NODE, contents
    # 保留区 = 触发之后新增的那段：第一次压缩的切点停在测量末端（"reply one" 的
    # prompt_tokens 只覆盖 "alpha"），换入时被摘要的是 "alpha"，"reply one" 留下。
    assert contents[2:] == ["reply one", "beta", "beta reply"], contents
    assert cm._pending_compact_result is None


@pytest.mark.asyncio
async def test_apply_drops_pre_compact_prompt_tokens(tmp_dir):
    """换入之后，口径不得停在压缩前的 prompt_tokens（issue #247 的复现）。"""
    cm = _make_cm(tmp_dir)
    await _drive_to_applied(cm)

    # 换入之后、下一轮真实 usage 落链之前：压缩前的值不能当作当前 context 大小。
    assert cm._last_prompt_tokens() is None

    count, tokens = cm.get_context_stats()
    assert tokens < COMPACT_WINDOW, (count, tokens)
    # 链已经变小：这个口径下 early 阈值不该被跨过。
    compactor = cm.compactor
    assert compactor is not None
    window = cm.get_context_window()
    assert not compactor.need_early_trigger(window, cm._last_prompt_tokens())
    # 真实组装路径：换入判定（`max(服务端口径, 本地估算)`）也不该再换一次、不该起新压缩。
    contents = [m.content for m in window]
    assert [m.content for m in await _assemble(cm)][1:] == contents
    assert cm._pending_compact_task is None
    assert cm._pending_compact_result is None


@pytest.mark.asyncio
async def test_no_spurious_compact_when_post_apply_turn_has_no_usage(tmp_dir):
    """apply 之后那一轮没有真实 usage → 不得再压一次、不得把整条链换成摘要。

    真实形态：上游不回带 usage 的兼容网关 / 中断收场的轮次——落链的 assistant
    的 `usage.prompt_tokens` 为 0，`_last_prompt_tokens` 跳过它，于是**它之前**那条
    重链接的 assistant 成了「最后一条带 usage 的消息」。
    """
    cm = _make_cm(tmp_dir)
    await _drive_to_applied(cm)

    # apply 之后的那一轮：没有真实 usage（prompt_tokens = 0 被口径跳过）。
    cm.add_message(_turn_reply("post compact reply", prompt_tokens=0))

    # 下一次组装：口径若仍停在 1100，就会起一次多余的后台压缩（切点落在链尾
    # → 整条链的摘要），并在再下一次组装时把整条链换掉。
    await _assemble(cm)
    assert cm._pending_compact_task is None
    assert cm._pending_compact_result is None

    cm.add_message(Message(role="user", content="delta"))
    contents = [m.content for m in await _assemble(cm)]
    assert "beta" in contents, contents
    assert "post compact reply" in contents, contents
    assert sum(1 for c in contents if c and c.startswith("[Compact]")) == 1, contents


# ── 边界的降级 / 持久化语义 ────────────────────────────


def _compact_node(
    unzip_uuid: str | None,
    *,
    boundary: str | None = None,
    content: str = COMPACT_SUMMARY,
) -> Message:
    """造一个压缩节点（`parent_uuid=None` + `unzip_last_uuid`，活跃链的根）。"""
    node = Message(
        role="user",
        content=content,
        parent_uuid=None,
        unzip_last_uuid=unzip_uuid,
        usage_boundary_uuid=boundary,
    )
    node.uuid = uuid.uuid4().hex
    return node


def _reload(tmp_dir: Path) -> ContextManager:
    """按加载路径重建 CM（= resume / 进程重启后的口径来源：**只有磁盘事实**）。"""
    from wing.chain import TrackedList
    from wing.store.file import FileMessageLog

    messages: TrackedList[ChainNode] = TrackedList.load(
        FileMessageLog(tmp_dir / SESSION_ID), Message
    )
    cm = ContextManager(
        session_id=SESSION_ID,
        messages=messages,
        system_prompt="You are a helpful assistant.",
        compactor=Compactor(
            context_window_tokens=CONTEXT_WINDOW, keep_recent_tokens=KEEP_RECENT
        ),
    )
    _CREATED.append(cm)
    return cm


@pytest.mark.asyncio
async def test_boundary_survives_reload(tmp_dir):
    """reload / resume：边界在链上（不是内存态），重建后口径一致。"""
    cm = _make_cm(tmp_dir)
    await _drive_to_applied(cm)
    assert cm._last_prompt_tokens() is None

    reloaded = _reload(tmp_dir)
    assert [m.content for m in reloaded.get_context_window()] == [
        m.content for m in cm.get_context_window()
    ]
    assert reloaded._last_prompt_tokens() is None, "边界没落盘 → 口径回落到大值"

    # 重建后下一轮真实 usage 落链 → 立刻回到服务端口径。
    reloaded.add_message(_turn_reply("delta reply", prompt_tokens=300))
    assert reloaded._last_prompt_tokens() == 300


@pytest.mark.asyncio
async def test_manual_compact_sets_its_own_boundary(tmp_dir):
    """手动压缩（整段链被摘要取代）：边界 = 节点自己，不产生"永久不采信"。"""
    cm = _make_cm(tmp_dir)
    cm.add_message(Message(role="user", content="alpha"))
    cm.add_message(_turn_reply("reply one"))

    await cm.do_manual_compact("m", _provider(), current_tools=lambda: [])

    window = cm.get_context_window()
    assert [m.content for m in window] == [APPLIED_NODE]
    compact_node = window[0]
    assert compact_node.usage_boundary_uuid == compact_node.uuid
    assert cm._last_prompt_tokens() is None

    # 换入之后的 usage 都是新事实（边界没有把它一起否掉）。
    cm.add_message(_turn_reply("post compact reply", prompt_tokens=300))
    assert cm._last_prompt_tokens() == 300


@pytest.mark.asyncio
async def test_second_compaction_rebases_boundary(tmp_dir):
    """第二次压缩：新 tail 里含上一次的压缩节点，边界跟着新的换入时刻走。"""
    cm = _make_cm(tmp_dir)
    await _drive_to_applied(cm)

    # 窗口再次涨到 1100（真实服务端口径）→ 第二次 early compact → 第二次 apply。
    cm.add_message(Message(role="user", content="gamma"))
    cm.add_message(_turn_reply("gamma reply"))
    await _assemble(cm)
    assert cm._pending_compact_task is not None
    await cm._pending_compact_task

    cm.add_message(Message(role="user", content="epsilon"))
    cm.add_message(_turn_reply("epsilon reply"))
    contents = [m.content for m in await _assemble(cm)]
    # 第二次的切点同样停在测量末端（"gamma reply" 的 usage）：上一次的摘要节点 +
    # 保留区 + 新输入的 turn 一起被重新摘要（区间里有更新的 user 原话 "gamma" → 槽位
    # 被替换），"gamma reply" 本身原样留下。
    assert contents[1:] == [
        f"{COMPACT_SUMMARY}\n\n<last-user-message>\ngamma\n</last-user-message>",
        "gamma reply",
        "epsilon",
        "epsilon reply",
    ], contents

    # 新的压缩节点是根；边界 = 换入时刻的链尖（重链接 tail 的最后一条）。
    window = cm.get_context_window()
    second = window[0]
    assert second.unzip_last_uuid is not None
    assert second.usage_boundary_uuid == window[-1].uuid
    assert second.usage_boundary_uuid != second.uuid
    # 换入之后的口径不采信任何更早的 usage。
    assert cm._last_prompt_tokens() is None


@pytest.mark.asyncio
async def test_compact_node_without_boundary_trusts_whole_chain(tmp_dir):
    """压缩节点没有边界指针（手写记录）：按「链上没有边界」的口径全链采信。"""
    cm = _make_cm(tmp_dir)
    compressed = Message(role="user", content="alpha")
    cm.add_message(compressed)
    compact_node = _compact_node(compressed.uuid)
    cm._messages.append_detached(compact_node)
    cm._messages.set_tip(compact_node.uuid)  # ty: ignore[invalid-argument-type]
    cm.add_message(Message(role="user", content="beta"))
    cm.add_message(_turn_reply("beta reply"))

    assert compact_node.usage_boundary_uuid is None
    # 链上没有边界 → 全链可采信（压缩节点之后的 usage 照常是当前窗口口径）。
    assert cm._last_prompt_tokens() == PRE_COMPACT_TOKENS

    # 自愈路径：下一次压缩产出的节点带边界，口径从此按新规则判定。
    await cm.do_manual_compact("m", _provider(), current_tools=lambda: [])
    assert cm.get_context_window()[0].usage_boundary_uuid is not None
    assert cm._last_prompt_tokens() is None


def test_usage_boundary_resolves_against_the_message_not_the_event(tmp_dir):
    """同 uuid 的事件节点不参与边界解析：边界是 Message 的链坐标。"""
    cm = _make_cm(tmp_dir)
    marker = Message(role="user", uuid="same", content="first")
    boundary = Message(role="user", content="boundary", usage_boundary_uuid="same")
    stale = _turn_reply("stale")
    fresh = _turn_reply("fresh", prompt_tokens=42)
    zero = _turn_reply("zero", prompt_tokens=0)
    cm.add_messages([marker, boundary, stale])
    cm.append_event(
        DiffContentEvent(
            old_start_line=1,
            new_start_line=1,
            tool_call_id="tc",
            uuid="same",
            path="f",
            new_text="x",
        )
    )

    assert cm._last_prompt_tokens() is None
    cm.add_messages([fresh, zero])
    assert cm._last_prompt_tokens() == 42
    assert cm.get_context_window() == [marker, boundary, stale, fresh, zero]
    assert cm.get_context_stats() == (5, 42)


def test_dangling_boundary_trusts_no_usage(tmp_dir):
    """边界的指针不在链上（rewind 剪断 / 日志损坏）→ 一条都不采信，且留痕。

    降级是静默的风险来源：此后 token 口径全面退回估算，而 `context_stats` 看起来
    正常（只是数字小一档）。告警只报一次（本函数每个请求调两次，不刷屏）——
    `wing.common.logger` 不向上传播（`propagate = False`），所以断言打在 logger 上。
    """
    cm = _make_cm(tmp_dir)
    head = Message(role="user", content="alpha")
    cm.add_message(head)
    compact = _compact_node(head.uuid, boundary="gone-with-the-rewind")
    cm._messages.append_detached(compact)
    cm._messages.set_tip(compact.uuid)  # ty: ignore[invalid-argument-type]
    cm.add_message(Message(role="user", content="u1"))
    cm.add_message(_turn_reply("stale reply"))  # 压缩前的窗口（1100）

    with patch("wing.context.manager.log") as mock_log:
        assert cm._last_prompt_tokens() is None
        assert cm._last_prompt_tokens() is None

    assert mock_log.warning.call_count == 1, mock_log.warning.call_args_list
    assert "gone-with-the-rewind" in str(mock_log.warning.call_args), (
        mock_log.warning.call_args
    )


@pytest.mark.asyncio
async def test_relinked_declaration_is_remapped(tmp_dir):
    """压缩换入重链接保留区时，保留区自带的窗口边界必须跟着换 uuid。

    保留区里有 rewind 回退行（边界"信任从我之后恢复"）时，整条复制会带走那条边界；
    照抄旧 uuid 就指向离链的节点 → 读侧一条都不采信 → 换入之后落链的真实 usage 全部
    失效（与"换入后失效一次"的预期完全不同），重新加载也一样。

    回退行落进保留区的唯一路径是"pending 算好之后链又被 rewind 改过"：切点停在触发
    那次测量的末端，正常路径上保留区只装测量之后新增的消息。
    """
    cm = _make_cm(tmp_dir)
    cm.add_message(Message(role="user", content="alpha"))
    cm.add_message(_turn_reply("reply one"))  # usage 1100 → 可信

    # 触发 early compact：切点停在测量末端（"reply one" 的 usage 只覆盖 "alpha"），
    # pending 的区间 = [alpha]。
    await _assemble(cm)
    assert cm._pending_compact_task is not None, [
        m.content for m in cm.get_context_window()
    ]
    await cm._pending_compact_task
    assert cm._pending_compact_result is not None

    # pending 算好之后链被改动：回退行（"gamma" 的副本）落在触发点之后，因此会成为
    # 保留区的一员；它自带窗口边界（"信任从我之后恢复"）。
    cm.add_message(Message(role="user", content="gamma"))
    delta = Message(role="user", content="delta")
    cm.add_message(delta)
    cm.rewind(delta.uuid)  # ty: ignore[invalid-argument-type]
    rewind_row = cm.get_context_window()[-1]
    assert rewind_row.usage_boundary_uuid == rewind_row.uuid, rewind_row
    assert len(cm.get_context_window()) == 3, cm.get_context_window()

    # 回退之后落的真实 usage 让换入条件重新成立 → 换入。
    cm.add_message(_turn_reply("fresh reply"))
    await _assemble(cm)
    assert cm._pending_compact_result is None

    # 保留区被重链接：回退行还在里面，它的边界指向**新的**自己（可解析）。
    chain = cm.get_context_window()
    assert [m.content for m in chain[1:]] == ["reply one", "gamma", "fresh reply"], (
        chain
    )
    relinked_rows = [m for m in chain[1:] if m.usage_boundary_uuid is not None]
    assert len(relinked_rows) == 1, [m.content for m in chain]
    assert relinked_rows[0].content == "gamma", relinked_rows[0]
    assert relinked_rows[0].usage_boundary_uuid == relinked_rows[0].uuid
    assert relinked_rows[0].uuid != rewind_row.uuid

    # 换入之后落链的真实 usage 立刻生效（不是永久估算）——reload 后同样成立。
    cm.add_message(_turn_reply("post compact reply", prompt_tokens=300))
    assert cm._last_prompt_tokens() == 300
    assert _reload(tmp_dir)._last_prompt_tokens() == 300


def test_trust_start_takes_the_latest_resolvable_declaration(tmp_dir):
    """取「所有可解析边界里最靠后的起点」，不是「链序最后一条边界」。

    压缩节点在链序上位于保留区之前：若按链序取最后一条，保留区里那条更早的边界会把
    信任起点往回拉，复活保留区里压缩前的 usage。
    """
    cm = _make_cm(tmp_dir)
    head = Message(role="user", content="alpha")
    cm.add_message(head)

    tip = _turn_reply("tip reply", prompt_tokens=900)
    tip.uuid = uuid.uuid4().hex
    compact = _compact_node(head.uuid, boundary=tip.uuid)
    cm._messages.append_detached(compact)
    cm._messages.set_tip(compact.uuid)  # ty: ignore[invalid-argument-type]
    cm.add_message(Message(role="user", content="u1"))

    rewind_row = _turn_reply("rewind row", prompt_tokens=0)
    rewind_row.uuid = uuid.uuid4().hex
    rewind_row.usage_boundary_uuid = rewind_row.uuid
    cm.add_message(rewind_row)
    cm.add_message(_turn_reply("stale reply"))  # 压缩前的窗口（1100）
    cm.add_message(tip)

    # 压缩节点的边界（= 链尖）比回退行的边界更靠后 → 一条都不采信。
    assert cm._last_prompt_tokens() is None


def test_rewind_into_tail_drops_stale_usage_and_recovers(tmp_dir):
    """回退进保留区：残留的保留区 usage 不信，回退之后的真实 usage 立刻生效。

    回退行自己边界"信任从这里恢复"——所以不是"永久退回估算"：下一轮真实 usage
    落链即回到服务端口径（rewind 是用户最常见的动作之一，代价得有界）。
    """
    cm = _make_cm(tmp_dir)
    head = Message(role="user", content="alpha")
    cm.add_message(head)

    # 先把边界节点（apply 时刻的链尖）建出来，压缩节点因此能在**落盘之前**带上它。
    tip = _turn_reply("tip reply", prompt_tokens=900)
    tip.uuid = uuid.uuid4().hex
    compact = _compact_node(head.uuid, boundary=tip.uuid)
    cm._messages.append_detached(compact)
    cm._messages.set_tip(compact.uuid)  # ty: ignore[invalid-argument-type]
    cm.add_message(Message(role="user", content="u1"))
    cm.add_message(_turn_reply("stale reply"))  # 压缩前的窗口（1100）
    cm.add_message(Message(role="user", content="u2"))
    cm.add_message(tip)
    cm.add_message(Message(role="user", content="u3"))
    cm.add_message(_turn_reply("newer reply", prompt_tokens=500))

    # 边界之后的 usage 被采信。
    assert cm._last_prompt_tokens() == 500

    # 回退到边界节点：边界记录离开活跃链（新 uuid 的复制行顶替），
    # 残留的 stale usage 不得复活。
    cm.rewind(tip.uuid)
    assert cm._last_prompt_tokens() is None
    # 但回退行边界了新的信任起点 → 之后落链的真实 usage 立刻被采信。
    cm.add_message(Message(role="user", content="after rewind"))
    cm.add_message(_turn_reply("recovered reply", prompt_tokens=300))
    assert cm._last_prompt_tokens() == 300


@pytest.mark.asyncio
async def test_empty_chain_manual_compact_declares_resumption(tmp_dir):
    """空链手动压缩：没有可压缩区间（`unzip_last_uuid` 为空）但仍是新链的起点。

    写入规则是统一的——任何把窗口重置到该节点的写入都边界"此后 usage 度量在当前
    窗口上"；读侧不看 `unzip_last_uuid`，所以这里不多一个特例。
    """
    cm = _make_cm(tmp_dir)
    await cm.do_manual_compact("m", _provider(), current_tools=lambda: [])

    node = cm.get_context_window()[0]
    assert node.content == COMPACT_SUMMARY
    assert node.unzip_last_uuid is None
    assert node.usage_boundary_uuid == node.uuid
    assert cm._last_prompt_tokens() is None
    # 之后落链的 usage 是当前窗口的事实（整条链就是这一条消息）。
    cm.add_message(_turn_reply("first reply", prompt_tokens=42))
    assert cm._last_prompt_tokens() == 42


@pytest.mark.asyncio
async def test_pending_cut_off_the_chain_is_dropped_before_the_apply_threshold(tmp_dir):
    """rewind 剪断 pending 的区间 → 下一次组装就丢弃（阈值没到也一样）。

    丢弃若只在 apply 阈值成立时才发生，"有 pending 就提前返回"的组装路径会一直挡着
    新的 early 压缩，直到上下文顶满窗口才想起压它——回退之后这一轮压缩等于停摆。
    """
    cm = _make_cm(tmp_dir)
    cm.add_message(Message(role="user", content="alpha"))
    cm.add_message(_turn_reply("reply one", prompt_tokens=300))
    cm.add_message(Message(role="user", content="beta"))
    cm.add_message(_turn_reply("reply two"))  # usage 1100 → 可信
    await _assemble(cm)  # 触发：区间 = [alpha, reply one, beta]（测量停在 "reply two"）
    assert cm._pending_compact_task is not None
    await cm._pending_compact_task
    assert cm._pending_compact_result is not None

    # 回退到 "beta"（区间里的一条）：回退行是 "reply one" 的副本 —— 区间末端（beta）
    # 随之离链。
    beta = next(m for m in cm.get_context_window() if m.content == "beta")
    cm.rewind(beta.uuid)  # ty: ignore[invalid-argument-type]
    assert cm.get_context_window()[-1].content == "reply one"

    # 这一轮的可采信 usage 是 None（回退行重置了边界、副本不带 usage）→ 阈值不成立，
    # pending 仍然必须当场作废。
    await _assemble(cm)
    assert cm._pending_compact_result is None
    assert cm._messages.read_aux(cm._PENDING_COMPACT_AUX_KEY) is None


@pytest.mark.asyncio
async def test_append_with_pending_compact_only_writes_when_threshold_is_met(tmp_dir):
    """输入与换入同时发生：够 apply 阈值才由这一次调用写链，否则原样返回 False。"""
    cm = _make_cm(tmp_dir)
    cm.add_message(Message(role="user", content="alpha"))
    cm.add_message(_turn_reply("reply one"))

    incoming = Message(role="user", content="beta")
    assert cm.append_with_pending_compact(incoming, lambda: []) is False
    assert cm.get_context_window()[-1].content == "reply one"

    await _assemble(cm)  # 触发后台压缩（整窗 = [alpha, reply one]）
    assert cm._pending_compact_task is not None
    await cm._pending_compact_task

    # 口径 1100 ≥ apply（1000）：这次调用自己把输入写进新链（不交给调用方的 append）。
    assert cm.append_with_pending_compact(incoming, lambda: []) is True
    assert [m.content for m in cm.get_context_window()] == [
        APPLIED_NODE,
        "reply one",
        "beta",
    ], cm.get_context_window()
    assert cm._pending_compact_result is None


#: 锚点在窗口内（< apply = 1000）但已过 early（≥ 600）：后台压缩照样产出 pending，
#: 换入判定这一轮只剩「这一次请求会不会把窗口顶过去」。
ANCHOR_INSIDE_WINDOW = 900

#: 压缩区间里的长回复（估算 0.3 token/char ≈ 757 token）：换入把它摘要掉，窗口才真的变小。
HEAD_TEXT = "x" * 2500

#: 顶过窗口的增量输入（≈ 270 token）：整窗估算 1040 > 1000，换入后只剩 ~320。
OVERSIZED_INPUT = "z" * 900


async def _drive_to_pending_below_apply(cm: ContextManager) -> None:
    """把链推进到「摘要已算好、锚点仍在窗口内」：900 ≥ early(600) 但 < apply(1000)。

    区间 = [alpha, 长回复, beta]（切点停在携带 900 的 assistant 之前），保留区 = 那条
    assistant。窗口估算 ~780 < 1000，所以**小增量**进来时不该换入、**大增量**才该。
    """
    cm.add_message(Message(role="user", content="alpha"))
    cm.add_message(_turn_reply(HEAD_TEXT, prompt_tokens=20))
    cm.add_message(Message(role="user", content="beta"))
    cm.add_message(_turn_reply("reply two", prompt_tokens=ANCHOR_INSIDE_WINDOW))
    await _assemble(cm)  # 900 ≥ early(600) → 起后台压缩（区间 = [alpha, 长回复, beta]）
    assert cm._pending_compact_task is not None, "early compact 没被触发"
    await cm._pending_compact_task
    assert cm._pending_compact_result is not None
    assert cm._last_prompt_tokens() == ANCHOR_INSIDE_WINDOW


@pytest.mark.asyncio
async def test_append_with_pending_compact_applies_when_this_request_crosses_the_window(
    tmp_dir,
):
    """锚点在窗口内，但这一发的输入顶过窗口 ⇒ 请求发出前就换入，这一发装得下。

    `resolve_context_tokens` 有服务端数字就短路掉 messages，换入判定因此只看得见
    **上一次**调用报的 900（< 窗口 1000）——这一轮新增的输入只有本地估算看得见。
    不取大者就会先发出一发越过声明窗口的请求（上游硬校验时是 400，那一发没有新
    usage ⇒ 锚点永远到不了窗口 ⇒ 换入永不触发）。
    """
    cm = _make_cm(tmp_dir)
    await _drive_to_pending_below_apply(cm)

    incoming = Message(role="user", content=OVERSIZED_INPUT)
    compactor = cm.compactor
    assert compactor is not None
    # 前提：锚点 900 在窗口内，而 prospective 的本地估算顶过窗口（且换入救得回来）。
    assert (
        compactor.context_tokens([*cm.get_context_window(), incoming], None)
        >= CONTEXT_WINDOW
    )
    assert cm.append_with_pending_compact(incoming, lambda: []) is True
    assert [m.content for m in cm.get_context_window()] == [
        _applied_node("beta"),
        "reply two",
        OVERSIZED_INPUT,
    ], cm.get_context_window()
    assert cm._pending_compact_result is None
    # 换入把长 head 摘要掉：这一发请求（估算口径）不再越过声明窗口。
    assert compactor.context_tokens(cm.get_context_window(), None) < CONTEXT_WINDOW


@pytest.mark.asyncio
async def test_append_with_pending_compact_waits_when_this_request_stays_inside(
    tmp_dir,
):
    """锚点 < 窗口、这一发也顶不过窗口 ⇒ 原样 False，pending 留着（不是「总是早换」）。"""
    cm = _make_cm(tmp_dir)
    await _drive_to_pending_below_apply(cm)

    incoming = Message(role="user", content="delta")
    compactor = cm.compactor
    assert compactor is not None
    assert (
        compactor.context_tokens([*cm.get_context_window(), incoming], None)
        < CONTEXT_WINDOW
    )
    assert cm.append_with_pending_compact(incoming, lambda: []) is False
    assert [m.content for m in cm.get_context_window()] == [
        "alpha",
        HEAD_TEXT,
        "beta",
        "reply two",
    ]
    assert cm._pending_compact_result is not None


@pytest.mark.asyncio
async def test_assembled_request_applies_pending_when_this_turn_crosses_the_window(
    tmp_dir,
):
    """Step 1 的另一条入口：这一轮的工具结果已落链、估算顶过窗口 ⇒ 组装时就换入。

    `get_messages_for_llm` 的 Step 1 不带 `next_message`——新增的消息（这一轮的工具
    结果）已经在链上；锚点仍然只量到上一次调用（900 < 1000），本地估算看得见它。
    """
    cm = _make_cm(tmp_dir)
    await _drive_to_pending_below_apply(cm)

    cm.add_message(Message(role="tool", tool_call_id="call-1", content=OVERSIZED_INPUT))
    contents = [m.content for m in await _assemble(cm)]
    assert contents[1:] == [
        _applied_node("beta"),
        "reply two",
        OVERSIZED_INPUT,
    ], contents
    assert cm._pending_compact_result is None
    compactor = cm.compactor
    assert compactor is not None
    assert compactor.context_tokens(cm.get_context_window(), None) < CONTEXT_WINDOW
