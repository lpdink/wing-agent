"""并发 `POST /api/session/update {agent}`：串行生效、会话照常可用（issue #339）。

- 并发两次 `agent=` 更新**都被接受**（`{"ok": true}`，不是 409 busy）——切模板是
  幂等的设置动作，排队而不是拒绝（拒绝会把它变成一个用户看不懂的失败）；
- 两次都落在同一个会话上，串行后收敛到同一个模板：`/api/session/get` 的
  `template_name` 与落盘 metadata 一致，不是「后一次把前一次截断成半截状态」；
- 切换后会话照常跑下一轮：链上没有重复 / 丢失的消息，也没有 error 事件。

WHEN 并发发两次 `agent=<第二个模板>`；THEN 都是 200、`session/get` 与落盘
metadata 都是新模板、下一轮对话成功且链上恰好一条新回合、`watch` 里没有 error。
"""

from __future__ import annotations

import asyncio
from typing import Any

import pytest

from wing_probe import Probe, Turn

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
MODEL = "probe/session-state-lock"

#: 并发切过去的第二个模板（模型仍是剧本里的 probe 模型，系统提示词与默认模板不同）。
ALT_AGENT = "probe-lock-alt"
ALT_SYSTEM_PROMPT = "You are the alternate template."


async def _add_alt_template(probe: Probe) -> None:
    """把第二个模板写进配置（`agents` 只能经 settings 文档增删）。"""
    http = probe.driver_required.http
    current = await http.request("GET", "/api/settings/get")
    document = current["values"]
    document["agents"].append(
        {
            "name": ALT_AGENT,
            "model": MODEL,
            "system_prompt": ALT_SYSTEM_PROMPT,
            "tools": ["Read"],
        }
    )
    saved = await http.request(
        "POST",
        "/api/settings/set",
        body={"base": current["fingerprint"], "document": document},
    )
    assert saved["ok"] is True, saved


async def _switch(http: Any, session_id: str, agent: str) -> dict:
    payload = await http.update_session(session_id, agent=agent)
    assert payload == {"ok": True}, payload
    return payload


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_concurrent_template_switches_are_serialized(probe: Probe) -> None:
    probe.register(
        MODEL,
        Turn.of(text="reply one"),
        Turn.of(text="reply two"),
    )
    await _add_alt_template(probe)
    http = probe.driver_required.http
    session = await probe.session(model=MODEL)
    first = await session.chat("alpha")
    assert first.data["subtype"] == "success", first.data

    # 并发两次切模板（两个客户端 / 一次重试 / TUI 连点两下）：都成功，不 409。
    await asyncio.gather(
        _switch(http, session.session_id, ALT_AGENT),
        _switch(http, session.session_id, ALT_AGENT),
    )

    state = await session.get()
    assert state["template_name"] == ALT_AGENT, state
    # 活着的是**新模板**的 agent（不是「模板名换了、agent 还是旧的」）
    assert state["agent"]["system_prompt"] == ALT_SYSTEM_PROMPT, state
    assert state["agent"]["tools"] == ["Read"], state
    assert state["agent"]["model_id"] == MODEL, state
    metadata = probe.history(session).metadata() or {}
    assert metadata.get("template_name") == ALT_AGENT, metadata

    # 切换后照常对话：链上恰好一条新回合（不重复、不丢），没有 error 事件。
    second = await session.chat("beta")
    assert second.data["subtype"] == "success", second.data
    reminder = state["messages"][2]
    assert reminder["sender"] == "system" and "Removed: " in reminder["content"]
    assert (
        probe.request(MODEL, 1).body["tools"] == probe.request(MODEL, 0).body["tools"]
    )
    assert [message["content"] for message in (await session.get())["messages"]] == [
        "alpha",
        "reply one",
        reminder["content"],
        "beta",
        "reply two",
    ], "并发切换后链上多出或少了消息"
    session.watch.assert_never("error")
