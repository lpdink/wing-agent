"""Observe ASGI framing outside the gateway's complete middleware stack."""

from types import SimpleNamespace
from typing import cast
from unittest.mock import Mock

import httpx
import pytest
from starlette.requests import ClientDisconnect
from starlette.types import Scope

from wing.config import AuthConfig
from wing.gateway.app import create_app
from wing.gateway.fleet import routes
from wing.gateway.fleet.supervisor import FleetConnection
from wing.gateway.server import GatewayServer
from wing.gateway.terminal.service import TerminalService


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "failure, lost",
    [
        (httpx.RemoteProtocolError, True),
        (httpx.ReadError, True),
        (httpx.ReadTimeout, False),
        (RuntimeError, False),
        (None, False),
    ],
)
async def test_fleet_finishes_only_complete_responses(failure, lost):
    error = failure("truncated") if failure else None

    async def stream():
        yield b"part"
        if error:
            raise error

    upstream = httpx.Response(200, content=stream())

    server = SimpleNamespace(
        fleet=Mock(),
        host="127.0.0.1",
        cors_origins=[],
        in_setup_mode=False,
        auth_config=AuthConfig(),
    )
    app = create_app(cast(GatewayServer, server), TerminalService())
    frames = []

    async def observe(scope, receive, send):
        async def record(message):
            if message["type"] == "http.response.body":
                frames.append(
                    (message.get("body", b""), message.get("more_body", False))
                )
            await send(message)

        await app(scope, receive, record)

    async with (
        httpx.AsyncClient(
            base_url="http://remote", transport=httpx.MockTransport(lambda _: upstream)
        ) as remote,
        httpx.AsyncClient(
            base_url="http://hub",
            transport=httpx.ASGITransport(app=observe),
            headers={"Accept-Encoding": "identity"},
        ) as client,
    ):
        target = FleetConnection(Mock(), None, 2, remote)
        server.fleet.target.return_value = (True, target)
        if failure:
            with pytest.raises(failure, match="truncated") as exc:
                await client.get("/m/dev/download")
            assert exc.value is error
            assert frames == [(b"part", True)]
        else:
            response = await client.get("/m/dev/download")
            assert response.content == b"part"
            assert frames == [(b"part", True), (b"", False)]
        assert target.lost.is_set() is lost
        assert upstream.is_closed


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "failure, expected",
    [(BrokenPipeError, ClientDisconnect), (httpx.ReadError, httpx.ReadError)],
)
async def test_fleet_send_failure_does_not_mark_upstream_lost(failure, expected):
    # Drive send directly so the outer middleware cannot buffer the downstream failure.
    scope: Scope = {"type": "http", "asgi": {"spec_version": "2.4"}}
    upstream = httpx.Response(200, stream=httpx.ByteStream(b"part"))

    async def send(message):
        if message["type"] == "http.response.body":
            assert message["body"] == b"part"
            raise failure("downstream")

    async with httpx.AsyncClient(base_url="http://remote") as remote:
        target = FleetConnection(Mock(), None, 2, remote)
        response = routes._ProxyResponse(upstream, "dev", target, scope)
        with pytest.raises(expected):
            await response(scope, Mock(), send)
        assert routes._PROXY_ABORTED not in scope
        assert not target.lost.is_set()
        assert upstream.is_closed
