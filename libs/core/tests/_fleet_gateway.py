"""Subprocess entry point for the fleet probe's hub and instrumented remote."""

from __future__ import annotations

import asyncio
import json
import os
from collections.abc import AsyncIterator
from dataclasses import dataclass, field
from pathlib import Path

import httpx
from fastapi import Request, WebSocket
from starlette.responses import Response, StreamingResponse
from starlette.routing import Route, WebSocketRoute

from wing.config.boot import BootResult
from wing.gateway import cli
from wing.gateway.fleet import supervisor as fleet_supervisor
from wing.gateway.fleet.ssh_config import HostSpec
from wing.gateway.fleet.supervisor import FleetSupervisor
from wing.gateway.routes.ws import handle_ws
from wing.gateway.server import GatewayServer


@dataclass
class DirectTunnel:
    port: int
    closed: asyncio.Event = field(default_factory=asyncio.Event)

    async def wait(self) -> None:
        await self.closed.wait()

    async def aclose(self) -> None:
        self.closed.set()


async def _direct(host: HostSpec, _timeout: float) -> DirectTunnel:
    return DirectTunnel(host.port)


async def _inspect(request: Request) -> Response:
    result = {
        "method": request.method,
        "raw_path": request.scope["raw_path"].decode("ascii"),
        "query": request.scope["query_string"].decode("ascii"),
        "body": (await request.body()).hex(),
        "client_id": request.headers.get("x-client-id"),
        "type": request.headers.get("content-type"),
        "hop": request.headers.get("x-hop"),
    }
    response = Response(
        json.dumps(result), status_code=207, media_type="application/json"
    )
    response.headers.append("set-cookie", "one=1")
    response.headers.append("set-cookie", "two=2")
    response.headers["Connection"] = "X-Strip"
    response.headers["X-Strip"] = "hop-by-hop"
    return response


async def _stream(request: Request) -> StreamingResponse:
    body = bytearray()
    async for chunk in request.stream():
        body.extend(chunk)
        if chunk:
            Path("request-received").write_bytes(body)

    async def respond() -> AsyncIterator[bytes]:
        yield bytes(body)
        async with asyncio.timeout(8):
            while not Path("release-response").is_file():
                await asyncio.sleep(0.01)
        yield b"\x00\xffsecond"

    return StreamingResponse(respond(), media_type="application/octet-stream")


async def _redirect(request: Request) -> Response:
    return Response(status_code=307, headers={"Location": request.query_params["to"]})


async def _wait_headers(request: Request) -> Response:
    Path("waiting-for-headers").write_bytes(b"ready")
    async with asyncio.timeout(8):
        while (await request.receive())["type"] != "http.disconnect":
            pass
    Path("upstream-disconnected").write_bytes(b"closed")
    return Response(status_code=499)


async def _ws(ws: WebSocket) -> None:
    if "fleet_echo" not in ws.query_params:
        await handle_ws(ws)
        return
    await ws.accept()
    await ws.send_text(' {"type":"_chunk","seq":0,"data":"雪"} ')
    await ws.send_text('{"type":"_chunk","seq":1,"data":"\\u0000"}\n')
    await ws.send_text(await ws.receive_text())
    if ws.query_params["fleet_echo"] == "upstream-close":
        await ws.close(4131, "remote gone 雪")
    else:
        disconnect = await ws.receive()
        Path("ws-close.json").write_text(
            json.dumps([disconnect["code"], disconnect["reason"]])
        )


class _ProbeGateway(GatewayServer):
    def __init__(self, host: str, port: int, *, boot: BootResult) -> None:
        ssh_config = os.environ.get("WING_PROBE_FLEET_SSH_CONFIG")
        fleet = FleetSupervisor(
            tunnel_factory=_direct,
            ssh_config=Path(ssh_config)
            if ssh_config
            else Path.cwd() / "empty-ssh-config",
        )
        if ssh_config:
            fleet_supervisor._PROXY_LIMITS = httpx.Limits(max_connections=1)
        super().__init__(host, port, boot=boot, fleet=fleet)
        if not ssh_config:
            self._app.router.routes[:0] = [
                Route(
                    "/probe/inspect/{rest:path}",
                    _inspect,
                    methods=[
                        "GET",
                        "POST",
                        "PUT",
                        "PATCH",
                        "DELETE",
                        "OPTIONS",
                        "TRACE",
                        "REPORT",
                    ],
                ),
                Route("/probe/stream", _stream, methods=["POST"]),
                Route("/probe/wait-headers", _wait_headers),
                Route("/probe/redirect", _redirect),
                WebSocketRoute("/ws", _ws),
                WebSocketRoute("/ws/future", _ws),
            ]


if __name__ == "__main__":
    setattr(cli, "GatewayServer", _ProbeGateway)
    cli.main()
