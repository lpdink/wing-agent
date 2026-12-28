"""Drive Fleet's public ASGI routes with in-process upstream transports."""

import asyncio
from dataclasses import dataclass, field
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock

import httpx
import pytest
from fastapi import FastAPI
from starlette.testclient import TestClient, WebSocketDenialResponse
from starlette.websockets import WebSocketDisconnect
from websockets.exceptions import ConnectionClosed, InvalidStatus, InvalidURI
from websockets.frames import Close
from websockets.http11 import Response as HandshakeResponse
from websockets.datastructures import Headers

from wing.config import ApiKeyEntry, AuthConfig
from wing.gateway.auth import AuthMiddleware
from wing.gateway.fleet import routes
from wing.gateway.fleet.protocol import FleetHealth, FleetHost
from wing.gateway.fleet.supervisor import FleetConnection


@dataclass
class ProbeTunnel:
    port: int = 43123
    closed: asyncio.Event = field(default_factory=asyncio.Event)

    async def wait(self):
        await self.closed.wait()

    async def aclose(self):
        self.closed.set()


@pytest.fixture
def gateway():
    fleet = Mock()
    fleet.hosts.return_value = [
        FleetHost(
            alias="dev",
            hostname="dev.test",
            status="online",
            health=FleetHealth(version="remote", commit=None, uptime=2),
        )
    ]
    fleet.target.return_value = (True, None)
    server = SimpleNamespace(
        fleet=fleet,
        refresh_fleet=AsyncMock(),
        uptime=23,
        in_setup_mode=False,
        host="127.0.0.1",
        setup_problems=[],
        auth_config=AuthConfig(),
        cors_origins=[],
    )
    app = FastAPI()
    app.state.server = server
    app.add_middleware(AuthMiddleware)
    routes.register_fleet_routes(app)
    return app, server


def _hub_client(app, **kwargs):
    return httpx.AsyncClient(
        base_url="http://hub.test", transport=httpx.ASGITransport(app=app, **kwargs)
    )


def _attach(server, handler, *, key=None):
    tunnel = ProbeTunnel()
    connection = FleetConnection(
        tunnel,
        key,
        2,
        httpx.AsyncClient(
            base_url=f"http://127.0.0.1:{tunnel.port}",
            transport=httpx.MockTransport(handler),
        ),
    )
    server.fleet.target.return_value = (True, connection)
    return connection


@pytest.mark.asyncio
async def test_fleet_hosts_refresh_and_unavailable_routes(gateway):
    app, server = gateway
    server.auth_config = AuthConfig(enabled=True, keys=[ApiKeyEntry(key="hub-key")])
    async with _hub_client(app) as client:
        assert (await client.get("/api/fleet/hosts")).status_code == 401
        headers = {"Authorization": "Bearer hub-key"}
        before = await client.get("/api/fleet/hosts", headers=headers)
        after = await client.post("/api/fleet/refresh", headers=headers)
        assert before.status_code == after.status_code == 200
        assert before.json() == after.json()
        local, remote = before.json()["hosts"]
        assert (local["alias"], local["status"], local["health"]["uptime"]) == (
            "local",
            "online",
            23,
        )
        assert remote["alias"] == "dev"
        server.refresh_fleet.assert_awaited_once_with()

        assert (
            await client.get("/m/dev/api/health?api_key=hub-key")
        ).status_code == 401
        offline = await client.get("/m/dev/api/workspace/read?api_key=hub-key")
        assert (offline.status_code, offline.json()["error"]) == (
            502,
            "fleet_host_offline",
        )
        server.fleet.target.return_value = (False, None)
        unknown = await client.get("/m/missing/api/health", headers=headers)
        assert (unknown.status_code, unknown.json()["error"]) == (
            404,
            "fleet_unknown_host",
        )
        assert (
            await client.get("/m//api/workspace/read?api_key=hub-key")
        ).status_code == 401


class WireStream(httpx.AsyncByteStream):
    def __init__(self, *chunks, error=None):
        self.chunks = chunks
        self.error = error
        self.closed = False

    async def __aiter__(self):
        for chunk in self.chunks:
            yield chunk
        if self.error is not None:
            raise self.error

    async def aclose(self):
        self.closed = True


@pytest.mark.asyncio
async def test_http_proxy_preserves_streams_and_filters_each_hop(gateway):
    app, server = gateway
    wire = WireStream(b"first\x00", b"\xfflast")

    async def upstream(request):
        assert request.method == "REPORT"
        assert request.url.raw_path == b"/api/a%2fb?value=%2f&value=+"
        assert await request.aread() == b"\x00\xffupload"
        assert request.headers["range"] == "bytes=0-11"
        assert request.headers["x-client-id"] == "test-client"
        assert request.headers["authorization"] == "Bearer remote-key"
        assert request.headers["host"] == "127.0.0.1:43123"
        assert not {"x-api-key", "x-hop", "x-forwarded-proto"} & request.headers.keys()
        return httpx.Response(
            206,
            stream=wire,
            headers=[
                ("Connection", "X-Strip"),
                ("X-Strip", "hop"),
                ("Set-Cookie", "one=1"),
                ("Date", "Sun, 06 Nov 1994 08:49:37 GMT"),
                ("Server", "FleetOrigin/7.1"),
                ("Content-Range", "bytes 0-11/20"),
                ("sEt-CoOkIe", "two=2"),
            ],
        )

    target = _attach(server, upstream, key="remote-key")

    async def upload():
        yield b"\x00"
        yield b"\xffupload"

    async with target.client, _hub_client(app, root_path="/prefix") as client:
        response = await client.request(
            "REPORT",
            "/prefix/m/dev/api/a%2fb?value=%2f&value=+",
            content=upload(),
            headers={
                "Authorization": "Bearer hub-key",
                "X-API-Key": "ordinary-key",
                "X-Forwarded-Proto": "https",
                "Connection": "X-Hop",
                "X-Hop": "strip",
                "Range": "bytes=0-11",
                "X-Client-Id": "test-client",
            },
        )
    assert response.status_code == 206
    assert response.content == b"first\x00\xfflast"
    assert response.headers["content-range"] == "bytes 0-11/20"
    assert response.headers.get_list("set-cookie") == ["one=1", "two=2"]
    # ASGITransport sees the proxy's headers before the HTTP server adds defaults.
    assert response.headers.get_list("date") == ["Sun, 06 Nov 1994 08:49:37 GMT"]
    assert response.headers.get_list("server") == ["FleetOrigin/7.1"]
    assert all(name == name.lower() for name, _ in response.headers.raw)
    assert "x-strip" not in response.headers
    assert response.headers.raw == [
        (b"set-cookie", b"one=1"),
        (b"date", b"Sun, 06 Nov 1994 08:49:37 GMT"),
        (b"server", b"FleetOrigin/7.1"),
        (b"content-range", b"bytes 0-11/20"),
        (b"set-cookie", b"two=2"),
    ]
    assert wire.closed


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "location, expected",
    [
        ("/api/models?x=%2f", "/m/dev/api/models?x=%2f"),
        ("http://127.0.0.1:43123?x=%2F#detail", "/m/dev/?x=%2F#detail"),
        ("http://127.0.0.1:43123/api/models", "/m/dev/api/models"),
        ("http://127.0.0.1:43124/api/models", "http://127.0.0.1:43124/api/models"),
        ("https://outside.test/api/models", "https://outside.test/api/models"),
        ("//outside.test/api/models", "//outside.test/api/models"),
        ("../models", "../models"),
    ],
)
async def test_http_proxy_rewrites_only_upstream_redirects(gateway, location, expected):
    app, server = gateway
    target = _attach(
        server,
        lambda _: httpx.Response(
            307, headers={"Location": location}, stream=WireStream()
        ),
    )
    async with target.client, _hub_client(app) as client:
        response = await client.get("/m/dev/api/redirect")
    assert (response.status_code, response.headers["location"]) == (307, expected)
    assert (b"location", expected.encode()) in response.headers.raw


def test_location_with_invalid_authority_is_not_rewritten():
    invalid = b"http://127.0.0.1:invalid/"
    assert (
        routes._rewrite_location(
            invalid, b"/m/dev", httpx.URL("http://127.0.0.1:43123")
        )
        == invalid
    )


@pytest.mark.asyncio
async def test_http_proxy_handles_bad_raw_alias_and_scope_without_raw_path(gateway):
    app, server = gateway

    def upstream(request):
        assert request.url.raw_path == b"/api/%E9%9B%AA"
        return httpx.Response(204, stream=WireStream())

    async def missing_raw_path(scope, receive, send):
        scope.pop("raw_path", None)
        await app(scope, receive, send)

    target = _attach(server, upstream)
    async with (
        target.client,
        _hub_client(app) as client,
        _hub_client(missing_raw_path) as decoded,
    ):
        invalid = await client.get("/m/dev%2Fapi/models")
        assert (invalid.status_code, invalid.json()["error"]) == (
            500,
            "internal_error",
        )
        assert (await decoded.get("/m/dev/api/雪")).status_code == 204


@pytest.mark.asyncio
async def test_http_proxy_marks_failed_dial_and_handles_retired_client(gateway):
    app, server = gateway

    def unreachable(request):
        raise httpx.ConnectError("no listener", request=request)

    target = _attach(server, unreachable)
    async with _hub_client(app) as client:
        failed = await client.get("/m/dev/api/models")
        assert (failed.status_code, failed.json()["error"]) == (
            502,
            "fleet_host_offline",
        )
        server.fleet.lost.assert_called_once_with("dev", target)
        await target.client.aclose()
        retired = await client.get("/m/dev/api/models")
        assert (retired.status_code, retired.json()["error"]) == (
            502,
            "fleet_host_offline",
        )


@pytest.mark.asyncio
@pytest.mark.parametrize("after_headers", [True, False])
async def test_http_proxy_releases_failed_response_and_propagates_unexpected_errors(
    gateway, after_headers
):
    app, server = gateway
    wire = WireStream(b"first", error=httpx.ReadError("upstream stream lost"))

    def upstream(request):
        if not after_headers:
            raise RuntimeError("unexpected handler failure")
        return httpx.Response(200, stream=wire)

    target = _attach(server, upstream)
    async with target.client, _hub_client(app) as client:
        with pytest.raises(httpx.ReadError if after_headers else RuntimeError):
            await client.get("/m/dev/api/stream")
    assert target.lost.is_set() == after_headers
    assert wire.closed == after_headers


@pytest.mark.asyncio
@pytest.mark.parametrize("uploading", [True, False])
async def test_http_proxy_cancels_on_client_disconnect(gateway, uploading):
    app, server = gateway
    upstream_waiting = asyncio.Event()
    cancelled = asyncio.Event()

    async def upstream(request):
        upstream_waiting.set()
        try:
            await asyncio.Future()
        finally:
            cancelled.set()

    target = _attach(server, upstream)
    address = "/m/dev/api/stream"
    scope = {
        "type": "http",
        "method": "POST" if uploading else "GET",
        "scheme": "http",
        "path": address,
        "raw_path": address.encode(),
        "root_path": "",
        "query_string": b"",
        "headers": [(b"content-length", b"10")] if uploading else [],
        "client": ("127.0.0.1", 12345),
        "server": ("hub.test", 80),
    }
    events = asyncio.Queue()
    events.put_nowait(
        {
            "type": "http.request",
            "body": b"first" if uploading else b"",
            "more_body": uploading,
        }
    )
    if uploading:
        events.put_nowait({"type": "http.disconnect"})
    sent = []

    async def send(message):
        sent.append(message)

    # The route normally sits under auth; drive its ASGI receive directly here to
    # observe cancellation without middleware suppressing the response to a dead peer.
    scope.update(app=app, path_params={"alias": "dev", "path": "api/stream"})
    async with target.client, asyncio.timeout(2):
        operation = asyncio.create_task(routes._HTTPProxy()(scope, events.get, send))
        if not uploading:
            await upstream_waiting.wait()
            events.put_nowait({"type": "http.disconnect"})
        await operation
    assert sent[0]["status"] == 499
    assert cancelled.is_set() is (not uploading)
    server.fleet.lost.assert_not_called()


@dataclass
class WebSocketPeer:
    outbound: asyncio.Queue = field(default_factory=asyncio.Queue)
    received: list = field(default_factory=list)
    closes: list = field(default_factory=list)
    subprotocol: str = "probe"

    async def send(self, payload):
        self.received.append(payload)
        if payload == "remote-close":
            error = ConnectionClosed(Close(4103, "remote reason"), None)
            self.outbound.put_nowait(error)
            raise error
        if payload == "lost":
            self.outbound.put_nowait(ConnectionClosed(None, None))
        else:
            self.outbound.put_nowait(payload)

    async def recv(self):
        value = await self.outbound.get()
        if isinstance(value, Exception):
            raise value
        return value

    async def close(self, code=1000, reason=""):
        self.closes.append((code, reason))


@pytest.mark.parametrize(
    "closing, expected",
    [
        ("remote-close", (4103, "remote reason")),
        ("lost", (1011, "Upstream connection lost")),
        (1001, (1001, "client reason")),
        (1006, (1000, "")),
    ],
)
def test_websocket_relays_messages_and_close_metadata(
    gateway, monkeypatch, closing, expected
):
    app, server = gateway
    server.auth_config = AuthConfig(enabled=True, keys=[ApiKeyEntry(key="hub-key")])
    _attach(server, lambda _: httpx.Response(200), key="remote-key")
    peer = WebSocketPeer()
    peer.outbound.put_nowait("ready")
    upstream = AsyncMock(return_value=peer)
    monkeypatch.setattr(routes, "connect", upstream)
    with TestClient(app, base_url="http://hub.test") as client:
        with client.websocket_connect(
            "/m/dev/ws/term?api_key=hub-key&raw=%2f",
            subprotocols=["probe"],
            headers={
                "Host": "hub.test",
                "Origin": "http://hub.test",
                "X-Client-Id": "client",
            },
        ) as ws:
            assert ws.accepted_subprotocol == "probe"
            assert ws.receive_text() == "ready"
            ws.send_text("snow 雪")
            assert ws.receive_text() == "snow 雪"
            ws.send_bytes(b"\x00\xff")
            assert ws.receive_bytes() == b"\x00\xff"
            if isinstance(closing, str):
                ws.send_text(closing)
                with pytest.raises(WebSocketDisconnect) as disconnected:
                    ws.receive_text()
                assert (disconnected.value.code, disconnected.value.reason) == expected
            else:
                ws.close(closing, "client reason")
    assert peer.received[:2] == ["snow 雪", b"\x00\xff"]
    if isinstance(closing, int):
        assert peer.closes[0] == expected
    assert peer.closes[-1] == (1000, "")
    upstream.assert_awaited_once()
    assert upstream.await_args is not None
    assert upstream.await_args.args == (
        "ws://hub.test/ws/term?api_key=hub-key&raw=%2f",
    )
    params = upstream.await_args.kwargs
    assert (params["host"], params["port"], params["proxy"]) == (
        "127.0.0.1",
        43123,
        None,
    )
    forwarded = dict(params["additional_headers"])
    assert forwarded["authorization"] == "Bearer remote-key"
    assert forwarded["origin"] == "http://hub.test"
    assert forwarded["x-client-id"] == "client"
    assert (
        not {"host", "connection", "upgrade", "sec-websocket-protocol"}
        & forwarded.keys()
    )


@pytest.mark.parametrize(
    "error, status, code, lost",
    [
        (
            InvalidStatus(HandshakeResponse(403, "Forbidden", Headers())),
            403,
            "fleet_upstream_rejected",
            False,
        ),
        (InvalidURI("ws:bad", "invalid authority"), 400, "bad_request", False),
        (OSError("dial failed"), 502, "fleet_host_offline", True),
    ],
)
def test_websocket_denial_preserves_upstream_failure_class(
    gateway, monkeypatch, error, status, code, lost
):
    app, server = gateway
    target = _attach(server, lambda _: httpx.Response(200))
    upstream = AsyncMock(side_effect=error)
    monkeypatch.setattr(routes, "connect", upstream)
    with TestClient(app) as client, pytest.raises(WebSocketDenialResponse) as denied:
        with client.websocket_connect("/m/dev/ws"):
            pytest.fail("unexpected websocket upgrade")
    assert (denied.value.status_code, denied.value.json()["error"]) == (status, code)
    if lost:
        server.fleet.lost.assert_called_once_with("dev", target)
    else:
        server.fleet.lost.assert_not_called()


def test_websocket_applies_setup_auth_and_target_guards_before_dial(
    gateway, monkeypatch
):
    app, server = gateway
    server.auth_config = AuthConfig(
        enabled=True,
        keys=[ApiKeyEntry(key="tool", role="tool_runtime"), ApiKeyEntry(key="admin")],
    )
    upstream = AsyncMock()
    monkeypatch.setattr(routes, "connect", upstream)
    with TestClient(app) as client:
        for path, setup, found, status in [
            ("/m/dev/ws", True, False, 503),
            ("/m/dev/ws", False, False, 401),
            ("/m/dev/ws?api_key=tool", False, False, 403),
            ("/m/missing/ws?api_key=admin", False, False, 404),
            ("/m/dev/ws?api_key=admin", False, True, 502),
        ]:
            server.in_setup_mode = setup
            server.fleet.target.return_value = (found, None)
            with pytest.raises(WebSocketDenialResponse) as denied:
                with client.websocket_connect(path):
                    pytest.fail("unexpected websocket upgrade")
            assert denied.value.status_code == status
        _attach(server, lambda _: httpx.Response(200))
        with pytest.raises(WebSocketDenialResponse) as denied:
            with client.websocket_connect("/m/dev%2Fws?api_key=admin"):
                pytest.fail("unexpected websocket upgrade")
        assert denied.value.status_code == 500
        assert denied.value.json()["error"] == "internal_error"
    upstream.assert_not_awaited()


def test_websocket_allows_an_origin_configured_on_the_hub(gateway, monkeypatch):
    """hub 侧也认**自己**的 ``gateway.cors.origins``（rule 2，远端那份清单另算）。"""
    app, server = gateway
    server.cors_origins = ["https://ui.example.com"]
    _attach(server, lambda _: httpx.Response(200))
    peer = WebSocketPeer()
    peer.outbound.put_nowait("ready")
    upstream = AsyncMock(return_value=peer)
    monkeypatch.setattr(routes, "connect", upstream)
    with TestClient(app) as client:
        with client.websocket_connect(
            "/m/dev/ws", headers={"Origin": "https://ui.example.com"}
        ) as ws:
            assert ws.receive_text() == "ready"
            ws.close(1000)
    upstream.assert_awaited_once()


def test_websocket_rejects_a_foreign_origin_before_dial(gateway, monkeypatch):
    """外部来源在 hub 这一层就拒——不为注定被拒的来源先开隧道 / 拨上游。"""
    app, server = gateway
    upstream = AsyncMock()
    monkeypatch.setattr(routes, "connect", upstream)
    _attach(server, lambda _: httpx.Response(200))
    with TestClient(app) as client, pytest.raises(WebSocketDenialResponse) as denied:
        with client.websocket_connect(
            "/m/dev/ws", headers={"Origin": "https://evil.example.com"}
        ):
            pytest.fail("unexpected websocket upgrade")
    assert denied.value.status_code == 403
    assert denied.value.json()["detail"] == "Origin forbidden"
    upstream.assert_not_awaited()


@pytest.mark.asyncio
async def test_http_proxy_closes_response_when_headers_race_client_disconnect(gateway):
    _, server = gateway
    wire = WireStream(b"unread response")
    target = _attach(server, lambda _: httpx.Response(200, stream=wire))

    async def disconnect():
        return {"type": "http.disconnect"}

    request = routes.Request(
        {"type": "http", "method": "GET", "headers": []}, disconnect
    )
    async with target.client:
        response = await routes._send_until_disconnect(
            request, target.client, target.client.base_url, []
        )
    assert response is None
    assert wire.closed


@pytest.mark.asyncio
async def test_websocket_output_peer_disconnect_ends_relay():
    async def receive():
        return {"type": "websocket.connect"}

    sent = []

    async def send(message):
        sent.append(message["type"])
        if message["type"] == "websocket.send":
            raise OSError("client connection closed")

    browser = routes.WebSocket({"type": "websocket"}, receive, send)
    await browser.accept()
    upstream = Mock(
        spec=routes.ClientConnection, recv=AsyncMock(return_value=b"first frame")
    )
    async with asyncio.timeout(1):
        await routes._ws_to_client(browser, upstream)
    upstream.recv.assert_awaited_once()
    assert sent == ["websocket.accept", "websocket.send"]
