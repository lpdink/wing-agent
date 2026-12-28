"""Fleet discovery API and protocol-agnostic same-origin proxy."""

from __future__ import annotations

import asyncio
from collections.abc import AsyncIterator
from contextlib import suppress
from urllib.parse import quote, unquote_to_bytes, urlsplit

import httpx
from fastapi import APIRouter, FastAPI, Request, WebSocket
from starlette._utils import get_route_path
from starlette.requests import ClientDisconnect, HTTPConnection
from starlette.responses import JSONResponse, Response, StreamingResponse
from starlette.routing import Route
from starlette.types import ASGIApp, Message, Receive, Scope, Send
from starlette.websockets import WebSocketDisconnect
from websockets.asyncio.client import ClientConnection, connect
from websockets.exceptions import (
    ConnectionClosed,
    InvalidHandshake,
    InvalidStatus,
    InvalidURI,
)

from wing.common.logger import log
from wing.gateway.auth import ROLE_TOOL_RUNTIME, extract_key_from_ws
from wing.gateway.cors import origin_allowed
from wing.gateway.protocol import error_response
from wing.gateway.routes._common import get_server
from wing.gateway.routes.health import gateway_health

from .protocol import FleetHealth, FleetHost, FleetHostsResponse
from .ssh_config import LOCAL_ALIAS
from .supervisor import FleetConnection, FleetSupervisor
from .transport import LOOPBACK

router = APIRouter(tags=["fleet"])
_HOP_HEADERS = {
    b"connection",
    b"keep-alive",
    b"proxy-authenticate",
    b"proxy-authorization",
    b"proxy-connection",
    b"te",
    b"trailer",
    b"transfer-encoding",
    b"upgrade",
}
_WS_HANDSHAKE_HEADERS = {
    b"host",
    b"sec-websocket-key",
    b"sec-websocket-version",
    b"sec-websocket-extensions",
    b"sec-websocket-protocol",
}


def _hosts(request: Request) -> FleetHostsResponse:
    server = get_server(request)
    health = gateway_health(server)
    local = FleetHost(
        alias=LOCAL_ALIAS,
        status="online",
        health=FleetHealth(
            version=health.version, commit=health.commit, uptime=health.uptime
        ),
    )
    return FleetHostsResponse(hosts=[local, *server.fleet.hosts()])


@router.get("/api/fleet/hosts")
async def hosts(request: Request) -> FleetHostsResponse:
    return _hosts(request)


@router.post("/api/fleet/refresh")
async def refresh(request: Request) -> FleetHostsResponse:
    await get_server(request).refresh_fleet()
    return _hosts(request)


def _target(
    client: HTTPConnection,
) -> tuple[FleetSupervisor, str, FleetConnection | JSONResponse]:
    supervisor: FleetSupervisor = client.app.state.server.fleet
    alias: str = client.path_params["alias"]
    known, connection = supervisor.target(alias)
    if not known:
        return (
            supervisor,
            alias,
            error_response(
                404, f"Unknown Fleet host {alias!r}", error="fleet_unknown_host"
            ),
        )
    return supervisor, alias, connection or _offline(alias)


def _offline(alias: str) -> JSONResponse:
    return error_response(
        502,
        f"Fleet host {alias!r} is offline. Check SSH and the remote Gateway.",
        error="fleet_host_offline",
    )


def _raw_target(client: HTTPConnection, alias: str) -> bytes | None:
    route_path = get_route_path(client.scope)
    raw = client.scope.get("raw_path")
    if raw is None:
        raw = quote(route_path).encode("ascii")
    elif route_path != client.scope["path"]:
        root = quote(client.scope["root_path"]).encode("ascii")
        raw = raw.removeprefix(root)
    parts = raw.split(b"/", 3)
    if len(parts) != 4 or unquote_to_bytes(parts[2]) != alias.encode():
        return None
    path = b"/" + parts[3]
    query = client.scope["query_string"]
    return path + (b"?" + query if query else b"")


def _end_to_end(headers: list[tuple[bytes, bytes]]) -> list[tuple[bytes, bytes]]:
    # HTTPX preserves wire casing. Starlette's gzip and CORS middleware match
    # ASGI header names against lowercase bytes exactly, including on replacement.
    normalized = [(name.lower(), value) for name, value in headers]
    excluded = _HOP_HEADERS | {
        token.strip().lower()
        for name, value in normalized
        if name == b"connection"
        for token in value.split(b",")
    }
    return [(name, value) for name, value in normalized if name not in excluded]


def _upstream_headers(
    headers: list[tuple[bytes, bytes]], api_key: str | None
) -> list[tuple[bytes, bytes]]:
    result = _end_to_end(headers)
    if api_key is not None:
        result = [
            (name, value)
            for name, value in result
            if name not in {b"authorization", b"x-api-key"}
        ]
        result.append((b"authorization", f"Bearer {api_key}".encode("ascii")))
    return result


class _ProxyURL(httpx.URL):
    """Use the received origin-form target without HTTPX path normalization."""

    def __init__(self, base: httpx.URL, target: bytes) -> None:
        super().__init__(base)
        self._target = target

    @property
    def raw_path(self) -> bytes:
        return self._target


def _rewrite_location(value: bytes, prefix: bytes, origin: httpx.URL) -> bytes:
    if value.startswith(b"/") and not value.startswith(b"//"):
        return prefix + value

    scheme_prefix = b"http://"
    if not value.lower().startswith(scheme_prefix):
        return value
    try:
        destination = urlsplit(value.decode("latin-1"))
        port = destination.port if destination.port is not None else 80
        if destination.hostname != origin.host or port != (origin.port or 80):
            return value
    except ValueError:
        return value

    # Keep the upstream path escapes and delimiters when replacing the authority.
    suffix = value[len(scheme_prefix) + len(destination.netloc) :]
    return prefix + (suffix if suffix.startswith(b"/") else b"/" + suffix)


_PROXY_ABORTED = "wing.fleet.proxy_aborted"


class FleetStreamMiddleware:
    """Keep BaseHTTPMiddleware from completing a failed proxy stream."""

    def __init__(self, app: ASGIApp) -> None:
        self.app = app

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        if scope["type"] != "http" or not get_route_path(scope).startswith("/m/"):
            await self.app(scope, receive, send)
            return

        async def forward(message: Message) -> None:
            # BaseHTTPMiddleware sends an empty end frame before re-raising the
            # stream error. Let the error reach the server with the body still open.
            if (
                message["type"] == "http.response.body"
                and not message.get("more_body", False)
                and scope.get(_PROXY_ABORTED)
            ):
                return
            await send(message)

        await self.app(scope, receive, forward)


class _ProxyResponse(StreamingResponse):
    def __init__(
        self,
        upstream: httpx.Response,
        alias: str,
        target: FleetConnection,
        scope: Scope,
    ) -> None:
        async def body() -> AsyncIterator[bytes]:
            try:
                async for chunk in upstream.aiter_raw():
                    yield chunk
            except Exception as exc:
                # A failed read never completes the body. Only transport loss retires the tunnel.
                scope[_PROXY_ABORTED] = True
                if isinstance(exc, (httpx.NetworkError, httpx.RemoteProtocolError)):
                    target.lost.set()
                raise

        super().__init__(body(), status_code=upstream.status_code)
        prefix = f"/m/{alias}".encode("ascii")
        self.raw_headers = []
        for name, value in _end_to_end(upstream.headers.raw):
            if name == b"location":
                value = _rewrite_location(value, prefix, target.client.base_url)
            self.raw_headers.append((name, value))
        self._upstream = upstream

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        try:
            await super().__call__(scope, receive, send)
        finally:
            await self._upstream.aclose()


async def _send_until_disconnect(
    request: Request,
    client: httpx.AsyncClient,
    url: httpx.URL,
    headers: list[tuple[bytes, bytes]],
) -> httpx.Response | None:
    uploaded = asyncio.Event()

    async def body() -> AsyncIterator[bytes]:
        async for chunk in request.stream():
            yield chunk
        uploaded.set()

    async def wait_disconnected() -> None:
        # Once the upload ends, this task owns ASGI receive until response headers arrive.
        await uploaded.wait()
        while (await request.receive())["type"] != "http.disconnect":
            pass

    # Uvicorn's HTTP/1.1 server frames every request body with Content-Length or Transfer-Encoding.
    has_body = (
        "content-length" in request.headers or "transfer-encoding" in request.headers
    )
    if not has_body:
        uploaded.set()
    # The tunnel client supplies Host and the HTTP scheme for upstream redirects.
    upstream = httpx.Request(
        request.method,
        client.base_url,
        headers=[
            (name, value)
            for name, value in headers
            if name not in {b"host", b"x-forwarded-proto"}
        ],
        content=body() if has_body else None,
    )
    upstream.url = url
    headers_task = asyncio.create_task(client.send(upstream, stream=True))
    disconnect_task = asyncio.create_task(wait_disconnected())
    response = None
    try:
        done, _ = await asyncio.wait(
            {headers_task, disconnect_task}, return_when=asyncio.FIRST_COMPLETED
        )
        if disconnect_task in done:
            disconnect_task.result()
        else:
            response = headers_task.result()
        return response
    finally:
        headers_task.cancel()
        disconnect_task.cancel()
        result, _ = await asyncio.gather(
            headers_task, disconnect_task, return_exceptions=True
        )
        if isinstance(result, httpx.Response) and result is not response:
            await result.aclose()


class _HTTPProxy:
    """ASGI route so arbitrary HTTP methods use the same streaming path."""

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        response = await self._response(Request(scope, receive))
        await response(scope, receive, send)

    async def _response(self, request: Request) -> Response:
        supervisor, alias, target = _target(request)
        if isinstance(target, JSONResponse):
            return target
        raw = _raw_target(request, alias)
        if raw is None:
            return error_response(500, "Could not resolve the Fleet proxy path")
        headers = _upstream_headers(request.headers.raw, target.api_key)
        try:
            response = await _send_until_disconnect(
                request, target.client, _ProxyURL(target.client.base_url, raw), headers
            )
        except ClientDisconnect:
            return Response(status_code=499)
        except (httpx.NetworkError, httpx.RemoteProtocolError, httpx.TimeoutException):
            supervisor.lost(alias, target)
            return _offline(alias)
        except RuntimeError:
            if not target.client.is_closed:
                raise
            return _offline(alias)
        return (
            Response(status_code=499)
            if response is None
            else _ProxyResponse(response, alias, target, request.scope)
        )


async def _ws_to_remote(
    ws: WebSocket, upstream: ClientConnection
) -> tuple[int, str] | None:
    try:
        while True:
            message = await ws.receive()
            if message["type"] == "websocket.disconnect":
                return message.get("code", 1000), message.get("reason") or ""
            payload = message.get("bytes")
            await upstream.send(message["text"] if payload is None else payload)
    except ConnectionClosed:
        # The receiving pump delivers any buffered messages before relaying the close.
        return None


async def _ws_to_client(ws: WebSocket, upstream: ClientConnection) -> None:
    try:
        while True:
            message = await upstream.recv()
            if isinstance(message, bytes):
                await ws.send_bytes(message)
            else:
                await ws.send_text(message)
    except ConnectionClosed as exc:
        code, reason = (
            (exc.rcvd.code, exc.rcvd.reason)
            if exc.rcvd
            else (1011, "Upstream connection lost")
        )
        await ws.close(1000 if code == 1005 else code, reason)
    except WebSocketDisconnect:
        pass


async def _pump(ws: WebSocket, upstream: ClientConnection) -> None:
    await ws.accept(subprotocol=upstream.subprotocol)
    outgoing = asyncio.create_task(_ws_to_remote(ws, upstream))
    incoming = asyncio.create_task(_ws_to_client(ws, upstream))
    try:
        done, _ = await asyncio.wait(
            {outgoing, incoming}, return_when=asyncio.FIRST_COMPLETED
        )
        if outgoing in done:
            close = outgoing.result()
            if close is None:
                await incoming
            elif close[0] in {1005, 1006, 1015}:
                await upstream.close(1000)
            else:
                await upstream.close(*close)
        if incoming in done:
            incoming.result()
    finally:
        outgoing.cancel()
        incoming.cancel()
        await asyncio.gather(outgoing, incoming, return_exceptions=True)


@router.websocket("/m/{alias}/ws")
@router.websocket("/m/{alias}/ws/term")
async def proxy_ws(ws: WebSocket) -> None:
    server = ws.app.state.server
    if server.in_setup_mode:
        await ws.send_denial_response(error_response(503, error="setup_mode"))
        return
    auth = server.auth_config
    if auth.enabled:
        key = extract_key_from_ws(ws)
        role = auth.verify(key) if key is not None else None
        if role is None or role == ROLE_TOOL_RUNTIME:
            status = 401 if role is None else 403
            await ws.send_denial_response(error_response(status))
            return
    # 来源闸：与远端网关共用同一个判据函数，但读的是 **hub 自己** 的 `gateway.cors.origins`——经 hub 接入的浏览器
    # 的来源要在 hub 侧登记（HTTP 代理面同理）。远端网关转发时会拿它自己的清单再判一次；这一层挡的是「别为一个
    # 注定被拒的来源先开一条 SSH 隧道 + 一个上游握手」。
    if not origin_allowed(ws.headers, allowed_origins=server.cors_origins):
        log.warning(
            f"Rejected WS handshake on {ws.url.path}: "
            f"origin={ws.headers.get('origin')!r} host={ws.headers.get('host')!r}"
        )
        await ws.send_denial_response(error_response(403, "Origin forbidden"))
        return
    supervisor, alias, target = _target(ws)
    if isinstance(target, JSONResponse):
        await ws.send_denial_response(target)
        return
    raw = _raw_target(ws, alias)
    if raw is None:
        await ws.send_denial_response(
            error_response(500, "Could not resolve the Fleet proxy path")
        )
        return
    headers = [
        (name.decode("ascii"), value.decode("latin-1"))
        for name, value in _upstream_headers(ws.headers.raw, target.api_key)
        if name not in _WS_HANDSHAKE_HEADERS
    ]
    # Keep the hub Host and Origin paired for the remote terminal's origin check.
    # The TCP destination is fixed independently of the handshake authority.
    authority = ws.headers.get("host", LOOPBACK)
    try:
        upstream = await connect(
            f"ws://{authority}{raw.decode('ascii')}",
            host=LOOPBACK,
            port=target.port,
            proxy=None,
            additional_headers=headers,
            subprotocols=ws.scope.get("subprotocols") or None,
            user_agent_header=None,
            open_timeout=target.timeout,
            close_timeout=1,
            max_size=None,
        )
    except InvalidStatus as exc:
        await ws.send_denial_response(
            error_response(exc.response.status_code, error="fleet_upstream_rejected")
        )
        return
    except (InvalidURI, ValueError):
        await ws.send_denial_response(error_response(400, "Invalid WebSocket request"))
        return
    except (OSError, TimeoutError, InvalidHandshake):
        supervisor.lost(alias, target)
        await ws.send_denial_response(_offline(alias))
        return
    try:
        with suppress(WebSocketDisconnect):
            await _pump(ws, upstream)
    finally:
        await upstream.close()


def register_fleet_routes(app: FastAPI) -> None:
    app.include_router(router)
    app.router.routes.append(
        Route("/m/{alias}/{path:path}", _HTTPProxy(), include_in_schema=False)
    )
