"""工具引用（tool ref）场景：畸形 / 未注册的引用被拒，且不改动工具集。

被守的语义（`tool_registry.ToolRef.parse` + `resolve` + `WingAgent.set_tools` +
`POST /api/session/update`）：

- 引用字符串有三种形态：裸名（``Read``）、``namespace.name``、
  ``org.team.name``（右切一次）；**畸形引用**（空串、``.Bash``、``Bash.``）不是异常
  上抛，而是"解析不出来"→ 与"没注册过"同一条 400 回执；
- 更新是**全量替换**且**要么全成、要么零变更**：任一引用解析失败即 400，会话原来的
  工具声明原样（下一次请求的 ``tools`` 与失败前逐字相同、链上没有 System Reminder）。

断言面：HTTP 400 的 `detail` 文案、下一次 LLM 请求的工具声明、落盘链（零变更）。
"""

from __future__ import annotations

import pytest

from wing_probe import DriverHttpError, Probe, Turn

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
REF_MODEL = "probe/tools-ref"

#: 畸形 / 未注册的引用（三种形状各一条，末条是合法形状但没注册）。
BAD_REFS = ["", ".Bash", "Bash.", "nope.Nope"]


@pytest.mark.probe_env(models=[REF_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_bad_tool_refs_are_rejected_and_leave_the_toolset_untouched(
    probe: Probe,
) -> None:
    """四条坏引用各回 400「cannot resolve tool reference」，工具集零变更。

    WHEN 会话以 ``Read`` 建好后连续四次用畸形 / 未注册的引用做全量替换
    THEN 每次都是 HTTP 400，`detail` 逐字为 ``cannot resolve tool reference: '<ref>'``；
    AND 之后一轮请求声明的工具集仍是建会话时的 ``Read``（失败不半途应用），
    链上也没有热切换留下的 System Reminder。
    """
    probe.register(REF_MODEL, Turn.of(text="still here"))
    session = await probe.session(model=REF_MODEL, tools=["Read"])
    before = probe.history(session).records

    for ref in BAD_REFS:
        with pytest.raises(DriverHttpError) as failure:
            await session.set_tools([ref, "Write"])
        assert failure.value.status == 400, failure.value
        assert failure.value.call.response["detail"] == (
            f"cannot resolve tool reference: '{ref}'"
        ), failure.value.call.response

    await session.chat("the tool set did not change")
    assert probe.context(REF_MODEL, index=0).tool_names == ["Read"]
    assert probe.history(session).messages()[-1]["content"] == "still here"
    assert [record["uuid"] for record in before] == [
        record["uuid"] for record in probe.history(session).records[: len(before)]
    ]
