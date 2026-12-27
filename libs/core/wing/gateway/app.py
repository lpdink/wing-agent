# wing/gateway/app.py — FastAPI App 工厂

"""创建 FastAPI app 实例，注入元数据，注册路由。

将 app 创建从 GatewayServer 中提取为独立工厂函数，
便于测试（TestClient）和未来 daemon 模式复用。
"""

from __future__ import annotations

import asyncio
from collections.abc import AsyncGenerator
from contextlib import AsyncExitStack, asynccontextmanager
from typing import TYPE_CHECKING

from fastapi import FastAPI, Request
from fastapi.exceptions import RequestValidationError
from starlette.exceptions import HTTPException as StarletteHTTPException
from starlette.middleware.gzip import GZipMiddleware
from starlette.responses import JSONResponse

from wing.audit import audit_recorder
from wing.common.logger import install_loop_exception_logger
from wing.gateway import metrics as gateway_metrics
from wing.gateway.auth import AuthMiddleware, LOOPBACK_HOSTS
from wing.gateway.cors import install_cors
from wing.gateway.fleet.routes import FleetStreamMiddleware
from wing.gateway.loop_watchdog import LoopWatchdog
from wing.gateway.openapi import OPENAPI_METADATA
from wing.gateway.protocol import error_response
from wing.gateway.routes import register_routes
from wing.gateway.setup_guard import (
    SetupGuardMiddleware,
    SetupModeError,
    render_setup_detail,
)
from wing.gateway.terminal.service import TerminalService
from wing.session import SessionArchivedError

if TYPE_CHECKING:
    from wing.gateway.server import GatewayServer


def _register_error_handlers(app: FastAPI) -> None:
    """统一所有错误响应为 protocol.ErrorResponse 形状。

    - 注册在 starlette 的 HTTPException 基类上，同时覆盖 FastAPI 路由抛出的
      HTTPException（子类，400/404/500/504）与 router 层的 405/未知路由（父类）。
    - 单独处理请求体校验失败（RequestValidationError，422，非 HTTPException）。
    - 鉴权拒绝（401）由 AuthMiddleware 直接经 protocol.error_response 输出——
      中间件位于 ExceptionMiddleware 之外，抛异常不会被这里捕获。
    - setup mode 下访问 runtime（SetupModeError）也要有 503 + error="setup_mode"
      的形状：守门中间件已经保证这类访问不可达，这里是万一可达时的安全网
      （也让 Rust 侧的 is_setup_mode() 拿到正确的协议形状）。
    """

    @app.exception_handler(StarletteHTTPException)
    async def _on_http_exception(
        request: Request, exc: StarletteHTTPException
    ) -> JSONResponse:
        detail = None if exc.detail is None else str(exc.detail)
        return error_response(exc.status_code, detail, headers=exc.headers)

    @app.exception_handler(RequestValidationError)
    async def _on_validation_error(
        request: Request, exc: RequestValidationError
    ) -> JSONResponse:
        detail = "; ".join(str(e.get("msg", "invalid")) for e in exc.errors())
        return error_response(422, detail or "validation error")

    @app.exception_handler(SetupModeError)
    async def _on_setup_mode(request: Request, exc: SetupModeError) -> JSONResponse:
        # 显式覆盖 error 码：HTTP_ERROR_TYPES[503] 是通用的 service_unavailable。
        return error_response(
            503, render_setup_detail(exc.problems), error="setup_mode"
        )

    @app.exception_handler(SessionArchivedError)
    async def _on_session_archived(
        request: Request, exc: SessionArchivedError
    ) -> JSONResponse:
        # 404 + 显式 error 码（同 setup_mode 的手法）：状态码与"真不存在"一致（不给探测反馈），error 码让客户端
        # 能给出**可行动**的提示。SessionArchivedError 刻意不是 LookupError——路由的 `except LookupError` 不会
        # 把它吞成普通 404，这里才收得到。
        return error_response(404, str(exc), error="session_archived")


def create_app(server: GatewayServer, terminals: TerminalService) -> FastAPI:
    """创建 FastAPI app 并注册所有路由。

    Args:
        server: GatewayServer 实例，通过 app.state 注入给 routes
        terminals: 终端服务（PTY 槽位）。由 ``GatewayServer`` 建好再交进来——
            ``terminal-reap`` 后台任务装配时要拿走同一个实例（见
            ``wing.background.terminal_reap``），而装配发生在 ``create_app`` 之前。
            app 只负责把它挂上 ``app.state`` 并在 lifespan 收尾时 shutdown。

    Returns:
        配置好的 FastAPI app
    """

    loop_lag_sampler = gateway_metrics.LoopLagSampler()
    watchdog = LoopWatchdog()

    @asynccontextmanager
    async def lifespan(_app: FastAPI) -> AsyncGenerator[None, None]:
        """进程生命周期钩子：启停后台周期任务（uvicorn 自动调用）。

        不启 lifespan（如无上下文的 TestClient）时后台任务完全不跑——
        单测与嵌入式使用零副作用。
        """
        install_loop_exception_logger()
        try:
            audit_recorder.start()
            server.start_background()
            loop_lag_sampler.start()
            await watchdog.start()
            await server.start_fleet()
            yield
        finally:
            from wing.db import close_database
            from wing.provider.pool import close_providers

            runtime = None if server.in_setup_mode else server.runtime
            async with AsyncExitStack() as cleanup:
                # 逆序收尾。后台任务停稳后再关闭其依赖的存储。
                cleanup.callback(close_database)
                cleanup.push_async_callback(asyncio.to_thread, audit_recorder.stop)
                cleanup.push_async_callback(close_providers)
                if runtime is not None:
                    cleanup.push_async_callback(runtime.close_memory)
                cleanup.push_async_callback(server.stop_background)
                if runtime is not None:
                    cleanup.callback(runtime.sm.flush_usage)
                cleanup.push_async_callback(terminals.shutdown)
                cleanup.push_async_callback(watchdog.stop)
                cleanup.push_async_callback(loop_lag_sampler.stop)
                cleanup.push_async_callback(server.fleet.stop)
                if runtime is not None:
                    # LIFO: drain Dream before the provider, memory, and cache dependencies.
                    cleanup.push_async_callback(runtime.sm.stop_dreaming)

    app = FastAPI(
        title=OPENAPI_METADATA["title"],
        description=OPENAPI_METADATA["description"],
        version=OPENAPI_METADATA["version"],
        servers=OPENAPI_METADATA["servers"],
        openapi_tags=OPENAPI_METADATA["tags"],
        lifespan=lifespan,
    )

    app.state.server = server
    app.state.terminals = terminals
    app.state.loop_lag_sampler = loop_lag_sampler
    gateway_metrics.install()
    # 客户端协商 gzip 才压（无开关）：不协商者 body / Content-Length 不变，≥minimum_size 加 Vary: Accept-Encoding。
    # <阈值 / 206 / 已带 Content-Encoding / 排除表（显式清单，非 image/* 通配——svg+xml、bmp 照压）透传。
    # 放最内层（守门拒绝不经它）；loop 上压缩，单条 body ≥128 KiB 才卸载到线程；duration 含压缩（HttpMetrics 最外层）。
    app.add_middleware(GZipMiddleware, minimum_size=1024, compresslevel=6)
    # Starlette 后 add 的在外层。HTTP 计量在最外层，覆盖预检和鉴权拒绝。
    # CORS 在鉴权外侧应答无凭据预检。鉴权先于 setup 守门检查 loopback。
    # FleetStreamMiddleware 必须在所有 BaseHTTPMiddleware 外侧，才能拦下它们为截断流补发的结束帧。
    app.add_middleware(SetupGuardMiddleware)
    app.add_middleware(AuthMiddleware)
    app.add_middleware(FleetStreamMiddleware)
    install_cors(app, server.cors_origins, bound_loopback=server.host in LOOPBACK_HOSTS)
    app.add_middleware(gateway_metrics.HttpMetricsMiddleware)
    _register_error_handlers(app)
    register_routes(app)

    return app
