"""网关 HTTP 出口按请求协商 gzip —— 真网关 + 公开 HTTP。

网关的压缩层是 Starlette 的 ``GZipMiddleware(minimum_size=1024, compresslevel=6)``：
**行为完全由请求头 ``Accept-Encoding`` 决定**，不协商的客户端拿到与今天逐字节
相同的 body 与 ``Content-Length``（只多一条 ``Vary: Accept-Encoding``）。本场景经
**原始 HTTP/1.1**（asyncio 直连，不经 httpx）发请求——httpx 会自动补
``Accept-Encoding: gzip, deflate`` 并透明解码响应体，而这里要断言的正是「请求头里
写了什么就回什么」，包括**一个字节都不发**（``http.client`` 形态）与显式
``identity`` 两种不协商的客户端。

七组断言（对应提案 §5.3 的 1 / 2a / 2b / 3 / 4 / 5，外加一条已知语义钉）：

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
   ``.png``（``image/*`` 排除表）→ 不压且 **``vary`` 不含 ``Accept-Encoding``**
   （排除表 = 完全透传，连 Vary 都不加——``/api/session/media`` 的
   ``ETag + Cache-Control: immutable`` 语义因此原样保留）；
   ``.bin``（扩展名猜不出 → ``application/octet-stream``，≥1024 B）→ 会压，解码
   仍等于原字节；
5. **fleet 代理**（``/m/{alias}/api/*``）两种上游变体：
   远端已压（AE 透传给远端）→ hub **原样透传、不二次压**（``content-encoding``
   只有一个 ``gzip``）；
   远端不压（模拟旧版远端网关：把 ``accept-encoding`` 当 hop-by-hop 剥掉，见下）→
   hub **边收边压**、``content-length`` 被删，两种情形解码后都与直连远端一致；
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

    # ── ① 2a：≥ minimum_size 的 JSON（/api/settings/schema，70 KB） ──────
    plain = await raw_get(base, "/api/settings/schema")
    identity = await raw_get(base, "/api/settings/schema", accept_encoding="identity")
    packed = await raw_get(base, "/api/settings/schema", accept_encoding="gzip")

    assert (plain.status, identity.status, packed.status) == (200, 200, 200), (
        plain.describe()
    )
    # ① 协商了才压：content-encoding + 明显更小的 content-length + 解码后逐字节相同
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

    # ── ② 2b + 3：< minimum_size 的 /api/health（~105 B）完全透传 ────────
    sizes = set()
    for accept in (None, "identity", "gzip"):
        health = await raw_get(base, "/api/health", accept_encoding=accept)
        assert health.status == 200, health.describe()
        assert health.header("content-encoding") is None, health.describe()
        assert not health.has_accept_encoding_vary(), health.describe()
        sizes.add(health.header("content-length"))
    assert len(sizes) == 1, f"/api/health 的 content-length 随 AE 变了：{sizes}"

    # ── ③ 6（已知 Starlette 语义）：gzip;q=0 仍被当成「接受 gzip」 ───────
    # Starlette 只做 `"gzip" in headers["Accept-Encoding"]` 子串匹配，不解析 q 值。
    # 今天没有客户端发 q 值；将来要修得自己写协商（本提案不做）。
    quoted = await raw_get(base, "/api/settings/schema", accept_encoding="gzip;q=0")
    assert quoted.header("content-encoding") == "gzip", quoted.describe()

    # ── ④ 文件：Range / .txt / .png / .bin ────────────────────────────
    workspace = probe.workspace
    workspace.mkdir(parents=True, exist_ok=True)
    note = workspace / "note.txt"
    note.write_text(NOTE_TEXT, encoding="utf-8")
    picture = workspace / "pic.png"
    picture.write_bytes(PNG_BYTES)
    binary = workspace / "rand.bin"
    binary_bytes = random.Random(15).randbytes(20000)
    binary.write_bytes(binary_bytes)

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
    # 排除表（image/*）= 完全透传：不压，连 Vary 都不加
    assert png.header("content-encoding") is None, png.describe()
    assert not png.has_accept_encoding_vary(), png.describe()
    assert png.body == PNG_BYTES

    octet = await raw_get(base, read_path(binary), accept_encoding="gzip")
    assert octet.header("content-encoding") == "gzip", octet.describe()
    assert gzip.decompress(octet.body) == binary_bytes


class _Hub(ProbeEnv):
    """带 fleet 配置的 hub（远端经 ``WING_PROBE_FLEET_SSH_CONFIG`` 直连隧道）。"""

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


@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_fleet_proxy_gzip(tmp_path: Path) -> None:
    """经 ``/m/{alias}`` 取回：远端已压 → 透传不二次压；远端不压 → hub 边收边压。"""
    entry = Path(__file__).resolve().parents[2] / "core/tests/_fleet_gateway.py"
    launcher = tmp_path / "gateway"
    launcher.write_text(
        f'#!/bin/sh\nexec {shlex.quote(sys.executable)} {shlex.quote(str(entry))} "$@"\n'
    )
    launcher.chmod(0o700)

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

    # ① 远端已压：hub 把 Accept-Encoding 透传给远端，拿到已压的响应后原样透传
    #    （`_ProxyResponse` 带着 content-encoding，GZipResponder 见 content_encoding_set
    #    即走透传分支）——不能出现「gzip 再套一层 gzip」
    proxied = await raw_get(
        hub.gateway_url, "/m/working" + path, accept_encoding="gzip"
    )
    assert proxied.status == 200, proxied.describe()
    assert proxied.values("content-encoding") == ["gzip"], proxied.describe()
    assert proxied.has_accept_encoding_vary(), proxied.describe()
    assert gzip.decompress(proxied.body) == data

    # ② 远端不压（旧版远端网关的形态）：`Connection: accept-encoding` 把这个请求头
    #    按 hop-by-hop 剥掉（`_end_to_end`），于是远端回明文、hub 边收边压，
    #    首块之后 `Content-Length` 被删（流式压缩）。解码后仍与直连一致。
    legacy = await raw_get(
        hub.gateway_url,
        "/m/working" + path,
        accept_encoding="gzip",
        connection="accept-encoding, close",
    )
    assert legacy.status == 200, legacy.describe()
    assert legacy.values("content-encoding") == ["gzip"], legacy.describe()
    assert legacy.header("content-length") is None, legacy.describe()
    assert gzip.decompress(legacy.body) == data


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
