# wing/gateway/routes/__init__.py — 路由注册

"""统一注册所有 APIRouter 到 FastAPI app。"""

from __future__ import annotations

from fastapi import FastAPI


def register_routes(app: FastAPI) -> None:
    from ..fleet.routes import register_fleet_routes
    from ..terminal import terminal_router
    from ..workspace import workspace_router

    from .health import router as health_router
    from .memory import router as memory_router
    from .metrics import router as metrics_router
    from .session import router as session_router
    from .settings import router as settings_router
    from .system import router as system_router
    from .tools import router as tools_router
    from .usage import router as usage_router
    from .wake import router as wake_router
    from .ws import router as ws_router

    app.include_router(health_router)
    app.include_router(metrics_router)
    app.include_router(session_router)
    app.include_router(system_router)
    app.include_router(settings_router)
    app.include_router(tools_router)
    app.include_router(wake_router)
    app.include_router(usage_router)
    app.include_router(memory_router)
    app.include_router(workspace_router)
    app.include_router(terminal_router)
    app.include_router(ws_router)
    register_fleet_routes(app)
