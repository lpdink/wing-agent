"""Exercise a real Fleet hub over fake SSH against an instrumented upstream."""

import asyncio
import base64
import json
import time
from collections.abc import AsyncIterator
from copy import deepcopy
from pathlib import Path
from typing import Any
from urllib.parse import urlencode

import httpx
import pytest
import yaml
from aiohttp import WSMsgType, web
from aiohttp.test_utils import TestServer as LoopbackServer
from test_gateway_fleet import install_fake_ssh
from websockets.asyncio.client import connect
from websockets.exceptions import InvalidStatus
from websockets.typing import Origin

from wing_probe import Probe, ProbeEnv, Script, Turn
from wing_probe.driver.session import Driver

_HUB_HEADERS = {"Authorization": "Bearer fleet-hub-key"}
_HUB_AUTH = {
    "enabled": True,
    "keys": [{"key": "fleet-hub-key"}, {"key": "tool-only", "role": "tool_runtime"}],
}
_REMOTE_AUTH = {"enabled": True, "keys": [{"key": "fleet-remote-key"}]}


class _FleetConfigEnv(ProbeEnv):
    def __init__(self, root: Path, *, fleet: dict[str, Any], **kwargs: Any) -> None:
        super().__init__(root, **kwargs)
        self.fleet = fleet

    def _render_config(self, port: int) -> str:
        document = yaml.safe_load(super()._render_config(port))
        document["fleet"] = self.fleet
        return yaml.safe_dump(document, sort_keys=False)


class FleetHubEnv(_FleetConfigEnv):
    """Use the selected gateway with an isolated SSH config and fake SSH."""

    def __init__(
        self,
        root: Path,
        *,
        ssh_config: str,
        fleet: dict[str, Any],
        auth: dict[str, Any] | None = None,
    ) -> None:
        overrides, _ = install_fake_ssh(root / "fake-ssh")
        super().__init__(root, fleet=fleet, auth=auth, env_overrides=overrides)
        path = self.user_home / ".ssh" / "config"
        path.parent.mkdir(parents=True)
        path.write_text(ssh_config)

    async def stop(self) -> None:
        await self.shutdown()


class _Hub(FleetHubEnv):
    def __init__(self, root: Path, remote_port: int, offline_port: int) -> None:
        super().__init__(
            root,
            auth=_HUB_AUTH,
            ssh_config=(
                "Host working\n HostName dev.test\n"
                "Host dead\n HostName dead.test\n"
                "Host user-only\n User ignored\n"
                "Match originalhost working\n User builder\n"
            ),
            fleet={
                "enabled": True,
                "remote_port": remote_port,
                "connect_timeout_seconds": 2,
                "probe_interval_seconds": 300,
                "hosts": {
                    "working": {"api_key": "fleet-remote-key"},
                    "dead": {"port": offline_port},
                    "spare.one": {
                        "api_key": "spare-remote-key",
                        "future_field": {"keep": True},
                    },
                },
            },
        )


class _ProxiedRemote:
    def __init__(self, hub: ProbeEnv, remote: ProbeEnv) -> None:
        self.gateway_url = hub.gateway_url + "/m/working"
        self.started_at = remote.started_at
        self.artifacts_path = remote.artifacts_path
        self._remote = remote

    def session_dir(self, session_id: str) -> Path:
        return self._remote.session_dir(session_id)


class _RelayPeer:
    """Expose arbitrary HTTP and WS exchanges that production endpoints cannot emit."""

    def __init__(self, health: dict) -> None:
        self.health = health
        self.checks: list[asyncio.Transport] = []
        self.requests: set[asyncio.Transport] = set()
        self.received = asyncio.Future[bytes]()
        self.release = asyncio.Event()
        self.waiting = asyncio.Event()
        self.disconnected = asyncio.Event()
        self.closed = asyncio.Future[tuple[int, str]]()
        self.app = web.Application()
        self.app.router.add_get("/api/health", self.check)
        self.app.router.add_route("*", "/probe/inspect/{rest:.*}", self.inspect)
        self.app.router.add_post("/probe/stream", self.stream)
        self.app.router.add_get("/probe/wait-headers", self.wait_headers)
        self.app.router.add_get("/probe/redirect", self.redirect)
        self.app.router.add_get("/ws", self.echo)
        self.app.router.add_get("/ws/future", self.echo)

    async def check(self, request: web.Request) -> web.Response:
        assert request.transport is not None
        self.checks.append(request.transport)
        return web.json_response(self.health)

    async def inspect(self, request: web.Request) -> web.Response:
        assert request.transport is not None
        self.requests.add(request.transport)
        path, _, query = request.raw_path.partition("?")
        response = web.json_response(
            {
                "method": request.method,
                "raw_path": path,
                "query": query,
                "body": (await request.read()).hex(),
                "client_id": request.headers.get("X-Client-Id"),
                "type": request.headers.get("Content-Type"),
                "hop": request.headers.get("X-Hop"),
                "auth": request.headers.get("Authorization"),
            },
            status=207,
        )
        response.headers.add("Set-Cookie", "one=1")
        response.headers.add("Set-Cookie", "two=2")
        response.headers["Connection"] = "X-Strip"
        response.headers["X-Strip"] = "hop-by-hop"
        return response

    async def stream(self, request: web.Request) -> web.StreamResponse:
        assert request.transport is not None
        self.requests.add(request.transport)
        prefix = await request.content.readexactly(len(b"first\x00"))
        self.received.set_result(prefix)
        body = prefix + await request.content.read()
        response = web.StreamResponse()
        await response.prepare(request)
        await response.write(body)
        await asyncio.wait_for(self.release.wait(), timeout=10)
        await response.write(b"\x00\xffsecond")
        return response

    async def wait_headers(self, _request: web.Request) -> web.Response:
        self.waiting.set()
        try:
            await asyncio.Future[None]()
        except asyncio.CancelledError:
            self.disconnected.set()
            raise
        raise AssertionError("unexpected upstream response")

    async def redirect(self, request: web.Request) -> web.Response:
        return web.Response(status=307, headers={"Location": request.query["to"]})

    async def echo(self, request: web.Request) -> web.WebSocketResponse:
        ws = web.WebSocketResponse()
        await ws.prepare(request)
        if request.path == "/ws/future":
            await ws.send_str("future route available")
            return ws
        await ws.send_str(' {"type":"_chunk","seq":0,"data":"雪"} ')
        await ws.send_str('{"type":"_chunk","seq":1,"data":"\\u0000"}\n')
        await ws.send_str(await ws.receive_str())
        if request.query["fleet_echo"] == "upstream-close":
            await ws.close(code=4131, message="remote gone 雪".encode())
        else:
            close = await ws.receive()
            assert close.type == WSMsgType.CLOSE and close.extra is not None
            self.closed.set_result((close.data, close.extra))
        return ws


def _ws_url(hub: ProbeEnv, path: str) -> str:
    return hub.gateway_url.replace("http:", "ws:") + path


async def _refused(hub: ProbeEnv, path: str, status: int, error: str) -> None:
    with pytest.raises(InvalidStatus) as caught:
        async with connect(_ws_url(hub, path), proxy=None):
            pytest.fail("Fleet upgraded a rejected connection")
    assert caught.value.response.status_code == status
    assert json.loads(caught.value.response.body or b"{}")["error"] == error


async def _check_http(client: httpx.AsyncClient, peer: _RelayPeer) -> None:
    path = "/m/working/probe/inspect/a%2fb?arg=a%20b&arg=+&case=%2f"
    for method in (
        "GET",
        "HEAD",
        "POST",
        "PUT",
        "PATCH",
        "DELETE",
        "OPTIONS",
        "TRACE",
        "REPORT",
    ):
        response = await client.request(
            method,
            path,
            content=b"\x00\xffdata" if method != "HEAD" else None,
            headers={
                "Connection": "X-Hop, keep-alive",
                "X-Hop": "strip",
                "Content-Type": "application/octet-stream",
                "X-Client-Id": "probe-fleet",
            },
        )
        assert response.status_code == 207, response.text
        assert response.headers.get_list("set-cookie") == ["one=1", "two=2"]
        assert "x-strip" not in response.headers
        if method == "HEAD":
            assert response.content == b""
        else:
            assert response.json() == {
                "method": method,
                "raw_path": "/probe/inspect/a%2fb",
                "query": "arg=a%20b&arg=+&case=%2f",
                "body": "00ff64617461",
                "client_id": "probe-fleet",
                "type": "application/octet-stream",
                "hop": None,
                "auth": "Bearer fleet-remote-key",
            }

    await _check_http_stream(client, peer)

    waiting = asyncio.create_task(client.get("/m/working/probe/wait-headers"))
    try:
        await asyncio.wait_for(peer.waiting.wait(), timeout=5)
    finally:
        waiting.cancel()
        with pytest.raises(asyncio.CancelledError):
            await waiting
    await asyncio.wait_for(peer.disconnected.wait(), timeout=5)


async def _check_http_stream(client: httpx.AsyncClient, peer: _RelayPeer) -> None:
    async def upload() -> AsyncIterator[bytes]:
        yield b"first\x00"
        assert await asyncio.wait_for(peer.received, timeout=5) == b"first\x00"
        yield b"\xfflast"

    async with client.stream(
        "POST",
        "/m/working/probe/stream",
        content=upload(),
        # 不协商 gzip：这条守的是代理「边收边转」的流式语义（块边界原样送达），
        # 与压缩无关——httpx 默认会带 `Accept-Encoding: gzip`，那样拿到的是解码后
        # 的块，断言就不再钉块边界了。
        headers={"Accept-Encoding": "identity"},
    ) as response:
        assert response.status_code == 200
        chunks = response.aiter_raw()
        assert await anext(chunks) == b"first\x00\xfflast"
        checks = len(peer.checks)
        refreshed = await client.post("/api/fleet/refresh")
        assert refreshed.status_code == 200
        assert (
            next(
                host for host in refreshed.json()["hosts"] if host["alias"] == "working"
            )["status"]
            == "online"
        )
        assert len(peer.checks) > checks
        # A shared transport could reuse an idle health connection for earlier proxy requests.
        assert peer.requests.isdisjoint(peer.checks)
        peer.release.set()
        assert b"".join([chunk async for chunk in chunks]) == b"\x00\xffsecond"


async def _check_redirects(client: httpx.AsyncClient, remote: ProbeEnv) -> None:
    async with httpx.AsyncClient(
        base_url=remote.gateway_url,
        headers={"Authorization": "Bearer fleet-remote-key"},
        trust_env=False,
    ) as direct:
        remote_models = (await direct.get("/api/models")).json()
    assert remote_models != (await client.get("/api/models")).json()

    models_path = "/m/working/api/models"
    for headers in ({}, {"X-Forwarded-Proto": "https"}):
        redirect = await client.get(f"{models_path}/?item=%2f&item=+", headers=headers)
        assert redirect.status_code == 307
        assert redirect.headers["location"] == f"{models_path}?item=%2f&item=+"
        assert redirect.next_request is not None
        redirected = await client.send(redirect.next_request)
        assert redirected.status_code == 200
        assert redirected.url.path == models_path
        assert redirected.json() == remote_models


async def _check_relay_redirects(client: httpx.AsyncClient) -> None:
    models_path = "/m/working/api/models"
    hub_origin = str(client.base_url).rstrip("/")
    for location, expected in (
        ("/api/models?item=%2f&item=+", f"{models_path}?item=%2f&item=+"),
        ("../api/models?item=%2f&item=+", "../api/models?item=%2f&item=+"),
        (
            "https://example.test/api/models?item=%2f",
            "https://example.test/api/models?item=%2f",
        ),
        (f"{hub_origin}/api/models", f"{hub_origin}/api/models"),
        ("//example.test/api/models", "//example.test/api/models"),
    ):
        response = await client.get(
            "/m/working/probe/redirect", params={"to": location}
        )
        assert response.status_code == 307
        assert response.headers["location"] == expected


async def _check_echo(hub: ProbeEnv, peer: _RelayPeer) -> None:
    prefix = "/m/working/ws"
    for close_at in ("upstream-close", "client-close"):
        path = f"{prefix}?api_key=fleet-hub-key&fleet_echo={close_at}"
        async with connect(_ws_url(hub, path), proxy=None) as ws:
            assert await ws.recv() == ' {"type":"_chunk","seq":0,"data":"雪"} '
            assert await ws.recv() == '{"type":"_chunk","seq":1,"data":"\\u0000"}\n'
            await ws.send("  ⇄  ")
            assert await ws.recv() == "  ⇄  "
            if close_at == "upstream-close":
                await ws.wait_closed()
                assert (ws.close_code, ws.close_reason) == (4131, "remote gone 雪")
            else:
                await ws.close(4132, "browser gone 雪")
                assert await asyncio.wait_for(peer.closed, timeout=5) == (
                    4132,
                    "browser gone 雪",
                )


async def _check_websockets(
    hub: ProbeEnv, remote: ProbeEnv, client: httpx.AsyncClient
) -> None:
    driver = await Driver.connect(_ProxiedRemote(hub, remote), api_key="fleet-hub-key")
    try:
        remote.register(
            "probe/default", Script(Turn.of(text="From the remote provider", chunk=3))
        )
        session = await driver.session(workspace=remote.root)
        result = await session.chat("Talk through the hub")
        assert result.data["result"] == "From the remote provider"
        assert len(remote.provider.requests.all()) == 1
        await _check_media(client, session.session_id)
    finally:
        await driver.close()

    created = await client.post(
        "/m/working/api/terminal/create",
        json={"cwd": str(remote.root), "shell": "/bin/sh", "cols": 80, "rows": 24},
    )
    assert created.status_code == 200, created.text
    terminal_id = created.json()["terminal"]["id"]
    query = urlencode(
        {"id": terminal_id, "cols": 80, "rows": 24, "api_key": "fleet-hub-key"}
    )
    url = _ws_url(hub, f"/m/working/ws/term?{query}")
    # An ordinary non-loopback name exercises the same-origin Host/Origin check.
    port = hub.port
    named_url = url.replace("127.0.0.1", "fleet.example", 1)
    try:
        async with connect(
            named_url,
            host="127.0.0.1",
            port=port,
            origin=Origin(f"http://fleet.example:{port}"),
            proxy=None,
        ) as term:
            assert json.loads(await term.recv())["type"] == "attached"
            assert isinstance(await term.recv(), bytes)
            await term.send(b"printf 'fleet-%s\\n' works\r")
            output = bytearray()
            while b"fleet-works" not in output:
                frame = await term.recv()
                assert isinstance(frame, bytes)
                output.extend(frame)
            closed = await client.post(
                "/m/working/api/terminal/close", json={"id": terminal_id}
            )
            assert closed.json() == {"ok": True, "closed": True}
            await term.wait_closed()
            assert (term.close_code, term.close_reason) == (1000, "terminal closed")
    finally:
        await client.post("/m/working/api/terminal/close", json={"id": terminal_id})


async def _check_media(client: httpx.AsyncClient, session_id: str) -> None:
    png = base64.b64decode(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X31sAAAAASUVORK5CYII="
    )
    path = "/m/working/api/session/media"
    uploaded = await client.post(
        path,
        params={"session_id": session_id},
        headers={"Content-Type": "image/png"},
        content=png,
    )
    assert uploaded.status_code == 200, uploaded.text
    params = {
        "session_id": session_id,
        "media_id": uploaded.json()["media"]["id"],
        "api_key": "fleet-hub-key",
    }
    async with httpx.AsyncClient(base_url=client.base_url, trust_env=False) as anon:
        response = await anon.get(path, params=params)
        assert response.status_code == 200 and response.content == png


class _SelfAliasHub(FleetHubEnv):
    def _render_config(self, port: int) -> str:
        self.fleet["remote_port"] = port
        return super()._render_config(port)


@pytest.mark.asyncio
async def test_fleet_hides_only_online_aliases_of_this_gateway(tmp_path: Path) -> None:
    async with (
        ProbeEnv(tmp_path / "remote", auth=_HUB_AUTH) as remote,
        _SelfAliasHub(
            tmp_path / "hub",
            auth=_HUB_AUTH,
            ssh_config="Host dev mini\n HostName same.test\n User builder\n",
            fleet={
                "probe_interval_seconds": 300,
                "hosts": {"dev": {"port": remote.port}},
            },
        ) as hub,
        httpx.AsyncClient(
            base_url=hub.gateway_url, headers=_HUB_HEADERS, trust_env=False, timeout=10
        ) as client,
    ):
        assert hub.gateway_bin == remote.gateway_bin and hub.port != remote.port

        async def check_hosts(*aliases: str) -> None:
            for response in (
                await client.post("/api/fleet/refresh"),
                await client.get("/api/fleet/hosts"),
            ):
                response.raise_for_status()
                hosts = response.json()["hosts"]
                assert [h["alias"] for h in hosts] == list(aliases), hosts
                assert all(h["status"] == "online" for h in hosts)
                assert len({h["health"]["version"] for h in hosts}) == 1

        await check_hosts("local", "dev")
        path = "/m/mini/api/session/list"
        async with httpx.AsyncClient(base_url=hub.gateway_url, trust_env=False) as anon:
            assert (await anon.get(path)).status_code == 401
            assert (
                await anon.get(path, headers={"X-API-Key": "tool-only"})
            ).status_code == 403
        async with connect(
            _ws_url(hub, "/m/mini/ws?api_key=fleet-hub-key"), proxy=None
        ) as ws:
            assert json.loads(await ws.recv())["type"] == "connected"

        # Independent gateways can have identical nonempty session ID lists.
        sid = "fleet-shared"
        for prefix, tag in (("/m/mini", "local"), ("/m/dev", "remote")):
            created = await client.post(
                prefix + "/api/session/create",
                json={"workspace": str(tmp_path), "session_id": sid, "tags": [tag]},
            )
            assert created.raise_for_status().json()["session_id"] == sid

        async def check_session(prefix: str, tag: str) -> None:
            listing = await client.get(prefix + "/api/session/list")
            [row] = listing.raise_for_status().json()["sessions"]
            assert (row["id"], row["tags"]) == (sid, [tag])

        await check_hosts("local", "dev")
        await check_session("", "local")
        await check_session("/m/mini", "local")
        await check_session("/m/dev", "remote")

        # Repoint the same alias to the independent gateway, then back to the hub.
        document = yaml.safe_load(hub.config_path.read_text())
        for port, aliases, expected in (
            (remote.port, ("local", "dev", "mini"), "remote"),
            (hub.port, ("local", "dev"), "local"),
        ):
            document["fleet"]["remote_port"] = port
            hub.config_path.write_text(yaml.safe_dump(document, sort_keys=False))
            assert (await client.post("/api/system/reload")).json()["ok"]
            await check_hosts(*aliases)
            await check_session("/m/mini", expected)


@pytest.mark.asyncio
async def test_fleet_gateway(tmp_path: Path) -> None:
    remote = ProbeEnv(
        tmp_path / "remote", auth=_REMOTE_AUTH, models=["probe/remote-only"]
    )
    working_probe: float | None = None
    failed = asyncio.Event()

    async def report(_request: web.Request) -> web.Response:
        if working_probe is None:
            return web.json_response(health)
        # Fail last so dead cannot redial while refresh waits for working.
        async with asyncio.timeout(2):
            while not failed.is_set():
                _, _, working = (await observer.get("/api/fleet/hosts")).json()["hosts"]
                if working["last_probe"] != working_probe:
                    failed.set()
                    break
                await asyncio.sleep(0.01)
        return web.Response(status=503)

    app = web.Application()
    app.router.add_get("/api/health", report)
    async with remote, LoopbackServer(app, host="127.0.0.1") as peer:
        assert remote.port is not None and peer.port is not None
        async with httpx.AsyncClient(trust_env=False) as direct:
            health = (await direct.get(remote.gateway_url + "/api/health")).json()
        async with (
            _Hub(tmp_path / "hub", remote.port, peer.port) as hub,
            httpx.AsyncClient(
                base_url=hub.gateway_url,
                headers=_HUB_HEADERS,
                trust_env=False,
                timeout=10,
            ) as observer,
            asyncio.timeout(35),
        ):
            assert (
                remote.gateway_bin is not None and remote.gateway_bin == hub.gateway_bin
            )
            # Let both startup probes finish before requesting a fresh probe.
            while True:
                _, dead, working = (await observer.get("/api/fleet/hosts")).json()[
                    "hosts"
                ]
                if dead["status"] == working["status"] == "online":
                    break
                await asyncio.sleep(0.01)
            working_probe = working["last_probe"]
            assert isinstance(working_probe, float)
            await _check_fleet(hub, remote)
            assert failed.is_set()


@pytest.mark.asyncio
async def test_fleet_refresh_during_stream_uses_independent_connections(
    probe: Probe, tmp_path: Path
) -> None:
    health = await probe.driver_required.http.request("GET", "/api/health")
    peer = _RelayPeer(health)
    async with LoopbackServer(peer.app, host="127.0.0.1") as upstream:
        assert upstream.port is not None
        async with (
            FleetHubEnv(
                tmp_path / "hub",
                ssh_config="Host working\n HostName dev.test\n",
                auth=_HUB_AUTH,
                fleet={
                    "enabled": True,
                    "remote_port": upstream.port,
                    "connect_timeout_seconds": 2,
                    "probe_interval_seconds": 300,
                    "hosts": {"working": {"api_key": "fleet-remote-key"}},
                },
            ) as hub,
            httpx.AsyncClient(
                base_url=hub.gateway_url,
                headers=_HUB_HEADERS,
                trust_env=False,
                timeout=10,
            ) as client,
            asyncio.timeout(35),
        ):
            refreshed = await client.post("/api/fleet/refresh")
            assert refreshed.status_code == 200, refreshed.text
            assert [
                (host["alias"], host["status"]) for host in refreshed.json()["hosts"]
            ] == [
                ("local", "online"),
                ("working", "online"),
            ]
            await _check_http(client, peer)
            await _check_relay_redirects(client)
            await _check_echo(hub, peer)
            async with connect(
                f"ws://127.0.0.1:{upstream.port}/ws/future", proxy=None
            ) as remote_ws:
                assert await remote_ws.recv() == "future route available"
            with pytest.raises(InvalidStatus) as denied:
                async with connect(
                    _ws_url(hub, "/m/working/ws/future?api_key=fleet-hub-key"),
                    proxy=None,
                ):
                    pytest.fail("unregistered Fleet WebSocket route was proxied")
            assert denied.value.response.status_code == 403


_THROTTLED_ALIASES = ("dead-a", "dead-b", "dead-c")
#: 等三台同时停在 ``offline`` 的轮询上界（秒）。得容得下一整个退避周期：退避
#: 生效后每台 3 s 才重探一次，而一次探测在慢机器上可以占满
#: ``connect_timeout_seconds=2``（探测期间主机状态是 ``connecting``）。
_OFFLINE_DEADLINE = 10.0


async def _wait_hosts_offline(
    client: httpx.AsyncClient, aliases: tuple[str, ...], *, within: float
) -> None:
    """有界轮询 ``/api/fleet/hosts`` 直到这些 alias 同时停在 ``offline``。

    守门意图是「三台最终都进 offline」，单点采样守不住它：采样点可能正好落在
    某台的探测窗里（见 ``test_fleet_backoff_throttles_hosts_that_keep_failing``
    的时间窗说明），那时读到的是 ``connecting``。
    """
    deadline = time.monotonic() + within
    statuses: dict[str, str] = {}
    while True:
        hosts = (await client.get("/api/fleet/hosts")).json()["hosts"]
        statuses = {
            host["alias"]: host["status"] for host in hosts if host["alias"] in aliases
        }
        if statuses == dict.fromkeys(aliases, "offline"):
            return
        if time.monotonic() >= deadline:
            raise AssertionError(
                f"hosts did not settle offline within {within:.0f}s: {statuses}"
            )
        await asyncio.sleep(0.05)


@pytest.mark.asyncio
async def test_fleet_backoff_throttles_hosts_that_keep_failing(tmp_path: Path) -> None:
    """一台长期连不上的主机不能每个探活间隔重试一次。

    探活间隔压到 0.1 s，让「退避被 interval 压回」在 4 s 计数窗里显形：退避不生效时
    ``delay = min(2**f, 60, interval) = interval``，每台在窗里要探二三十次
    （把 ``_backoff_delay`` 换成恒返 ``interval`` 的破坏态实测 window = 84），越过
    ``12 × 3 = 36`` 的上界就是这条断言判红的地方；退避生效后连续失败 6 次把上限抬到
    ``30 × interval = 3 s``，每台 4 s 里只探 7 次（实测 window = 21）。

    「三台最终 offline」用有界轮询等静默点，不单点采样：第 8 次探测最早在第一台首次
    探测后 3.6 s 发起（6 次 0.1 s 退避 + 3 s 长退避）再加每次探测的固定开销，本地实测
    ~3.80 s（早于采样点，读到 offline）；开销一旦涨到 0.4 s 上下，探测窗就罩住 4 s
    采样点，而探测期间状态是 ``connecting``（开隧道前写入）——慢机器上
    单点采样必撞这一下。
    """
    attempts = 0

    async def refuse(
        _reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        nonlocal attempts
        attempts += 1
        writer.close()
        try:
            await writer.wait_closed()
        except OSError:
            pass

    backend = await asyncio.start_server(refuse, "127.0.0.1", 0)
    try:
        dead_port = backend.sockets[0].getsockname()[1]
        async with FleetHubEnv(
            tmp_path / "throttle",
            auth=_HUB_AUTH,
            ssh_config="".join(
                f"Host {alias}\n HostName {alias}.test\n"
                for alias in _THROTTLED_ALIASES
            ),
            fleet={
                "enabled": True,
                "probe_interval_seconds": 0.1,
                "connect_timeout_seconds": 2,
                "hosts": {alias: {"port": dead_port} for alias in _THROTTLED_ALIASES},
            },
        ) as hub:
            async with httpx.AsyncClient(
                base_url=hub.gateway_url,
                headers=_HUB_HEADERS,
                trust_env=False,
                timeout=10,
            ) as client:
                async with asyncio.timeout(10):
                    while attempts == 0:
                        await asyncio.sleep(0.01)
                settled = attempts
                await asyncio.sleep(4)
                window = attempts - settled
                # 结构性判据（不是「慢一点」）：每台最多 12 次，但也不能一次都不探。
                # 退避坏掉时 window 冲到 84 台次（实测），这里照样红。
                assert (
                    len(_THROTTLED_ALIASES) <= window <= 12 * len(_THROTTLED_ALIASES)
                ), (window, attempts)
                # 状态断言等静默点，理由见 docstring：单点采样会撞上第 8 次探测。
                await _wait_hosts_offline(
                    client, _THROTTLED_ALIASES, within=_OFFLINE_DEADLINE
                )
    finally:
        backend.close()
        await backend.wait_closed()


async def _check_fleet(hub: ProbeEnv, remote: ProbeEnv) -> None:
    async with httpx.AsyncClient(
        base_url=hub.gateway_url, headers=_HUB_HEADERS, trust_env=False, timeout=10
    ) as client:
        local = (await client.get("/api/health")).json()
        result = await client.post("/api/fleet/refresh")
        assert result.status_code == 200, result.text
        assert set(result.json()) == {"hosts"}
        hub_host, dead, working = result.json()["hosts"]
        assert hub_host["health"].pop("uptime") >= local["uptime"]
        assert hub_host == {
            "alias": "local",
            "hostname": None,
            "user": None,
            "status": "online",
            "health": {key: local[key] for key in ("version", "commit")},
            "last_probe": None,
            "error": None,
        }
        assert (
            working["alias"],
            working["hostname"],
            working["user"],
            working["status"],
            working["error"],
        ) == ("working", "dev.test", "builder", "online", None)
        assert set(working["health"]) == {"version", "commit", "uptime"}
        assert isinstance(working["last_probe"], float)
        assert (dead["alias"], dead["status"], dead["health"]) == (
            "dead",
            "offline",
            None,
        )
        assert "503" in dead["error"] and isinstance(dead["last_probe"], float)
        listed = await client.get("/api/fleet/hosts")
        assert listed.status_code == 200, listed.text
        assert [
            (host["alias"], host["hostname"], host["user"])
            for host in listed.json()["hosts"]
        ] == [
            ("local", None, None),
            ("dead", "dead.test", None),
            ("working", "dev.test", "builder"),
        ]
        async with httpx.AsyncClient(base_url=hub.gateway_url, trust_env=False) as anon:
            assert (await anon.get("/api/health")).status_code == 200
            for path in (
                "/api/fleet/hosts",
                "/m/working/api/health",
                "/m/working/api/models?api_key=fleet-hub-key",
            ):
                assert (await anon.get(path)).status_code == 401
            assert (await anon.post("/api/fleet/refresh")).status_code == 401
            assert (
                await anon.get(
                    "/m/working/api/health", headers={"X-API-Key": "tool-only"}
                )
            ).status_code == 403
            file = remote.root / "bytes.bin"
            data = bytes(range(256)) * 512
            file.write_bytes(data)
            path = "/m/working/api/workspace/read"
            params = {"api_key": "fleet-hub-key", "path": str(file)}
            assert (await anon.get(path, params={"path": str(file)})).status_code == 401
            response = await anon.get(path, params=params)
            assert response.status_code == 200 and response.content == data
            response = await anon.get(
                path, params=params, headers={"Range": "bytes=7-42"}
            )
            assert response.status_code == 206 and response.content == data[7:43]
            assert response.headers["content-range"] == f"bytes 7-42/{len(data)}"
        for alias, status, error in (
            ("absent", 404, "fleet_unknown_host"),
            ("dead", 502, "fleet_host_offline"),
        ):
            response = await client.get(f"/m/{alias}/api/models")
            assert response.status_code == status and response.json()["error"] == error
            await _refused(hub, f"/m/{alias}/ws?api_key=fleet-hub-key", status, error)
        await _refused(hub, "/m/working/ws", 401, "unauthorized")
        await _refused(hub, "/m/working/ws/term?api_key=tool-only", 403, "forbidden")
        await _check_redirects(client, remote)
        await _check_websockets(hub, remote, client)
        await remote.kill_gateway()
        response = await client.get("/m/working/api/models")
        assert (
            response.status_code == 502
            and response.json()["error"] == "fleet_host_offline"
        )
        assert (await client.get("/api/fleet/hosts")).json()["hosts"][-1][
            "status"
        ] == "offline"
        await _disable_from_settings(client, hub)


async def _disable_from_settings(client: httpx.AsyncClient, hub: ProbeEnv) -> None:
    settings = (await client.get("/api/settings/schema")).json()
    assert next(group for group in settings["groups"] if group["id"] == "fleet")[
        "members"
    ] == ["fleet"]
    state: dict[str, Any] = (await client.get("/api/settings/get")).json()
    assert state["values"]["fleet"]["hosts"]["working"]["api_key"] is None
    assert state["secrets"]["fleet.hosts.working.api_key"]["state"] == "set"
    spare = state["values"]["fleet"]["hosts"]["spare.one"]
    assert spare == {"api_key": None}
    assert state["secrets"]['fleet.hosts["spare.one"].api_key']["state"] == "set"
    invalid = deepcopy(state["values"])
    invalid["fleet"]["hosts"]["working"]["port"] = 0
    invalid["fleet"]["hosts"]["spare.one"]["hostname"] = ""
    errors = await client.post(
        "/api/settings/set", json={"base": state["fingerprint"], "document": invalid}
    )
    assert errors.status_code == 200 and not errors.json()["ok"]
    assert {problem["path"] for problem in errors.json()["problems"]} == {
        "fleet.hosts.working.port",
        'fleet.hosts["spare.one"].hostname',
    }
    spare["port"] = 8000
    state["values"]["fleet"]["enabled"] = False
    saved = await client.post(
        "/api/settings/set",
        json={"base": state["fingerprint"], "document": state["values"]},
    )
    assert saved.json()["ok"], saved.text
    assert saved.json()["restart_required"] == []
    assert set(saved.json()["changed"]) == {
        "fleet.enabled",
        'fleet.hosts["spare.one"].port',
    }
    document = yaml.safe_load(hub.config_path.read_text())
    assert document["fleet"]["hosts"]["spare.one"] == {
        "api_key": "spare-remote-key",
        "port": 8000,
        "future_field": {"keep": True},
    }
    assert [
        host["alias"] for host in (await client.get("/api/fleet/hosts")).json()["hosts"]
    ] == ["local"]
    assert (await client.get("/m/working/api/models")).status_code == 404


@pytest.mark.asyncio
async def test_fleet_stays_disabled_in_setup_mode(tmp_path: Path) -> None:
    async with ProbeEnv(tmp_path / "setup", config_text="providers: [") as env:
        async with httpx.AsyncClient(
            base_url=env.gateway_url, trust_env=False
        ) as client:
            for method, path in (
                ("GET", "/api/fleet/hosts"),
                ("POST", "/api/fleet/refresh"),
                ("GET", "/m/dev/api/health"),
            ):
                response = await client.request(method, path)
                assert (
                    response.status_code == 503
                    and response.json()["error"] == "setup_mode"
                )
        await _refused(env, "/m/dev/ws", 503, "setup_mode")
