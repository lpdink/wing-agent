"""Exercise Fleet response middleware with HTTP/1.1 title-case upstream headers."""

import gzip
from pathlib import Path

import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer as LoopbackServer
from test_fleet_gateway import FleetHubEnv
from test_http_gzip import _wait_for_fleet_host, raw_get

from wing_probe import ProbeEnv


@pytest.mark.asyncio
async def test_fleet_proxy_response_headers(tmp_path: Path) -> None:
    async with ProbeEnv(tmp_path / "remote") as remote:
        health = await raw_get(remote.gateway_url, "/api/health")
        assert health.status == 200

    data = b"Fleet response\n" * 200
    packed = gzip.compress(data)
    origin = "http://localhost:8100"

    async def report(_request: web.Request) -> web.Response:
        return web.Response(body=health.body, content_type="application/json")

    async def download(request: web.Request) -> web.Response:
        if request.path == "/packed":
            return web.Response(body=packed, headers={"Content-Encoding": "gzip"})
        response = web.Response(body=data)
        if request.headers.get("Origin") == origin:
            response.headers["Access-Control-Allow-Origin"] = origin
            response.headers["Access-Control-Expose-Headers"] = "Content-Range"
        return response

    app = web.Application()
    app.add_routes(
        [
            web.get("/api/health", report),
            web.get("/plain", download),
            web.get("/packed", download),
        ]
    )
    async with (
        LoopbackServer(app, host="127.0.0.1") as upstream,
        FleetHubEnv(
            tmp_path / "hub",
            ssh_config="Host working\n HostName dev.test\n",
            fleet={"remote_port": upstream.port},
        ) as hub,
    ):
        await _wait_for_fleet_host(hub)
        path = "/m/working/plain"
        plain = await raw_get(
            hub.gateway_url, path, accept_encoding="identity", extra={"Origin": origin}
        )
        assert plain.status == 200 and plain.body == data
        assert plain.values("content-length") == [str(len(data))]
        assert plain.values("access-control-allow-origin") == [origin]
        [exposed] = plain.values("access-control-expose-headers")
        assert "ETag" in exposed

        compressed = await raw_get(hub.gateway_url, path, accept_encoding="gzip")
        assert compressed.status == 200
        assert compressed.values("content-encoding") == ["gzip"]
        assert compressed.header("content-length") is None
        assert gzip.decompress(compressed.body) == data

        forwarded = await raw_get(
            hub.gateway_url, "/m/working/packed", accept_encoding="gzip"
        )
        assert forwarded.status == 200
        assert forwarded.values("content-encoding") == ["gzip"]
        assert forwarded.body == packed
