"""Fleet forwarding failures, browser access and remote Gateway recovery."""

import asyncio
import json
from collections.abc import AsyncGenerator
from contextlib import asynccontextmanager
from pathlib import Path

import httpx
import pytest
import yaml
from aiohttp import web
from aiohttp.test_utils import TestServer as LoopbackServer
from test_fleet_gateway import FleetHubEnv
from test_gateway_fleet import (
    _auth,
    _Hub,
    _masters,
    _ProxiedRemote,
    _running,
    _until_offline,
    install_fake_ssh,
)
from websockets.asyncio.client import connect
from websockets.exceptions import InvalidStatus
from websockets.typing import Origin, Subprotocol

from wing_probe import ProbeEnv, Script, Turn
from wing_probe.driver.session import Driver

_ORIGIN = Origin("https://ui.example.test")


class _BrowserRemote(ProbeEnv):
    def _render_config(self, port: int) -> str:
        document = yaml.safe_load(super()._render_config(port))
        document["gateway"]["cors"] = {"origins": [str(_ORIGIN)]}
        return yaml.safe_dump(document, sort_keys=False)


class _FilteredHub(_Hub):
    def _render_config(self, port: int) -> str:
        document = yaml.safe_load(super()._render_config(port))
        document["fleet"].update(include=["d[!o]v*"], exclude=["dev[-.]*"])
        return yaml.safe_dump(document, sort_keys=False)


@asynccontextmanager
async def _through_hub(
    hub: ProbeEnv, remote: ProbeEnv, *, key: str | None = None
) -> AsyncGenerator[Driver]:
    driver = await Driver.connect(_ProxiedRemote(hub, remote), api_key=key)
    try:
        yield driver
    finally:
        await driver.close()


async def _browser_access(client: httpx.AsyncClient, ws_url: str) -> None:
    path = "/m/dev/api/models"
    request = client.build_request(
        "OPTIONS",
        path,
        headers={
            "Origin": _ORIGIN,
            "Access-Control-Request-Method": "GET",
            "Access-Control-Request-Headers": "Authorization, X-Client-Id",
        },
    )
    del request.headers["Authorization"]
    preflight = await client.send(request)
    assert preflight.status_code == 200
    assert preflight.headers.get_list("access-control-allow-origin") == [_ORIGIN]
    allowed = preflight.headers.get_list(
        "access-control-allow-headers", split_commas=True
    )
    assert {"authorization", "x-client-id"} <= {name.lower() for name in allowed}
    assert "GET" in preflight.headers.get_list(
        "access-control-allow-methods", split_commas=True
    )
    response = await client.get(path, headers={"Origin": _ORIGIN})
    assert response.status_code == 200, response.text
    assert response.headers.get_list("access-control-allow-origin") == [_ORIGIN]
    [exposed] = response.headers.get_list("access-control-expose-headers")
    assert "Content-Range" in exposed
    async with connect(ws_url, origin=_ORIGIN, proxy=None) as ws:
        assert json.loads(await ws.recv())["type"] == "connected"


@pytest.mark.asyncio
async def test_fleet_recovers_from_busy_forward_and_remote_restart(
    tmp_path: Path,
) -> None:
    overrides, log = install_fake_ssh(tmp_path / "fake")
    fault = tmp_path / "ssh"
    denied, busy = fault.with_suffix(".denied"), fault.with_suffix(".busy")
    denied.touch()
    overrides.update(PROBE_FAKE_SSH_FAULT=str(fault), LOGNAME=r"domain\Build")
    async with _BrowserRemote(
        tmp_path / "remote", auth=_auth("probe-remote-key")
    ) as remote:
        assert remote.port is not None
        hub = _FilteredHub(tmp_path / "hub", remote.port, overrides)
        hub.ssh_config.write_text('Include "${HOME}/.ssh/parts/*" # team machines\n')
        hub.machine.write_text(
            "Include config\nHost dev dev-old prod\n  Tag workers\n"
            "Match final\n  HostName deferred.example\n"
            r'Match host dev* tagged workers user override localuser "domain\Build"'
            "\n  HostName %h.example\n"
            "Match all\n  HostName fallback.example\n"
        )
        async with (
            hub,
            httpx.AsyncClient(
                base_url=hub.gateway_url,
                headers={"Authorization": "Bearer probe-hub-key"},
                trust_env=False,
            ) as client,
        ):
            dev = await _until_offline(client)
            assert (dev["alias"], dev["hostname"], dev["status"]) == (
                "dev",
                "dev.example",
                "offline",
            )
            assert dev["error"] == "Access denied for this host"
            busy.touch()
            denied.unlink()
            _, dev = (await client.post("/api/fleet/refresh")).json()["hosts"]
            assert dev["status"] == "offline" and dev["health"] is None
            assert "bind" in dev["error"]
            failed = _masters(log)[-1]
            assert (
                not _running(failed["pid"])
                and not Path(failed["control"]).parent.exists()
            )
            busy.unlink()
            _, dev = (await client.post("/api/fleet/refresh")).json()["hosts"]
            assert dev["status"] == "online" and dev["error"] is None
            connected = _masters(log)[-1]
            ws_url = (
                hub.gateway_url.replace("http:", "ws:")
                + "/m/dev/ws?api_key=probe-hub-key"
            )
            await _browser_access(client, ws_url)
            remote.register(
                "probe/default",
                Script(Turn.of(text="before restart"), Turn.of(text="after restart")),
            )
            async with _through_hub(hub, remote, key="probe-hub-key") as driver:
                session = await driver.session(workspace=remote.root)
                await session.chat("first request")
                sid = session.session_id

            previous_port = remote.port
            await remote.kill_gateway()
            with pytest.raises(InvalidStatus) as denied:
                async with connect(ws_url, origin=_ORIGIN, proxy=None):
                    pytest.fail("upgraded with no remote Gateway")
            assert denied.value.response.status_code == 502
            assert (
                json.loads(denied.value.response.body)["error"] == "fleet_host_offline"
            )
            assert fault.with_suffix(".refused").read_text() == str(previous_port)
            await _until_offline(client)
            await remote.restart_gateway()
            document = yaml.safe_load(hub.config_path.read_text())
            document["fleet"]["hosts"]["dev"].update(
                port=remote.port, hostname="moved.example"
            )
            hub.config_path.write_text(yaml.safe_dump(document, sort_keys=False))
            assert (await client.post("/api/system/reload")).json()["ok"]
            _, moved = (await client.post("/api/fleet/refresh")).json()["hosts"]
            assert (moved["hostname"], moved["status"], moved["error"]) == (
                "moved.example",
                "online",
                None,
            )
            assert (
                not _running(connected["pid"])
                and not Path(connected["control"]).parent.exists()
            )
            assert "HostName=moved.example" in _masters(log)[-1]["args"]
            async with _through_hub(hub, remote, key="probe-hub-key") as driver:
                resumed = await driver.resume(sid)
                await resumed.chat("second request")
                detail = await driver.http.get_session(sid)
                assert [
                    m["content"] for m in detail["messages"] if m["role"] == "user"
                ] == ["first request", "second request"]
            assert len(remote.provider.requests.all()) == 2
            assert not hub.provider.requests.all()
        for master in _masters(log):
            assert master["alias"] == "dev"
            assert (
                not _running(master["pid"])
                and not Path(master["control"]).parent.exists()
            )


@pytest.mark.asyncio
async def test_fleet_truncated_download_only_retires_its_own_tunnel(
    tmp_path: Path,
) -> None:
    async with (
        ProbeEnv(tmp_path / "remote") as remote,
        httpx.AsyncClient(trust_env=False) as direct,
    ):
        health = (await direct.get(remote.gateway_url + "/api/health")).json()
        broken = False

        async def report(_request: web.Request) -> web.Response:
            if broken:
                return web.Response(status=503)
            return web.json_response(health)

        async def download(request: web.Request) -> web.StreamResponse:
            if not broken:
                return web.Response(body=b"complete")
            response = web.StreamResponse()
            response.headers["Content-Length"] = str(len(b"complete"))
            await response.prepare(request)
            await response.write(b"part")
            assert request.transport is not None
            request.transport.close()
            return response

        async def events(request: web.Request) -> web.WebSocketResponse:
            ws = web.WebSocketResponse(protocols=("events.v2",))
            await ws.prepare(request)
            await ws.send_str("ready")
            assert request.transport is not None
            request.transport.close()
            return ws

        app = web.Application()
        app.add_routes(
            [
                web.get("/api/health", report),
                web.get("/download", download),
                web.get("/ws", events),
            ]
        )
        async with (
            LoopbackServer(app, host="127.0.0.1") as faulty,
            FleetHubEnv(
                tmp_path / "hub",
                ssh_config="Host dev unstable\n  HostName %h.example\n",
                fleet={
                    "remote_port": remote.port,
                    "hosts": {"unstable": {"port": faulty.port}},
                    "probe_interval_seconds": 300,
                },
            ) as hub,
            httpx.AsyncClient(
                base_url=hub.gateway_url,
                trust_env=False,
                headers={"Accept-Encoding": "identity"},
            ) as client,
        ):
            hosts = (await client.post("/api/fleet/refresh")).json()["hosts"]
            assert [(host["alias"], host["status"]) for host in hosts] == [
                ("local", "online"),
                ("dev", "online"),
                ("unstable", "online"),
            ]
            url = hub.gateway_url.replace("http:", "ws:")
            remote.register("probe/default", Script(Turn.of(text="still connected")))
            async with _through_hub(hub, remote) as driver:
                stable = await driver.session(workspace=remote.root)
                async with connect(
                    url + "/m/unstable/ws",
                    subprotocols=[Subprotocol("events.v1"), Subprotocol("events.v2")],
                    proxy=None,
                ) as ws:
                    assert ws.subprotocol == "events.v2"
                    assert await ws.recv() == "ready"
                    async with asyncio.timeout(5):
                        await ws.wait_closed()
                    assert (ws.close_code, ws.close_reason) == (
                        1011,
                        "Upstream connection lost",
                    )
                # Keep retries unhealthy until the offline snapshot has been observed.
                broken = True
                path = "/m/unstable/download"
                async with client.stream("GET", path) as response:
                    assert response.status_code == 200
                    assert response.headers["Content-Length"] == str(len(b"complete"))
                    body = bytearray()
                    with pytest.raises(httpx.RemoteProtocolError):
                        async for chunk in response.aiter_raw():
                            body.extend(chunk)
                    assert body == b"part"
                assert (await _until_offline(client))["alias"] == "unstable"
                broken = False
                async with asyncio.timeout(10):
                    while True:
                        _, peer, recovered = (
                            await client.get("/api/fleet/hosts")
                        ).json()["hosts"]
                        assert peer["status"] == "online"
                        if recovered["status"] == "online":
                            assert recovered["error"] is None
                            break
                        await asyncio.sleep(0.05)
                assert (await client.get(path)).content == b"complete"
                turn = await stable.chat("still there?")
                assert turn.data["result"] == "still connected"
