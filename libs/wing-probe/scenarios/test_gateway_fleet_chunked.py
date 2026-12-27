"""A Fleet download must distinguish a truncated chunked body from a complete one."""

from pathlib import Path

import httpx
import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer
from test_gateway_fleet import _Hub, _masters, install_fake_ssh

from wing_probe import ProbeEnv


@pytest.mark.asyncio
async def test_fleet_chunked_download_interrupted(tmp_path: Path) -> None:
    overrides, log = install_fake_ssh(tmp_path / "fake")
    # Use the remote gateway's real health payload so discovery stays independent of the hub.
    async with (
        ProbeEnv(tmp_path / "remote") as remote,
        httpx.AsyncClient(trust_env=False) as direct,
    ):
        health = (
            await direct.get(remote.gateway_url + "/api/health")
        ).raise_for_status()

    async def report(request: web.Request) -> web.Response:
        return web.json_response(health.json())

    async def download(request: web.Request) -> web.StreamResponse:
        response = web.StreamResponse()
        response.enable_chunked_encoding()
        await response.prepare(request)
        await response.write(b"part")
        if request.path == "/broken":
            # Close before aiohttp writes the terminating zero-sized chunk.
            assert request.transport is not None
            request.transport.close()
        return response

    app = web.Application()
    app.add_routes(
        [
            web.get("/api/health", report),
            web.get("/complete", download),
            web.get("/broken", download),
        ]
    )
    async with TestServer(app, host="127.0.0.1") as upstream:
        assert upstream.port is not None
        async with (
            _Hub(tmp_path / "hub", upstream.port, overrides) as hub,
            httpx.AsyncClient(
                base_url=hub.gateway_url,
                headers={
                    "Authorization": "Bearer probe-hub-key",
                    "Accept-Encoding": "identity",
                },
                trust_env=False,
            ) as client,
        ):
            _, dev = (await client.post("/api/fleet/refresh")).json()["hosts"]
            assert (dev["alias"], dev["status"]) == ("dev", "online")
            assert [master["alias"] for master in _masters(log)] == ["dev"]
            complete = await client.get("/m/dev/complete")
            assert complete.status_code == 200 and complete.content == b"part"
            assert complete.headers["transfer-encoding"] == "chunked"

            async with client.stream("GET", "/m/dev/broken") as broken:
                assert broken.status_code == 200
                assert broken.headers["transfer-encoding"] == "chunked"
                assert "content-length" not in broken.headers
                received = bytearray()
                with pytest.raises(
                    httpx.RemoteProtocolError, match="incomplete chunked read"
                ):
                    async for data in broken.aiter_raw():
                        received.extend(data)
                assert received == b"part"
