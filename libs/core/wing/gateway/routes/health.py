# wing/gateway/routes/health.py — 健康检查端点

"""GET /api/health — 服务健康检查。"""

from __future__ import annotations

from typing import TYPE_CHECKING

from fastapi import APIRouter, Request

from wing.build_info import get_commit, resolve_version
from wing.gateway.protocol import HealthResponse
from wing.gateway.routes._common import get_server

if TYPE_CHECKING:
    from wing.gateway.server import GatewayServer

router = APIRouter(tags=["health"])


def gateway_health(server: GatewayServer) -> HealthResponse:
    return HealthResponse(
        service="wing-gateway",
        status="ok",
        version=resolve_version(),
        commit=get_commit(),
        uptime=server.uptime,
    )


@router.get("/api/health", response_model=HealthResponse, summary="健康检查")
async def health(request: Request) -> HealthResponse:
    """健康检查——返回服务身份、状态、版本、commit hash 和运行时长。"""
    return gateway_health(get_server(request))
