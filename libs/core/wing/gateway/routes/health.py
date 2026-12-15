# wing/gateway/routes/health.py — 健康检查端点

"""GET /api/health — 服务健康检查。"""

from __future__ import annotations

import os
from typing import TYPE_CHECKING

from fastapi import APIRouter, Request

from wing.build_info import get_commit, resolve_version
from wing.config.loader import get_wing_home
from wing.gateway.protocol import HealthResponse
from wing.gateway.routes._common import get_server

if TYPE_CHECKING:
    from wing.gateway.server import GatewayServer

router = APIRouter(tags=["health"])


def _wing_home() -> str | None:
    """网关进程解析后的 WING_HOME 根目录（绝对路径）；没法给出时返回 ``None``。

    规则只有一份：``get_wing_home()`` 给出 ``$WING_HOME/core``（或 ``~/.wing/core``），
    父目录就是那份 home。**绝对化**是契约的一部分：``WING_HOME`` 可以写成相对路径
    （``./x``），那样的值只按**网关进程的 cwd** 解释；收到它的前端拿自己的 cwd 去解
    就会认错网关（两个不同目录被当成同一份 home）。发绝对路径之后，两边比的是同一个
    目录（symlink 的归一边界留给前端：它在自己的机器上 canonicalize）。

    非 UTF-8 的 ``WING_HOME``（Unix 上 ``os.environ`` 用 surrogateescape 解码，字节原
    样保留）发不出去：这样的串进不了 JSON（FastAPI 用 ``ensure_ascii=False`` + utf-8
    编码，会抛 ``UnicodeEncodeError``），整个 ``/api/health`` 会变成 500 —— 那比没有
    身份字段更糟（前端会以为网关根本没在跑，转而尝试抢占同一个端口）。这类路径如实
    发 ``null``，语义与老网关相同：前端说「无法确认 WING_HOME」并放行。
    """
    root = os.path.abspath(get_wing_home().parent)
    try:
        root.encode("utf-8")
    except UnicodeEncodeError:
        return None
    return root


def gateway_health(server: GatewayServer) -> HealthResponse:
    return HealthResponse(
        service="wing-gateway",
        status="ok",
        version=resolve_version(),
        commit=get_commit(),
        uptime=server.uptime,
        home=_wing_home(),
    )


@router.get("/api/health", response_model=HealthResponse, summary="健康检查")
async def health(request: Request) -> HealthResponse:
    """健康检查——返回服务身份、状态、版本、commit hash、运行时长和 WING_HOME 根目录。"""
    return gateway_health(get_server(request))
