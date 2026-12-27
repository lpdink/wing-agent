"""A single manual refresh recovers a Fleet target after proxy transport loss."""

import asyncio
from pathlib import Path

import httpx
import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer
from test_gateway_fleet import _Hub, _masters, install_fake_ssh


@pytest.mark.asyncio
async def test_fleet_refresh_after_proxy_loss(tmp_path: Path) -> None:
    probes = 0

    async def health(request: web.Request) -> web.Response:
        nonlocal probes
        probes += 1
        return web.json_response(
            {
                "service": "wing-gateway",
                "status": "ok",
                "version": f"probe-{probes}",
                "commit": None,
                "uptime": 1,
            }
        )

    async def disconnect(request: web.Request) -> web.Response:
        assert request.transport is not None
        request.transport.abort()
        return web.Response()

    app = web.Application()
    app.add_routes([web.get("/api/health", health), web.get("/drop", disconnect)])
    overrides, log = install_fake_ssh(tmp_path / "fake")
    async with TestServer(app, host="127.0.0.1") as remote:
        assert remote.port is not None
        async with (
            _Hub(tmp_path / "hub", remote.port, overrides) as hub,
            httpx.AsyncClient(
                base_url=hub.gateway_url,
                headers={"Authorization": "Bearer probe-hub-key"},
                trust_env=False,
            ) as client,
        ):
            initial = await client.post("/api/fleet/refresh")
            initial.raise_for_status()
            assert initial.json()["hosts"][-1]["status"] == "online"
            before = probes
            lost = await client.get("/m/dev/drop")
            assert (
                lost.status_code == 502 and lost.json()["error"] == "fleet_host_offline"
            )

            refreshed = await client.post("/api/fleet/refresh")
            refreshed.raise_for_status()
            dev = refreshed.json()["hosts"][-1]
            assert dev["error"] is None, dev
            # Python can publish the new health after returning the refresh response.
            async with asyncio.timeout(5):
                while dev["status"] != "online":
                    await asyncio.sleep(0.01)
                    dev = (await client.get("/api/fleet/hosts")).json()["hosts"][-1]
            assert probes > before and dev["health"]["version"] == f"probe-{probes}"
            assert len(_masters(log)) == 2
            proxied = await client.get(
                "/m/dev/api/health", headers={"Accept-Encoding": "identity"}
            )
            proxied.raise_for_status()
            assert proxied.json()["service"] == "wing-gateway"
