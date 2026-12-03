"""工具引用（tool ref）场景：畸形 / 未注册的引用被拒，且不改动工具集。

被守的语义（`tool_registry.ToolRef.parse` + `resolve` + `WingAgent.set_tools` +
`POST /api/session/update`）：

- 引用字符串有三种形态：裸名（``Read``）、``namespace.name``、
  ``org.team.name``（右切一次）；**畸形引用**（空串、``.Bash``、``Bash.``）不是异常
  上抛，而是"解析不出来"→ 与"没注册过"同一条 400 回执；
- 更新是**全量替换**且**要么全成、要么零变更**：任一引用解析失败即 400，会话原来的
  工具声明原样——下一次请求声明的仍是原来的工具集，链上也没有热切换会注入的
  ``[System Reminder] Your available tools have changed.``。

断言面：HTTP 400 的 `detail` 文案、下一次 LLM 请求的工具声明与消息正文、落盘链前缀。
"""

from __future__ import annotations

import pytest

from wing_probe import DriverHttpError, Probe, Turn

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
REF_MODEL = "probe/tools-ref"

#: 畸形 / 未注册的引用（三种形状各一条，末条是合法形状但没注册）。
BAD_REFS = ["", ".Bash", "Bash.", "nope.Nope"]

#: 热切换注入的提醒锚点（`ContextManager._inject_tool_change_reminder` 的固定首行）。
REMINDER_HEADER = "[System Reminder] Your available tools have changed."


@pytest.mark.probe_env(models=[REF_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_bad_tool_refs_are_rejected_and_leave_the_toolset_untouched(
    probe: Probe,
) -> None:
    """四条坏引用各回 400「cannot resolve tool reference」，工具集零变更。

    WHEN 会话以 ``Read`` 建好、先跑完一轮（链非空，热切换语义才成立），再连续四次用
    畸形 / 未注册的引用做全量替换
    THEN 每次都是 HTTP 400，`detail` 逐字为 ``cannot resolve tool reference: '<ref>'``；
    AND 之后一轮的请求声明的仍是 ``Read``、消息里没有 System Reminder，
    AND 第二轮之前的落盘记录（uuid 序列）逐字未变——失败不半途应用。
    """
    probe.register(
        REF_MODEL,
        Turn.of(text="first reply"),
        Turn.of(text="second reply"),
    )
    session = await probe.session(model=REF_MODEL, tools=["Read"])
    await session.chat("establish the chain")
    before = [record["uuid"] for record in probe.history(session).records]
    assert before, "链必须先非空，否则热切换语义无从谈起"

    for ref in BAD_REFS:
        with pytest.raises(DriverHttpError) as failure:
            await session.set_tools([ref, "Write"])
        assert failure.value.status == 400, failure.value
        assert failure.value.call.response["detail"] == (
            f"cannot resolve tool reference: '{ref}'"
        ), failure.value.call.response

    await session.chat("the tool set did not change")
    request = probe.context(REF_MODEL, index=1)
    assert request.tool_names == ["Read"], request.tool_names
    assert REMINDER_HEADER not in "\n".join(
        message.content for message in request.messages
    ), request.describe()
    after = [record["uuid"] for record in probe.history(session).records]
    assert after[: len(before)] == before, "失败的工具集更新改动了已有记录"
