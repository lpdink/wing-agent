"""Observe ASGI framing outside the gateway's complete middleware stack."""

from unittest.mock import Mock

import httpx
import pytest

from wing.config import AuthConfig
from wing.gateway.app import create_app
from wing.gateway.fleet.supervisor import FleetConnection
from wing.gateway.terminal.service import TerminalService


@pytest.mark.asyncio
@pytest.mark.parametrize("failure", [httpx.RemoteProtocolError, httpx.ReadError, None])
async def test_fleet_finishes_only_complete_responses(failure):
    async def stream():
        yield b"part"
        if failure:
            raise failure("truncated")

    def upstream(request):
        return httpx.Response(200, content=stream())

    server = Mock(
        host="127.0.0.1", cors_origins=[], in_setup_mode=False, auth_config=AuthConfig()
    )
    app = create_app(server, TerminalService())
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
            base_url="http://remote", transport=httpx.MockTransport(upstream)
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
            with pytest.raises(failure, match="truncated"):
                await client.get("/m/dev/download")
            assert target.lost.is_set()
            assert frames == [(b"part", True)]
        else:
            response = await client.get("/m/dev/download")
            assert response.content == b"part"
            assert not target.lost.is_set()
            assert frames == [(b"part", True), (b"", False)]
