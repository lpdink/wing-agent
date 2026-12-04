"""SDK 场景的共用件：宿主生命周期、结果索引与请求 schema 视图。

为什么住 ``scenarios/`` 而不是 ``wing_probe/``：``wing_probe/toolhost.py`` 是 probe 自己的
**测试控制面**主机（留档调用 / 按需挂起 / 主动断开），而这里包的是**产品 SDK** 的
``ToolHost``（外部宿主的参考实现）。两者刻意不复用同一层——把产品宿主塞进 ``wing_probe``
会让"探针的假用户"和"被产品化的被测对象"混成一坨。

``host_running`` 而不是裸 ``create_task`` + ``try``：``ready`` 等不到时（注册永远完不成，
正是这些场景最该抓的回归）只取消那次 ``Event.wait``，宿主任务会带着一条活着的 WS 留在
网关 env 上——收尾放在 context manager 的 ``finally`` 里，失败路径同样取消。
"""

from __future__ import annotations

import asyncio
from collections.abc import AsyncGenerator
from contextlib import asynccontextmanager

from wing_sdk import ToolHost
from wing_sdk.http_client import GatewayClient

from wing_probe import Probe, Session

#: 注册完成 / WS 收尾的预算（本地实测亚秒级；放宽只为 CI 抖动）。
REGISTRATION_TIMEOUT = 30.0
#: 单轮 ReAct 收尾的上限（一轮里可能有多个工具）。
TURN_WITHIN = 60.0


def client_for(probe: Probe) -> GatewayClient:
    """原样的 SDK HTTP 客户端（与 probe driver 无关；只连本机网关）。"""
    return GatewayClient(probe.env.gateway_url)


@asynccontextmanager
async def host_running(host: ToolHost) -> AsyncGenerator[asyncio.Task[None]]:
    """跑 ``ToolHost.run()`` 并交出该任务；退出（含注册超时）时取消它。"""
    task = asyncio.create_task(host.run())
    try:
        await asyncio.wait_for(host.ready.wait(), REGISTRATION_TIMEOUT)
        yield task
    finally:
        task.cancel()
        await asyncio.gather(task, return_exceptions=True)


def results_of(session: Session) -> dict[str, dict]:
    """会话时间线上全部 ``tool_call_result``，按剧本给的 call id 索引（完成顺序无关）。"""
    return {
        event.data["tool_call_id"]: event.data
        for event in session.watch.events(type="tool_call_result")
    }


def schema_by_name(probe: Probe, model: str, index: int = 0) -> dict[str, dict]:
    """某次请求体里的工具声明，按 LLM 可见名索引。"""
    tools = probe.request(model, index).body["tools"]
    return {tool["function"]["name"]: tool["function"] for tool in tools}


async def remote_refs(probe: Probe, namespace: str) -> list[str]:
    """全局注册表里某个 namespace（= tool host 的 client_id）的工具引用（已排序）。"""
    listed = await probe.driver_required.http.list_tools()
    return sorted(
        tool["ref"] for tool in listed["tools"] if tool["namespace"] == namespace
    )
