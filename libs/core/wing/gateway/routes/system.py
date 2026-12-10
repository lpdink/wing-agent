# wing/gateway/routes/system.py — 系统级 HTTP 端点

"""系统级端点：commands、models、agents、reload、shutdown。

Route handler 只做参数验证和 HTTP 响应构造——业务逻辑在 WingRuntime 中。
"""

from __future__ import annotations

import asyncio
import os
import signal
from typing import TYPE_CHECKING

from fastapi import APIRouter, HTTPException, Request

from wing.event import CommandInfo
from wing.gateway.protocol import (
    AgentsResponse,
    CommandsResponse,
    ModelCapabilities,
    ModelDetail,
    ModelsResponse,
    ReloadResponse,
    ResolveAgentRequest,
    ResolvedAgent,
    ToolInfo,
    ToolsListResponse,
)
from wing.gateway.projection import build_reload_response, build_resolved_agent
from wing.gateway.routes._common import get_server
from wing.commands import magic_registry

if TYPE_CHECKING:
    # 注解专用：路由只经 runtime 拿数据，不在运行期 import config。
    from wing.config import ModelRef

router = APIRouter(tags=["system"])


@router.get(
    "/api/commands",
    response_model=CommandsResponse,
    summary="获取可用命令列表",
)
async def list_commands(request: Request) -> CommandsResponse:
    """获取所有已注册的 prompt 类型命令信息列表。"""
    commands = [
        CommandInfo(
            name=cmd.name,
            aliases=cmd.aliases,
            description=cmd.description,
            params=cmd.params,
        )
        for cmd in magic_registry.list_all()
        if cmd.source == "prompt"
    ]
    return CommandsResponse(commands=commands)


def _model_detail(ref: ModelRef) -> ModelDetail:
    """域层目录条目 → wire 模型（唯一投影点）。

    ``display_name`` 保持可空（未声明 = null 这个事实），回落调用名是渲染层的事。
    压缩阈值用**生效值**（声明 = 原值；未声明 = 声明层默认）：前端据此渲染
    "这个模型的上下文窗口"。
    """
    return ModelDetail(
        id=ref.id,
        name=ref.name,
        display_name=ref.spec.display_name,
        description=ref.spec.description,
        context_window_tokens=ref.spec.context_window_tokens,
        keep_recent_tokens=ref.spec.keep_recent_tokens,
        capabilities=ModelCapabilities(vision=ref.spec.capabilities.vision),
    )


@router.get(
    "/api/models",
    response_model=ModelsResponse,
    summary="获取可用模型目录",
)
async def list_models(request: Request) -> ModelsResponse:
    """可用模型目录（按 provider 分组嵌套）——经 runtime 取配置的静态投影。

    无网络请求：目录的唯一来源是配置声明（``providers[].models``）。
    """
    from wing.gateway.protocol import ProviderModels

    server = get_server(request)
    return ModelsResponse(
        providers=[
            ProviderModels(
                provider=group.provider,
                models=[_model_detail(ref) for ref in group.models],
            )
            for group in server.runtime.list_models()
        ]
    )


@router.get(
    "/api/agents",
    response_model=AgentsResponse,
    summary="获取可用 agent 模板列表",
)
async def list_agents(request: Request) -> AgentsResponse:
    """获取所有已配置的 agent 模板名称和默认模板。"""
    server = get_server(request)
    tm = server.runtime.template_manager
    return AgentsResponse(
        agents=tm.all_names,
        default_agent=tm.default_name,
    )


@router.post(
    "/api/agent/resolve",
    response_model=ResolvedAgent,
    summary="解析 agent 生效配置",
)
async def resolve_agent(body: ResolveAgentRequest, request: Request) -> ResolvedAgent:
    server = get_server(request)
    try:
        template_name, agent = server.runtime.resolve_agent(
            body.template, body.agent, body.thinking, workspace=body.workspace
        )
    except ValueError as e:
        raise HTTPException(status_code=400, detail=str(e)) from e
    return build_resolved_agent(template_name, agent)


@router.post(
    "/api/system/reload",
    response_model=ReloadResponse,
    summary="热重载全局配置",
)
async def reload_system(request: Request) -> ReloadResponse:
    """热重载 config.yaml、hooks、prompt commands、OpenAI provider、skills & rules、log level。"""
    server = get_server(request)
    result = await server.runtime.reload_system()
    await server.reconcile_fleet(result)
    return build_reload_response(result)


@router.post(
    "/api/shutdown",
    summary="优雅关闭 Gateway",
)
async def shutdown() -> dict[str, str]:
    """优雅关闭 Gateway 进程。"""
    asyncio.get_running_loop().call_later(0.1, os.kill, os.getpid(), signal.SIGTERM)
    return {"status": "shutting_down"}


@router.get(
    "/api/tools",
    response_model=ToolsListResponse,
    summary="获取全局工具列表",
)
async def list_tools() -> ToolsListResponse:
    """列出所有已注册工具（含内置 + 远程），平铺列表。"""
    from wing.tool_registry import ToolRef, tool_registry

    return ToolsListResponse(
        tools=[
            ToolInfo(
                ref=str(ToolRef(namespace=t.namespace, name=t.name)),
                namespace=t.namespace,
                name=t.name,
                llm_name=t.effective_llm_name,
                description=t.description,
            )
            for t in tool_registry.tools
        ]
    )
