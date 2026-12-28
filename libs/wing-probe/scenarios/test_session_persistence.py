"""会话状态持久化场景：fork / 逐出水合后请求前缀不变（KV cache 红线）。

**前缀身份**（缓存命中的前提）不只有消息：``system`` 段、``tools`` 声明与
影响服务端处理的 body 开关（``enable_thinking`` / ``preserve_thinking`` /
``reasoning_effort``）都参与"前缀"。会话重建（fork 子会话构造、逐出后按需
水合 resume）时它们必须逐字节复现。
"""

from __future__ import annotations

import pytest
from _session_helpers import evict_and_wait_inactive

from wing_probe import (
    LoggedRequest,
    Probe,
    Session,
    Turn,
    assert_fork_of,
)

APPEND_MARKER = "<probe-env>appended-at-create</probe-env>"
APPEND_MODEL = "probe/persist-append"
STATE_MODEL = "probe/persist-state"


async def _hydrate(probe: Probe, session_id: str) -> Session:
    """按需水合（resume 重建 agent）并重新订阅。

    重新订阅是显式的：``Driver.attach`` 对已挂载句柄复用时间线、**不重复发起
    订阅**（假定路由仍在）——逐出前我们主动断开了订阅，因此这里要接回来，
    否则水合后的事件不会进入时间线（见 test_session_eviction 的同款做法）。
    """
    driver = probe.driver_required
    session = await probe.resume(session_id)
    await driver.http.subscribe(session_id, driver.client_id)
    return session


def _prefix_flags(body: dict) -> dict:
    """请求里影响服务端处理/缓存身份的开关字段（对账用）。

    键取 OpenAI 兼容协议形态（probe 假 Provider 走的就是它）；anthropic 协议的
    对应物是 ``thinking``（extra_body 透传），当前 probe 环境不产生该协议请求。
    """
    return {
        key: body.get(key)
        for key in ("enable_thinking", "preserve_thinking", "reasoning_effort")
    }


def _assert_env_identity(source_req: LoggedRequest, actual_req: LoggedRequest) -> None:
    """tools 声明与处理开关逐字段一致（不随会话重建 / 换入内存漂移的部分）。"""
    assert actual_req.body["tools"] == source_req.body["tools"], "tools 声明必须一致"
    assert _prefix_flags(actual_req.body) == _prefix_flags(source_req.body), (
        "处理开关必须一致"
    )


def _assert_message_prefix(
    source_req: LoggedRequest, actual_req: LoggedRequest, *, shared: int
) -> None:
    """前 ``shared`` 条（非 system）消息逐项一致。

    按 ``ContextView`` 的 role + 归一化 content 比较（不逐字节比 JSON）：
    ``cache_control`` 标记会把**各自请求的最后一条**消息的 content 序列化成
    块数组——那是标记位置差异，不是 token 差异（前缀缓存比较的是文本）。
    """
    sctx, cctx = source_req.context(), actual_req.context()
    for position in range(shared):
        left, right = sctx.messages[position], cctx.messages[position]
        assert (left.role, left.content) == (right.role, right.content), (
            position,
            left.summary(),
            right.summary(),
        )


def _assert_prefix_identity(
    source_req: LoggedRequest, actual_req: LoggedRequest, *, shared: int
) -> None:
    """共享前缀逐项对账：system / tools 声明 / 处理开关 / 前 ``shared`` 条消息。

    本场景的 fork 与 resume 均沿用创建时的系统提示词。
    """
    assert actual_req.body["messages"][0] == source_req.body["messages"][0], (
        "system 段必须逐字节一致"
    )
    _assert_env_identity(source_req, actual_req)
    _assert_message_prefix(source_req, actual_req, shared=shared)


@pytest.mark.probe_env(models=[APPEND_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_append_system_prompt_survives_fork_and_rehydrate(probe: Probe) -> None:
    """创建时传入的 append_system_prompt 在 fork / 逐出水合后逐字节不变。"""
    probe.register(
        APPEND_MODEL,
        Turn.of(text="reply one"),
        Turn.of(text="reply two"),
        Turn.of(text="reply three"),
        Turn.of(text="reply four"),
    )
    session = await probe.session(
        model=APPEND_MODEL, append_system_prompt=APPEND_MARKER
    )
    await session.chat("alpha")
    await session.chat("beta")

    first = probe.context(APPEND_MODEL, 0)
    assert (first.system or "").count(APPEND_MARKER) == 1, first.describe()

    child = await session.fork("current")
    child_view = probe.history(child)
    assert_fork_of(probe.history(session), child_view, "current")
    await child.chat("child-next")
    source_req = probe.request(APPEND_MODEL, 1)  # 源会话 "beta" 请求
    child_req = probe.request(APPEND_MODEL, 2)  # 子会话 "child-next" 请求
    _assert_prefix_identity(source_req, child_req, shared=3)
    assert child_req.body["messages"][0]["content"].count(APPEND_MARKER) == 1

    # 逐出水合（resume 重建 agent）：同一会话的下一轮请求仍同前缀
    await evict_and_wait_inactive(probe, child.session_id)
    hydrated = await _hydrate(probe, child.session_id)
    await hydrated.chat("after-hydrate")

    hydrated_req = probe.request(APPEND_MODEL, 3)
    # 水合前的全部消息都是水合后请求的前缀（含 system / tools / 开关）
    _assert_prefix_identity(
        child_req, hydrated_req, shared=len(child_req.context().messages)
    )
    assert APPEND_MARKER in hydrated_req.body["messages"][0]["content"]


@pytest.mark.probe_env(models=[STATE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_dynamic_state_and_overrides_survive_rehydrate(probe: Probe) -> None:
    """创建 override 与运行时开关在水合后依旧生效，请求前缀不变。"""
    probe.register(STATE_MODEL, Turn.of(text="reply one"), Turn.of(text="reply two"))
    session = await probe.session(
        model=STATE_MODEL,
        system_prompt="PROBE-BASE-PROMPT",
        append_system_prompt="PROBE-APPENDED",
        tools=["Read", "Glob"],
        max_turns=5,
        effort="low",
        yolo=False,
    )
    await session.chat("alpha")

    # 运行时开关（显式动作）——与创建 override 一起构成"该会话的有效状态"
    await probe.driver_required.http.update_session(session.session_id, thinking=False)
    info = await session.info()
    assert info["thinking"] is False, info
    assert info["yolo"] is False, info
    assert info["reasoning_effort"] == "low", info

    await session.chat("beta")
    before_req = probe.request(STATE_MODEL, 1)
    assert "PROBE-BASE-PROMPT" in before_req.body["messages"][0]["content"]
    assert "PROBE-APPENDED" in before_req.body["messages"][0]["content"]
    assert before_req.body.get("enable_thinking") is False

    # 重启语义：逐出（丢内存态）→ 按需水合（resume 重建 agent）
    await evict_and_wait_inactive(probe, session.session_id)
    hydrated = await _hydrate(probe, session.session_id)

    info = await hydrated.info()
    assert info["thinking"] is False, info
    assert info["yolo"] is False, info
    assert info["reasoning_effort"] == "low", info
    assert sorted(info["tools"]) == ["Glob", "Read"], info
    metadata = probe.history(hydrated).metadata() or {}
    assert metadata["max_turns"] == 5, metadata

    await hydrated.chat("gamma")
    after_req = probe.request(STATE_MODEL, 2)

    # 前缀身份逐项对账：水合前后的请求共享全部旧消息（含 system 段与 tools）
    _assert_prefix_identity(before_req, after_req, shared=3)


REBUILD_MODEL = "probe/persist-rebuild"


@pytest.mark.probe_env(models=[REBUILD_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_recorded_switches_survive_provider_rebuild(probe: Probe) -> None:
    """`/api/system/reload` 换掉 provider 实例后，记录在案的开关重贴（前缀不漂移）。

    reload 按新配置重建活跃 provider：provider 级 extra_body 状态
    （thinking / reasoning_effort）随之归零——不重贴就会悄悄退回配置默认，
    下一次请求的前缀与前一轮不一致（"重建后前缀漂移"的第三条路径），
    且与 metadata 记录失配。
    """
    probe.register(
        REBUILD_MODEL,
        Turn.of(text="reply one"),
        Turn.of(text="reply two"),
    )
    session = await probe.session(model=REBUILD_MODEL)
    http = probe.driver_required.http
    await http.update_session(
        session.session_id, thinking=False, reasoning_effort="low"
    )
    await session.chat("alpha")

    before_req = probe.request(REBUILD_MODEL, 0)
    assert before_req.body.get("enable_thinking") is False, before_req.body
    assert before_req.body.get("reasoning_effort") == "low", before_req.body

    reload_result = await http.reload()
    assert reload_result.get("ok") is True, reload_result

    await session.chat("beta")
    after_req = probe.request(REBUILD_MODEL, 1)
    # 前缀身份：system / tools 声明 / 处理开关 / 全部旧消息逐项一致
    _assert_prefix_identity(
        before_req, after_req, shared=len(before_req.context().messages)
    )
