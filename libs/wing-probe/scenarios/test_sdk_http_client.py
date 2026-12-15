"""`wing_sdk.GatewayClient` 的整机契约：不经 probe driver 的 HTTP 全链路。

probe 自己的 driver 继承 `GatewayClient` 但**覆盖了**它的两处出网口（`_post` / `_get`）
来做留档，因此 SDK 自带的实现（含 `raise_for_status` 与 query 拼装）在整机测试里一直是
死代码。本文件用**原样的** `GatewayClient` 直接对真网关跑：会话全生命周期、查询端点、
错误面（非 2xx 抛 `httpx.HTTPStatusError`）与优雅停机。

两个用例：

- ``test_gateway_client_drives_a_full_session``：`async with` 生命周期 + health / models /
  agents / commands；`create_session(template_name=…)` 建会话、`subscribe` 订阅、
  `send_message` 投递（事件由 probe 侧的订阅观测，轮次收尾与 `get_session` /
  `get_session_info` / `get_branches` 的响应逐字段对账）、`update_session` 改标题、
  `unsubscribe` / `resume_session` / `list_sessions`；`get_session` 打不存在的 id 得到
  `HTTPStatusError`（404），`create_session` 打不存在的模板得到 400 而不是静默建会话，
  `send_message(tool_call_id="")` 得到 400 且**不**留下一句普通的用户消息。
- ``test_gateway_client_shutdown_stops_the_gateway``：`shutdown()` 真的让网关进程退出
  （进程退出码 + 端口不再应答），不是"回个 ok 就完了"。
"""

from __future__ import annotations

import asyncio

import httpx
import pytest

from _sdk_helpers import TURN_WITHIN, client_for
from wing_probe import Probe, Turn

SESSION_MODEL = "probe/sdk-http-session"

#: 客户端自报的 client_id（subscribe / unsubscribe 的 X-Client-Id）。
CLIENT_ID = "sdk-http-client"

SHUTDOWN_WAIT = 10.0


@pytest.mark.probe_env(models=[SESSION_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_gateway_client_drives_a_full_session(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> None:
    """原样 GatewayClient 建会话 → 投递 → 查询 → 更新 → 错误面。"""
    # 客户端走 httpx 的默认 trust_env；driver 为此自己重建了 client。这里只把 loopback
    # 加进 NO_PROXY，开发机上的系统代理就不会把 127.0.0.1 的请求转走。
    monkeypatch.setenv("NO_PROXY", "127.0.0.1,localhost")

    probe.register(
        SESSION_MODEL,
        Turn.of(text="first reply"),
        Turn.of(text="second reply"),
    )

    async with client_for(probe) as client:
        # 查询端点：网关自报的身份面（与 driver 走的是同一个端点，这里验 SDK 的拼装）。
        health = await client.health()
        assert health.get("status") == "ok", health
        models = await client.get_models()
        assert [provider["provider"] for provider in models["providers"]] == [
            "probe"
        ], models
        declared = [item["id"] for item in models["providers"][0]["models"]]
        assert SESSION_MODEL in declared, declared
        agents = await client.get_agents()
        assert agents["default_agent"] in agents["agents"], agents
        commands = await client.get_commands()
        assert isinstance(commands["commands"], list), commands

        workspace = probe.workspace / "sdk-client"
        workspace.mkdir(parents=True, exist_ok=True)
        created = await client.create_session(
            template_name="default",
            workspace=str(workspace),
            agent={"model_id": SESSION_MODEL},
        )
        session_id = created["session_id"]

        # 事件观测交给 probe（SDK 客户端只负责送达），断言落在 turn 收尾与响应体上。
        session = await probe.resume(session_id)
        info = await client.get_session_info(session_id)
        assert info["status"] == "idle", info
        assert info["model_id"] == SESSION_MODEL, info

        sent = await client.send_message(session_id, "hello over the SDK client")
        assert sent["ok"] is True and sent["request_id"], sent
        turn = await session.watch.expect("turn_result", within=TURN_WITHIN)
        assert turn.data["subtype"] == "success", turn.data
        assert turn.data["result"] == "first reply", turn.data

        # 首条消息为无标签会话设置标题，使它进入列表。
        listing = await client.list_sessions()
        assert session_id in [item["id"] for item in listing["sessions"]], listing

        detail = await client.get_session(session_id)
        assert detail["session_id"] == session_id, detail
        assert [message["role"] for message in detail["messages"]] == [
            "user",
            "assistant",
        ], detail["messages"]
        assert detail["messages"][0]["content"] == "hello over the SDK client"
        assert detail["workspace"] == str(workspace), detail

        updated = await client.update_session(session_id, title="renamed by the SDK")
        assert updated["ok"] is True, updated
        assert (await client.get_session(session_id))["name"] == "renamed by the SDK"

        # 第二轮：同一会话继续可用（subscribe 未打断 agent 的既有绑定）。
        await client.send_message(session_id, "and again")
        second = await session.watch.expect("turn_result", within=TURN_WITHIN)
        assert second.data["result"] == "second reply", second.data
        branches = await client.get_branches(session_id)
        # 节点内容 / `(current)` 标记的所有者是 fork / rewind 场景；这里只要"SDK 解析出了
        # 可回退节点"这一件事（下一条 fork 用它拿到 target_uuid）。
        assert all(
            {"uuid", "content", "role"} <= set(target) for target in branches["targets"]
        ), branches["targets"]

        # 订阅通道要求该 client_id 有活跃 WS：纯 HTTP 客户端被拒（400），
        # 借 probe 的 WS client_id 才能真的落到会话查找上（不存在的会话 404）。
        with pytest.raises(httpx.HTTPStatusError) as no_ws:
            await client.subscribe(session_id, CLIENT_ID)
        assert no_ws.value.response.status_code == 400, no_ws.value.response.text
        assert no_ws.value.response.json()["detail"] == "client not connected"
        ws_client_id = probe.driver_required.client_id
        assert (await client.subscribe(session_id, ws_client_id))["ok"] is True
        with pytest.raises(httpx.HTTPStatusError) as unknown_session:
            await client.subscribe("no-such-session", ws_client_id)
        assert unknown_session.value.response.status_code == 404
        assert (await client.unsubscribe(session_id, ws_client_id))["ok"] is True

        resumed = await client.resume_session(session_id)
        assert resumed["session_id"] == session_id, resumed

        # 空闲会话上的中断是幂等 no-op（不 409、不报错）。
        assert (await client.interrupt_session(session_id))["ok"] is True
        # 分叉到第一条用户消息：返回子会话 id（与源会话不同）且可查询。
        fork = await client.fork_session(session_id, branches["targets"][0]["uuid"])
        assert fork["session_id"] != session_id, fork
        assert (await client.get_session_info(fork["session_id"]))["status"] == "idle"
        # 系统热重载：SDK 的具名方法打到同一个端点（逐项名单的所有者是
        # `test_system_reload.py`，这里只钉"解析出了结果对象"）。
        reloaded = await client.reload()
        assert reloaded["ok"] is True and reloaded["results"], reloaded

        # 错误面：非 2xx 必须抛出（不能把错误当成正常响应继续走）。
        with pytest.raises(httpx.HTTPStatusError) as missing:
            await client.get_session("no-such-session")
        assert missing.value.response.status_code == 404, missing.value.response.text

        with pytest.raises(httpx.HTTPStatusError) as bad_template:
            await client.create_session(template_name="no-such-template")
        assert bad_template.value.response.status_code == 400, (
            bad_template.value.response.text
        )
        assert "template" in bad_template.value.response.text.lower()

        # 定向答复的空串 id：客户端把值原样发出去，服务端按「没有这个等待项」明确拒绝
        # （400），而不是被客户端吞掉后退化成一句普通用户消息。
        before_reject = await client.get_session(session_id)
        with pytest.raises(httpx.HTTPStatusError) as empty_waiter:
            await client.send_message(session_id, "not a reply", tool_call_id="")
        assert empty_waiter.value.response.status_code == 400, (
            empty_waiter.value.response.text
        )
        assert "feedback waiter" in empty_waiter.value.response.text
        # 拒绝发生在投递之前：历史里不会因此多出一句假的用户消息。
        after_reject = await client.get_session(session_id)
        assert after_reject["messages"] == before_reject["messages"]
        assert "not a reply" not in [
            message["content"] for message in after_reject["messages"]
        ]

    session.watch.assert_never("error")
    assert session_id in [
        item["id"]
        for item in (await probe.driver_required.http.list_sessions())["sessions"]
    ]


@pytest.mark.probe_env
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_gateway_client_shutdown_stops_the_gateway(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> None:
    """`shutdown()` 让网关进程真的退出（端口不再应答）。"""
    monkeypatch.setenv("NO_PROXY", "127.0.0.1,localhost")
    process = probe.env.process
    assert process is not None

    async with client_for(probe) as client:
        assert (await client.health())["status"] == "ok"
        response = await client.shutdown()
        assert response, response

    # `wait` 只在进程真的退出后返回（超时抛 `TimeoutExpired` ⇒ 用例失败）。
    await asyncio.to_thread(process.wait, timeout=SHUTDOWN_WAIT)
    with pytest.raises(httpx.ConnectError):
        async with client_for(probe) as late:
            await late.health()
