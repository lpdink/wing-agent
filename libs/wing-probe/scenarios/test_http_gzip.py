"""网关 HTTP 出口按请求协商 gzip —— 真网关 + 公开 HTTP。

网关的压缩层是 Starlette 的 ``GZipMiddleware(minimum_size=1024, compresslevel=6)``：
**行为完全由请求头 ``Accept-Encoding`` 决定**，不协商的客户端拿到与今天逐字节
相同的 body 与 ``Content-Length``（只多一条 ``Vary: Accept-Encoding``）。本场景经
**原始 HTTP/1.1**（asyncio 直连，不经 httpx）发请求——httpx 会自动补
``Accept-Encoding: gzip, deflate`` 并透明解码响应体，而这里要断言的正是「请求头里
写了什么就回什么」，包括**一个字节都不发**（``http.client`` 形态）与显式
``identity`` 两种不协商的客户端。

七组断言（对应提案 §5.3 的 1 / 2a / 2b / 3 / 4 / 5，外加一条已知语义钉）；正文里的
① ② ④ 是这几组里的分组标号：

1. ≥ ``minimum_size`` 的响应（``/api/settings/schema``，70 KB JSON）带
   ``Accept-Encoding: gzip`` → ``content-encoding: gzip``、``content-length`` 只有
   明文的几分之一、body 解码后与明文**逐字节相同**、``vary`` 含 ``Accept-Encoding``；
2. **2a** 同一端点不发 / 发 ``identity`` → 无 ``content-encoding``、
   ``content-length`` 与明文一致、**``vary`` 仍含 ``Accept-Encoding``**（响应确实随
   ``Accept-Encoding`` 变化，共享缓存靠它区分；CORS 的 ``Origin`` 会合并进来，所以
   断言按「包含」、不做整串相等）；
   **2b** < ``minimum_size`` 的 ``/api/health`` 三种 AE 都不压、
   ``vary`` **不含** ``Accept-Encoding``、``content-length`` 恒不变；
3. ``/api/health`` 带 gzip → 无 ``content-encoding``（与 2b 同一组请求）；
4. ``/api/workspace/read``：``Range`` → 206 不压（``vary`` 也不含）；
   ≥1024 B 的 ``.txt`` → 压且解码 == 文件字节；
   ``.png``（排除表里的 ``image/png``）→ 不压且 **``vary`` 不含 ``Accept-Encoding``**
   （排除表 = 完全透传，连 Vary 都不加——``/api/session/media`` 的
   ``ETag + Cache-Control: immutable`` 语义因此原样保留）；
   ``.svg``（``image/svg+xml`` **不在**排除表里，排除表是显式清单不是
   ``image/*`` 通配）→ 会压；
   ``.bin``（扩展名猜不出 → ``application/octet-stream``，≥1024 B）→ 会压，解码
   仍等于原字节；
5. **fleet 代理**（``/m/{alias}/api/*``）三种请求形态：
   下游协商 gzip（AE 透传给远端）→ 远端已压、hub **原样透传、不二次压**
   （``content-encoding`` 只有一个 ``gzip``）；
   下游协商 gzip 而**上游回明文**（``Connection: accept-encoding`` 按标准 hop-by-hop
   语义把这个头剥掉）→ hub **边收边压**、``content-length`` 被删；
   下游**不**协商 gzip（不发 AE）→ hub 也不压（明文回给客户端）——证明 hub 不会
   替客户端协商（上游请求没被 httpx 补上默认 ``Accept-Encoding``）；
   三者解码后都与直连远端一致。另用 Go 风格的首字母大写响应头复测已压透传、
   明文流式压缩和 ``identity``，并检查带 Android Origin 时 CORS 头的替换与 ``Vary`` 合并；
6. **已知的 Starlette 语义**：``Accept-Encoding: gzip;q=0`` 也会被压——Starlette 只做
   ``"gzip" in headers["Accept-Encoding"]`` 的**子串匹配**，不解析 q 值。今天没有
   客户端发 q 值；这一条把「已知行为」钉成断言，将来谁用 q 值关压缩时先看到它。
"""

from __future__ import annotations

import asyncio
import contextlib
import gzip
import random
import shlex
import sys
import time
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from urllib.parse import urlencode, urlsplit

import httpx
import pytest
import yaml
from aiohttp import web
from aiohttp.test_utils import TestServer

from wing_probe import Probe, ProbeEnv

#: 原始请求的读超时（本地网关；压缩 / 解压都在毫秒级）。
RAW_TIMEOUT = 10.0

#: PNG magic + 4 KB 零填充：``.png`` → ``image/png``（在排除表里）。
PNG_BYTES = b"\x89PNG\r\n\x1a\n" + b"\x00" * 4000

#: ≥1024 B 的文本（``text/plain`` 不在排除表里）。
NOTE_TEXT = "hello gzip\n" * 2000


@dataclass(frozen=True, slots=True)
class RawResponse:
    """一次原始 HTTP/1.1 往返（**不做** 透明解压）。"""

    status: int
    headers: list[tuple[str, str]]
    body: bytes

    def values(self, name: str) -> list[str]:
        return [value for key, value in self.headers if key == name]

    def header(self, name: str) -> str | None:
        found = self.values(name)
        return found[0] if found else None

    def has_accept_encoding_vary(self) -> bool:
        return any("accept-encoding" in value.lower() for value in self.values("vary"))

    def describe(self) -> str:
        return f"{self.status} {self.headers} body={len(self.body)} B"


async def raw_get(
    base_url: str,
    path: str,
    *,
    accept_encoding: str | None = None,
    connection: str = "close",
    extra: Mapping[str, str] | None = None,
) -> RawResponse:
    """直连发一个 ``GET``：``Accept-Encoding`` 写什么就发什么（``None`` = 一个都不发）。"""
    endpoint = urlsplit(base_url)
    host = endpoint.hostname or "127.0.0.1"
    port = endpoint.port or 80
    lines = [f"GET {path} HTTP/1.1", f"Host: {host}:{port}"]
    if accept_encoding is not None:
        lines.append(f"Accept-Encoding: {accept_encoding}")
    for name, value in (extra or {}).items():
        lines.append(f"{name}: {value}")
    lines.append(f"Connection: {connection}")

    reader, writer = await asyncio.open_connection(host, port)
    try:
        writer.write(("\r\n".join(lines) + "\r\n\r\n").encode("utf-8"))
        await writer.drain()
        async with asyncio.timeout(RAW_TIMEOUT):
            raw = await reader.read(-1)
    finally:
        writer.close()
        with contextlib.suppress(Exception):
            await writer.wait_closed()
    return _parse_response(raw, path)


def _parse_response(raw: bytes, path: str) -> RawResponse:
    head, separator, body = raw.partition(b"\r\n\r\n")
    assert separator, f"GET {path}: 不是完整的 HTTP 报文：{raw[:200]!r}"
    lines = head.decode("latin-1").split("\r\n")
    status = int(lines[0].split(" ", 2)[1])
    headers: list[tuple[str, str]] = []
    for line in lines[1:]:
        name, _, value = line.partition(":")
        headers.append((name.strip().lower(), value.strip()))
    chunked = any(
        name == "transfer-encoding" and "chunked" in value.lower()
        for name, value in headers
    )
    if chunked:
        body = _dechunk(body, path)
    return RawResponse(status=status, headers=headers, body=body)


def _dechunk(body: bytes, path: str) -> bytes:
    """解 ``Transfer-Encoding: chunked``（流式响应压缩后 ``Content-Length`` 被删）。"""
    out = bytearray()
    while True:
        line, separator, rest = body.partition(b"\r\n")
        assert separator, f"GET {path}: chunked 响应缺块头：{body[:200]!r}"
        size = int(line.split(b";", 1)[0], 16)
        if size == 0:
            return bytes(out)
        out += rest[:size]
        body = rest[size + 2 :]


@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_http_gzip_negotiation(probe: Probe) -> None:
    """协商 gzip、不协商（AE 缺失 / identity）、小响应与文件边界（见文件 docstring）。"""
    base = probe.env.gateway_url

    # ── 1 + 2a：≥ minimum_size 的 JSON（/api/settings/schema，70 KB） ────
    plain = await raw_get(base, "/api/settings/schema")
    identity = await raw_get(base, "/api/settings/schema", accept_encoding="identity")
    packed = await raw_get(base, "/api/settings/schema", accept_encoding="gzip")

    assert (plain.status, identity.status, packed.status) == (200, 200, 200), (
        plain.describe()
    )
    # 1）协商了才压：content-encoding + 明显更小的 content-length + 解码后逐字节相同
    assert packed.header("content-encoding") == "gzip", packed.describe()
    assert packed.has_accept_encoding_vary(), packed.describe()
    assert packed.body != plain.body
    assert gzip.decompress(packed.body) == plain.body
    wire = int(packed.header("content-length") or 0)
    assert 0 < wire < len(plain.body) // 2, (
        f"压缩后 {len(packed.body)} B / 明文 {len(plain.body)} B"
    )
    # 2a 不协商：body 与 content-length 一个字节都不变，但 Vary 仍在
    # （今天网关的 vary 只有 CORS 的 Origin；CORS 会与 Accept-Encoding 合并成
    #  一条，所以按「包含」断言、不做整串相等）
    for response in (plain, identity):
        assert response.header("content-encoding") is None, response.describe()
        assert response.body == plain.body
        assert response.header("content-length") == str(len(plain.body)), (
            response.describe()
        )
        assert response.has_accept_encoding_vary(), response.describe()

    # ── 2b + 3：< minimum_size 的 /api/health（~105 B）完全透传 ──────────
    for accept in (None, "identity", "gzip"):
        health = await raw_get(base, "/api/health", accept_encoding=accept)
        assert health.status == 200, health.describe()
        assert health.header("content-encoding") is None, health.describe()
        assert not health.has_accept_encoding_vary(), health.describe()
        # body 就是明文的全部字节（没有压缩），且确实在 minimum_size 以下
        assert health.header("content-length") == str(len(health.body)), (
            health.describe()
        )
        assert len(health.body) < 1024, health.describe()

    # ── 6（已知 Starlette 语义）：gzip;q=0 仍被当成「接受 gzip」 ────────
    # Starlette 只做 `"gzip" in headers["Accept-Encoding"]` 子串匹配，不解析 q 值。
    # 今天没有客户端发 q 值；将来要修得自己写协商（本提案不做）。
    quoted = await raw_get(base, "/api/settings/schema", accept_encoding="gzip;q=0")
    assert quoted.header("content-encoding") == "gzip", quoted.describe()

    # ── 4：文件 —— Range / .txt / .png / .svg / .bin ──────────────────
    workspace = probe.workspace
    workspace.mkdir(parents=True, exist_ok=True)
    note = workspace / "note.txt"
    note.write_text(NOTE_TEXT, encoding="utf-8")
    picture = workspace / "pic.png"
    picture.write_bytes(PNG_BYTES)
    binary = workspace / "rand.bin"
    binary_bytes = random.Random(15).randbytes(20000)
    binary.write_bytes(binary_bytes)
    vector = workspace / "pic.svg"
    vector_bytes = b'<svg xmlns="http://www.w3.org/2000/svg">' + b"<rect/>" * 400
    vector_bytes += b"</svg>"
    vector.write_bytes(vector_bytes)

    def read_path(target: Path) -> str:
        return "/api/workspace/read?" + urlencode({"path": str(target)})

    note_bytes = note.read_bytes()
    full = await raw_get(base, read_path(note), accept_encoding="gzip")
    assert full.status == 200 and full.header("content-encoding") == "gzip", (
        full.describe()
    )
    assert gzip.decompress(full.body) == note_bytes

    ranged = await raw_get(
        base,
        read_path(note),
        accept_encoding="gzip",
        extra={"Range": "bytes=0-99"},
    )
    assert ranged.status == 206, ranged.describe()
    assert ranged.header("content-encoding") is None, ranged.describe()
    assert not ranged.has_accept_encoding_vary(), ranged.describe()
    assert ranged.body == note_bytes[:100]

    png = await raw_get(base, read_path(picture), accept_encoding="gzip")
    assert png.status == 200, png.describe()
    # 被显式列入排除表的内容类型（本例 image/png）= 完全透传：不压，连 Vary 都不加
    assert png.header("content-encoding") is None, png.describe()
    assert not png.has_accept_encoding_vary(), png.describe()
    assert png.body == PNG_BYTES

    octet = await raw_get(base, read_path(binary), accept_encoding="gzip")
    assert octet.header("content-encoding") == "gzip", octet.describe()
    assert gzip.decompress(octet.body) == binary_bytes

    # 排除表是**显式清单**（image/png|jpeg|gif|webp|avif），不是 `image/*` 通配：
    # image/svg+xml 不在表里 → 照压（`image/*` 只在排除表里真有通配项时才命中）
    svg = await raw_get(base, read_path(vector), accept_encoding="gzip")
    assert svg.header("content-encoding") == "gzip", svg.describe()
    assert gzip.decompress(svg.body) == vector_bytes


class _Hub(ProbeEnv):
    """带 fleet 配置的 hub（远端经 ``WING_PROBE_FLEET_SSH_CONFIG`` 直连隧道）。

    与 ``test_fleet_gateway.py::_Hub`` 同源（都覆写 ``_render_config`` 注入 ``fleet``
    段）；这里只要一个 host、不带 auth，所以没有抽公共基类。
    """

    def __init__(self, root: Path, remote_port: int, launcher: Path) -> None:
        ssh_config = root.parent / "fleet-ssh-config"
        ssh_config.write_text("Host working\n HostName dev.test\n User builder\n")
        super().__init__(
            root,
            gateway_bin=launcher,
            env_overrides={"WING_PROBE_FLEET_SSH_CONFIG": str(ssh_config)},
        )
        self.fleet = {
            "enabled": True,
            "remote_port": remote_port,
            "connect_timeout_seconds": 2,
            "probe_interval_seconds": 300,
            "hosts": {"working": {}},
        }

    def _render_config(self, port: int) -> str:
        document = yaml.safe_load(super()._render_config(port))
        document["fleet"] = self.fleet
        return yaml.safe_dump(document, sort_keys=False)


def _gateway_launcher(tmp_path: Path) -> Path:
    entry = Path(__file__).resolve().parents[2] / "core/tests/_fleet_gateway.py"
    launcher = tmp_path / "gateway"
    launcher.write_text(
        f'#!/bin/sh\nexec {shlex.quote(sys.executable)} {shlex.quote(str(entry))} "$@"\n'
    )
    launcher.chmod(0o700)
    return launcher


@pytest.mark.asyncio
async def test_fleet_proxy_title_case_gzip(probe: Probe, tmp_path: Path) -> None:
    """用独立 HTTP 上游以 Go 风格的字段名返回真实网关的大 JSON 响应。"""
    path = "/api/settings/schema"
    origin = "https://localhost:46839"
    health = await raw_get(
        probe.env.gateway_url, "/api/health", extra={"Origin": origin}
    )
    plain = await raw_get(probe.env.gateway_url, path, accept_encoding="identity")
    assert health.status == plain.status == 200
    packed = gzip.compress(plain.body, mtime=0)
    assert len(plain.body) > len(packed) > 1024

    async def get_health(_: web.Request) -> web.Response:
        return web.Response(body=health.body, content_type="application/json")

    async def get_schema(request: web.Request) -> web.Response:
        if request.headers.get("Accept-Encoding") == "gzip":
            headers = {"Content-Encoding": "gzip"}
            if request.headers.get("Origin") == origin:
                headers.update(
                    {
                        "Access-Control-Allow-Origin": "*",
                        "Access-Control-Expose-Headers": "X-Upstream",
                        "Vary": "Accept-Encoding",
                    }
                )
            return web.Response(
                body=packed, content_type="application/json", headers=headers
            )
        return web.Response(body=plain.body, content_type="application/json")

    app = web.Application()
    app.router.add_get("/api/health", get_health)
    app.router.add_get(path, get_schema)
    async with TestServer(app) as upstream:
        async with httpx.AsyncClient(trust_env=False) as client:
            url = str(upstream.make_url(path))
            direct = await client.get(
                url, headers={"Accept-Encoding": "gzip", "Origin": origin}
            )
            uncompressed = await client.get(
                url, headers={"Accept-Encoding": "identity"}
            )
        assert (
            b"Content-Length",
            str(len(plain.body)).encode(),
        ) in uncompressed.headers.raw
        assert "content-encoding" not in uncompressed.headers
        assert uncompressed.content == plain.body
        assert (b"Access-Control-Allow-Origin", b"*") in direct.headers.raw
        assert (b"Access-Control-Expose-Headers", b"X-Upstream") in direct.headers.raw
        assert (b"Vary", b"Accept-Encoding") in direct.headers.raw
        assert (b"Content-Encoding", b"gzip") in direct.headers.raw
        assert (b"Content-Length", str(len(packed)).encode()) in direct.headers.raw
        assert direct.content == plain.body

        assert upstream.port is not None
        async with _Hub(
            tmp_path / "hub", upstream.port, _gateway_launcher(tmp_path)
        ) as hub:
            await _wait_for_fleet_host(hub)
            proxied = "/m/working" + path
            await _check_hub_compression(hub, proxied, plain.body)

            browser = await raw_get(
                hub.gateway_url,
                proxied,
                accept_encoding="gzip",
                extra={"Origin": origin},
            )
            assert browser.status == 200, browser.describe()
            assert browser.values("access-control-allow-origin") == [origin], (
                browser.describe()
            )
            exposed = browser.values("access-control-expose-headers")
            assert len(exposed) == 1, browser.describe()
            assert exposed == health.values("access-control-expose-headers"), (
                browser.describe()
            )
            vary = browser.values("vary")
            assert len(vary) == 1, browser.describe()
            assert {token.strip().lower() for token in vary[0].split(",")} == {
                "origin",
                "accept-encoding",
            }, browser.describe()

            encoded = await raw_get(hub.gateway_url, proxied, accept_encoding="gzip")
            assert encoded.status == 200, encoded.describe()
            for response in (browser, encoded):
                assert response.values("content-encoding") == ["gzip"], (
                    response.describe()
                )
                assert response.values("content-length") == [str(len(packed))], (
                    response.describe()
                )
                assert response.body == packed
                assert gzip.decompress(response.body) == plain.body

            identity = await raw_get(
                hub.gateway_url, proxied, accept_encoding="identity"
            )
            assert identity.status == 200, identity.describe()
            assert not identity.values("content-encoding"), identity.describe()
            assert identity.values("content-length") == [str(len(plain.body))], (
                identity.describe()
            )
            assert identity.body == plain.body


@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_fleet_proxy_gzip(tmp_path: Path) -> None:
    """经 ``/m/{alias}`` 取回：协商 gzip 透传 / hub 边收边压 / 不协商就不压。"""
    launcher = _gateway_launcher(tmp_path)
    async with ProbeEnv(tmp_path / "remote", gateway_bin=launcher) as remote:
        assert remote.port is not None
        async with _Hub(tmp_path / "hub", remote.port, launcher) as hub:
            await _check_fleet_gzip(hub, remote)


async def _check_fleet_gzip(hub: ProbeEnv, remote: ProbeEnv) -> None:
    data = ("fleet gzip line\n" * 1000).encode()
    remote_file = remote.root / "fleet-gzip.txt"
    remote_file.write_bytes(data)
    path = "/api/workspace/read?" + urlencode({"path": str(remote_file)})

    direct = await raw_get(remote.gateway_url, path, accept_encoding="gzip")
    assert direct.header("content-encoding") == "gzip", direct.describe()
    assert gzip.decompress(direct.body) == data

    await _wait_for_fleet_host(hub)

    # ① 下游协商 gzip：hub 把 Accept-Encoding 透传给远端，拿到已压的响应后原样透传
    #    （`_ProxyResponse` 带着 content-encoding，GZipResponder 见 content_encoding_set
    #    即走透传分支）——不能出现「gzip 再套一层 gzip」
    proxied = await raw_get(
        hub.gateway_url, "/m/working" + path, accept_encoding="gzip"
    )
    assert proxied.status == 200, proxied.describe()
    assert proxied.values("content-encoding") == ["gzip"], proxied.describe()
    assert proxied.has_accept_encoding_vary(), proxied.describe()
    assert gzip.decompress(proxied.body) == data

    # ② `Accept-Encoding` 被 `Connection` 列为 hop-by-hop（RFC 9110 §7.6.1）→
    #    `_end_to_end` 把它剥掉，上游请求里没有它 → 远端回明文，hub 于是边收边压，
    #    首块之后 `Content-Length` 被删（流式压缩）。解码后仍与直连一致。
    await _check_hub_compression(hub, "/m/working" + path, data)

    # ③ 下游**不**协商 gzip：hub 也不压，且不该替客户端去协商——上游请求由 `httpx.Client.send(httpx.Request(...))`
    #    原样发出（不合并 client 默认头），下游没发的 `Accept-Encoding` 不会冒出来。换成 `build_request()` /
    #    `client.get()` 会静默给上游补上 `Accept-Encoding: gzip`，这条会把那种回归打红。
    silent = await raw_get(hub.gateway_url, "/m/working" + path)
    assert silent.status == 200, silent.describe()
    assert silent.header("content-encoding") is None, silent.describe()
    assert silent.has_accept_encoding_vary(), silent.describe()
    assert silent.body == data


async def _check_hub_compression(hub: ProbeEnv, proxied: str, data: bytes) -> None:
    hub_compressed = await raw_get(
        hub.gateway_url,
        proxied,
        accept_encoding="gzip",
        connection="accept-encoding, close",
    )
    assert hub_compressed.status == 200, hub_compressed.describe()
    assert hub_compressed.values("content-encoding") == ["gzip"], (
        hub_compressed.describe()
    )
    assert hub_compressed.header("content-length") is None, hub_compressed.describe()
    assert hub_compressed.has_accept_encoding_vary(), hub_compressed.describe()
    assert gzip.decompress(hub_compressed.body) == data


async def _wait_for_fleet_host(hub: ProbeEnv) -> None:
    """等 fleet host ``working`` 就绪（`/api/fleet/refresh` 触发连接）。"""
    async with httpx.AsyncClient(
        base_url=hub.gateway_url, trust_env=False, timeout=10
    ) as client:
        deadline = time.monotonic() + 30.0
        while time.monotonic() < deadline:
            refreshed = await client.post("/api/fleet/refresh")
            assert refreshed.status_code == 200, refreshed.text
            hosts = {host["alias"]: host for host in refreshed.json()["hosts"]}
            if hosts["working"]["status"] == "online":
                return
            await asyncio.sleep(0.2)
    raise AssertionError("Fleet host 'working' never came online")
