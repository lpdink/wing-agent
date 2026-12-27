"""Exercise Fleet response middleware with HTTP/1.1 title-case upstream headers.

Plain responses retain upstream metadata and length. The hub replaces the upstream
CORS fields with one allow-origin and one expose-headers field including ETag.
Streaming gzip removes the original length and decodes to the same bytes.
Already compressed responses pass through byte for byte without a second gzip layer.
"""

import gzip
import zlib
from pathlib import Path

import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer as LoopbackServer
from test_fleet_gateway import FleetHubEnv
from test_http_gzip import RawResponse, _wait_for_fleet_host, raw_get

from wing_probe import ProbeEnv


def _summary(response: RawResponse) -> str:
    # RawResponse.describe() includes all header values, and pytest can dump the body.
    return f"status={response.status} body={len(response.body)} B"


def _check_gzip(response: RawResponse, label: str) -> None:
    encodings = response.values("content-encoding")
    if response.status != 200 or encodings != ["gzip"]:
        pytest.fail(
            f"{label}: expected one gzip encoding, got {len(encodings)} fields, {_summary(response)}"
        )


@pytest.mark.asyncio
async def test_fleet_proxy_response_headers(tmp_path: Path) -> None:
    async with ProbeEnv(tmp_path / "remote") as remote:
        health = await raw_get(remote.gateway_url, "/api/health")
        if health.status != 200:
            pytest.fail(f"remote health: {_summary(health)}")

    data = b"Fleet response\n" * 200
    packed = gzip.compress(data)
    origin = "http://localhost:8100"
    metadata = {"Date": "Sun, 06 Nov 1994 08:49:37 GMT", "Server": "FleetOrigin/7.1"}

    async def report(_request: web.Request) -> web.Response:
        return web.Response(body=health.body, content_type="application/json")

    async def download(request: web.Request) -> web.Response:
        if request.path == "/packed":
            return web.Response(body=packed, headers={"Content-Encoding": "gzip"})
        response = web.Response(body=data, headers=metadata)
        if request.headers.get("Origin") == origin:
            response.headers["Vary"] = "Origin, Accept-Language"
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
        if plain.status != 200 or plain.body != data:
            pytest.fail(f"plain response mismatch: {_summary(plain)}")
        if plain.values("content-length") != [str(len(data))]:
            pytest.fail(f"expected one matching Content-Length: {_summary(plain)}")
        for name, value in metadata.items():
            # Count the upstream value only. The HTTP server may add its own defaults.
            if plain.values(name.lower()).count(value) != 1:
                pytest.fail(f"expected one upstream {name}: {_summary(plain)}")
        vary = {
            token.strip().lower()
            for field in plain.values("vary")
            for token in field.split(",")
        }
        missing = {"origin", "accept-language", "accept-encoding"} - vary
        if missing:
            pytest.fail(f"missing Vary tokens {sorted(missing)}: {_summary(plain)}")
        allowed = plain.values("access-control-allow-origin")
        if allowed != [origin]:
            pytest.fail(
                f"expected one matching allow-origin, got {len(allowed)}: {_summary(plain)}"
            )
        exposed = plain.values("access-control-expose-headers")
        if len(exposed) != 1 or "ETag" not in (
            t.strip() for t in exposed[0].split(",")
        ):
            pytest.fail(
                f"expected one expose-headers with ETag, got {len(exposed)}: {_summary(plain)}"
            )

        compressed = await raw_get(hub.gateway_url, path, accept_encoding="gzip")
        _check_gzip(compressed, "streaming")
        if compressed.header("content-length") is not None:
            pytest.fail(f"stale Content-Length after gzip: {_summary(compressed)}")
        try:
            decoded = gzip.decompress(compressed.body)
        except (gzip.BadGzipFile, EOFError, zlib.error):
            raise AssertionError(
                f"invalid gzip stream: {_summary(compressed)}"
            ) from None
        if decoded != data:
            pytest.fail(f"decoded body mismatch: {_summary(compressed)}")

        forwarded = await raw_get(
            hub.gateway_url, "/m/working/packed", accept_encoding="gzip"
        )
        _check_gzip(forwarded, "forwarded")
        if forwarded.body != packed:
            pytest.fail(f"precompressed body changed: {_summary(forwarded)}")
