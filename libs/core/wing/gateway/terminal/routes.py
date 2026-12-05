"""HTTP lifecycle and binary PTY WebSocket."""

from __future__ import annotations

import asyncio
import json
import re
from collections.abc import Callable, Coroutine
from contextlib import suppress
from datetime import datetime
from pathlib import Path
from typing import Annotated, Any, Literal, TypeGuard, cast
from urllib.parse import urlsplit

from anyio import CancelScope
from fastapi import (
    APIRouter,
    HTTPException,
    Request,
    Response,
    WebSocket,
    WebSocketDisconnect,
)
from fastapi.exceptions import RequestValidationError
from fastapi.routing import APIRoute
from pydantic import BaseModel, Field
from starlette.websockets import WebSocketState

from wing.common.utils import validate_session_id
from wing.gateway.auth import ROLE_TOOL_RUNTIME, extract_key_from_ws
from wing.gateway.routes._common import get_server, missing_session

from .service import ExitStatus, Terminal, TerminalLimitError, TerminalService, Viewer

TERMINAL_ID = re.compile(r"t-[0-9a-f]{8}")
Dimension = Annotated[int, Field(strict=True, ge=1, le=500)]


class TerminalCreateRoute(APIRoute):
    def get_route_handler(self) -> Callable[[Request], Coroutine[Any, Any, Response]]:
        handler = super().get_route_handler()

        async def handle(request: Request) -> Response:
            try:
                return await handler(request)
            except RequestValidationError as exc:
                if any(
                    e["loc"] in (("body", "cols"), ("body", "rows"))
                    or (e["loc"] == ("body",) and e["type"] == "missing")
                    for e in exc.errors()
                ):
                    raise HTTPException(
                        400, "cols and rows must be integers in 1..500"
                    ) from exc
                raise

        return handle


router = APIRouter(tags=["terminal"])


class TerminalInfo(BaseModel):
    id: str
    title: str
    cwd: str
    shell: str
    pid: int
    cols: int
    rows: int
    created_at: datetime
    alive: bool
    exit: ExitStatus | None


class TerminalListResponse(BaseModel):
    terminals: list[TerminalInfo]


class TerminalCreateRequest(BaseModel):
    cols: Dimension
    rows: Dimension
    cwd: str | None = None
    session_id: str | None = None
    shell: str | None = None


class TerminalCreateResponse(BaseModel):
    terminal: TerminalInfo


class TerminalCloseRequest(BaseModel):
    id: str


class TerminalCloseResponse(BaseModel):
    ok: Literal[True] = True
    closed: bool


@router.get("/api/terminal/list", response_model=TerminalListResponse)
async def list_terminals(request: Request) -> TerminalListResponse:
    service = cast(TerminalService, request.app.state.terminals)
    return TerminalListResponse(
        terminals=[_info(terminal) for terminal in service.terminals.values()]
    )


async def create_terminal(
    body: TerminalCreateRequest, request: Request
) -> TerminalCreateResponse:
    service = cast(TerminalService, request.app.state.terminals)
    cwd = body.cwd
    try:
        if body.session_id is not None:
            validate_session_id(body.session_id, field="session_id")
            server = get_server(request)
            workspace = server.runtime.sm.read_session_workspace(body.session_id)
            if workspace is None:
                raise missing_session(server, body.session_id)
            if cwd is None:
                cwd = workspace
        if cwd == "":
            raise ValueError("cwd must be a directory")
        directory = (
            Path(cwd).expanduser().absolute() if cwd is not None else Path.home()
        )
        if not directory.is_dir():
            raise ValueError(f"cwd is not a directory: {directory}")
        terminal = await service.create(
            cwd=str(directory),
            shell=body.shell,
            session_id=body.session_id,
            cols=body.cols,
            rows=body.rows,
        )
    except TerminalLimitError as exc:
        raise HTTPException(409, "terminal limit reached") from exc
    except (OSError, ValueError) as exc:
        raise HTTPException(400, str(exc)) from exc
    return TerminalCreateResponse(terminal=_info(terminal))


router.add_api_route(
    "/api/terminal/create",
    create_terminal,
    methods=["POST"],
    response_model=TerminalCreateResponse,
    route_class_override=TerminalCreateRoute,
)


@router.post("/api/terminal/close", response_model=TerminalCloseResponse)
async def close_terminal(
    body: TerminalCloseRequest, request: Request
) -> TerminalCloseResponse:
    if TERMINAL_ID.fullmatch(body.id) is None:
        raise HTTPException(400, "invalid terminal id")
    service = cast(TerminalService, request.app.state.terminals)
    return TerminalCloseResponse(closed=await service.close(body.id))


@router.websocket("/ws/term")
async def handle_terminal_ws(ws: WebSocket) -> None:
    server = ws.app.state.server
    if server.in_setup_mode:
        await ws.close(1013, "setup_mode")
        return
    auth = server.auth_config
    if auth.enabled:
        key = extract_key_from_ws(ws)
        role = auth.verify(key) if key is not None else None
        if role is None or role == ROLE_TOOL_RUNTIME:
            await ws.close(4001, "Unauthorized")
            return
    if not _allowed_origin(ws):
        await ws.close(4003, "Origin forbidden")
        return

    await ws.accept()
    service = cast(TerminalService, ws.app.state.terminals)
    id = ws.query_params.get("id", "")
    terminal = service.terminals.get(id) if TERMINAL_ID.fullmatch(id) else None
    if terminal is None:
        await ws.close(4004, "terminal not found")
        return
    cols = _query_dimension(ws.query_params.get("cols", ""))
    rows = _query_dimension(ws.query_params.get("rows", ""))
    if cols is None or rows is None:
        await ws.close(4008, "invalid terminal size")
        return

    viewer = Viewer(ws)
    receiver = None
    try:
        with CancelScope(shield=True):
            output = await terminal.attach(viewer, cols, rows)
        if output is None:
            viewer.close = (4004, "terminal not found")
        else:
            receiver = asyncio.create_task(_receive(terminal, viewer))
            done, _ = await asyncio.wait(
                (output, receiver), return_when=asyncio.FIRST_COMPLETED
            )
            for task in done:
                if not task.cancelled():
                    task.result()
    finally:
        with CancelScope(shield=True):
            if receiver is not None:
                receiver.cancel()
                await asyncio.gather(receiver, return_exceptions=True)
            await terminal.detach(viewer)
            if ws.client_state is WebSocketState.CONNECTED:
                with suppress(WebSocketDisconnect, OSError):
                    await ws.close(*viewer.close)


async def _receive(terminal: Terminal, viewer: Viewer) -> None:
    while True:
        message = await viewer.ws.receive()
        if message["type"] == "websocket.disconnect":
            return
        if (data := message.get("bytes")) is not None:
            await terminal.input(viewer, data)
            continue
        try:
            control = json.loads(message["text"])
        except (KeyError, ValueError, RecursionError):
            continue
        if not isinstance(control, dict) or control.get("type") != "resize":
            continue
        cols, rows = control.get("cols"), control.get("rows")
        if not _valid_dimension(cols) or not _valid_dimension(rows):
            if viewer.close[0] == 1000:
                viewer.close = (4008, "invalid terminal size")
            return
        terminal.resize(viewer, cols, rows)


LOOPBACK = frozenset({"localhost", "127.0.0.1", "::1"})


def _allowed_origin(ws: WebSocket) -> bool:
    """Allow loopback, or an Origin whose host:port equals the `Host` header.

    This is a same-origin convenience for LAN / VPN reverse proxies, **not** a
    DNS-rebinding defence: a rebinding page makes the browser send a matching
    `Origin` *and* a matching `Host`, so the comparison cannot tell it apart.
    Terminal execution authority comes from the gateway's admin auth or from
    access control at the deployment edge — never from this check.
    """
    origin = ws.headers.get("origin")
    if origin is None:
        return True
    try:
        url = urlsplit(origin)
        if (
            not url.hostname
            or url.username is not None
            or url.path
            or url.query
            or url.fragment
            or url.scheme not in {"http", "https"}
        ):
            return False
        if url.hostname in LOOPBACK:
            return True
        host = urlsplit(f"{url.scheme}://{ws.headers.get('host', '')}")
        return url.hostname == host.hostname and url.port == host.port
    except ValueError:
        return False


def _valid_dimension(value: object) -> TypeGuard[int]:
    return type(value) is int and 1 <= value <= 500


def _query_dimension(value: str) -> int | None:
    if re.fullmatch(r"[0-9]{1,3}", value):
        size = int(value)
        if _valid_dimension(size):
            return size
    return None


def _info(terminal: Terminal) -> TerminalInfo:
    return TerminalInfo.model_validate(terminal, from_attributes=True)
