# wing/gateway/app.py — FastAPI App 工厂

"""创建 FastAPI app 实例，注入元数据，注册路由。

将 app 创建从 GatewayServer 中提取为独立工厂函数，
便于测试（TestClient）和未来 daemon 模式复用。
"""

from __future__ import annotations

from collections.abc import AsyncGenerator
from contextlib import asynccontextmanager
from typing import TYPE_CHECKING

from fastapi import FastAPI, Request
from fastapi.exceptions import RequestValidationError
from starlette.exceptions import HTTPException as StarletteHTTPException
from starlette.middleware.gzip import GZipMiddleware
from starlette.responses import JSONResponse

from wing.common.logger import install_loop_exception_logger
from wing.gateway import metrics as gateway_metrics
from wing.gateway.auth import AuthMiddleware, LOOPBACK_HOSTS
from wing.gateway.cors import install_cors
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
        # 404 + 显式 error 码（同 setup_mode 的手法）：状态码与"真不存在"一致
        # （不给探测反馈），但 error 码让客户端能给出**可行动**的提示而不是
        # 干巴巴的 "session not found"。SessionArchivedError 刻意不是 LookupError
        # ——路由的 `except LookupError` 不会把它吞成普通 404，这里才收得到。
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
        server.start_background()
        loop_lag_sampler.start()
        await watchdog.start()
        try:
            await server.start_fleet()
            yield
        finally:
            await server.fleet.stop()
            await loop_lag_sampler.stop()
            await watchdog.stop()
            await terminals.shutdown()
            # 在场会话的用量账本先落盘（回合收尾之外的兜底：回合进行中进程
            # 退出也不丢最后一次累计）；setup mode 下没有会话（runtime 是替身）。
            if not server.in_setup_mode:
                server.runtime.sm.flush_usage()
            await server.stop_background()
            # provider 池是全进程共享资源，生命周期随进程：lifespan 收尾
            # （uvicorn 优雅停机，含 /api/shutdown → SIGTERM 路径）是它的
            # 终结入口——关掉全部 client，释放 keepalive socket。
            from wing.provider.pool import close_providers

            await close_providers()
            # 进程级 SQLite（审计行 / 唤醒触发器）：连接同样随进程收尾，幂等。
            from wing.db import close_database

            close_database()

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
    # 客户端协商 gzip 才压缩（Accept-Encoding 命不命中由请求头决定，没有开关）。
    # 不协商的客户端 body 与 Content-Length 不变，但 ≥minimum_size 的响应会多一条
    # Vary: Accept-Encoding（identity 也一样——响应随 Accept-Encoding 变化，共享缓存
    # 靠它区分）。<minimum_size 的响应完全不进这条路径；206 / 已带 Content-Encoding
    # / 排除表里的类型（text/event-stream、image/png|jpeg|gif|webp|avif、audio/*、
    # video/*、font/woff*、application/zip|gzip|x-gzip|grpc…）原样透传——排除表是
    # **显式清单**而不是 `image/*` 通配：`image/svg+xml`、`image/bmp` 照压。
    # 放最内层：鉴权 / setup 守门的拒绝响应（几十字节）不经压缩。
    # 压缩在事件循环上做，只有**单条** body message ≥ thread_minimum_size（128 KiB，
    # Starlette 默认）时才卸载到线程：一次发完的 JSON（session list / archive）整块
    # 走线程；FileResponse（64 KiB 分块）与 fleet 代理的流式块都小于阈值，仍在 loop 上
    # （实测 zlib(6)：7 KB 0.12 ms、793 KB 4.86 ms）。
    # 口径变化：HttpMetricsMiddleware 在最外层，duration 从此**包含**压缩耗时（不含
    # 卸载到线程那部分的 loop 时间）；不另加指标。
    app.add_middleware(GZipMiddleware, minimum_size=1024, compresslevel=6)
    # Starlette 后 add 的在外层。HTTP 计量在最外层，覆盖预检和鉴权拒绝。
    # CORS 在鉴权外侧应答无凭据预检。鉴权先于 setup 守门检查 loopback。
    app.add_middleware(SetupGuardMiddleware)
    app.add_middleware(AuthMiddleware)
    install_cors(app, server.cors_origins, bound_loopback=server.host in LOOPBACK_HOSTS)
    app.add_middleware(gateway_metrics.HttpMetricsMiddleware)
    _register_error_handlers(app)
    register_routes(app)

    return app
