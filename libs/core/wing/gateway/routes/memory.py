"""Shared memory HTTP endpoints."""

from __future__ import annotations

import re
from collections.abc import Awaitable
from dataclasses import asdict
from typing import Annotated, Any, cast

from fastapi import APIRouter, Query, Request
from pydantic import BeforeValidator
from starlette.responses import JSONResponse

from wing.gateway.protocol import ErrorResponse, error_response
from wing.gateway.protocol.memory import (
    MemoryCreateRequest,
    MemoryDeleteResponse,
    MemoryListRequest,
    MemorySearchRequest,
    MemoryTraceRepairRequest,
    MemoryUpdateRequest,
    TraceRepairResponse,
    TraceSourceStatusResponse,
    TraceStatusResponse,
)
from wing.memory.types import (
    BrowseOptions,
    Detail,
    InvalidMemory,
    MemoryBusy,
    MemoryNotFound,
    MemorySchemaError,
    MemoryTraceDisabled,
    MemoryTraceReadOnly,
    MemoryTraceRepairInProgress,
    MemoryTraceRootMismatch,
    MemoryTraceSourceNotFound,
    MemoryTraceStateUnavailable,
    MemoryUnavailable,
    MemoryWriteUnconfirmed,
    Page,
    PatchOptions,
    Receipt,
)

from ._common import get_server

router = APIRouter(
    prefix="/api/memory",
    tags=["memory"],
    responses={
        status: {"model": ErrorResponse} for status in (400, 401, 403, 422, 503, 504)
    },
)
_NOT_FOUND: dict[int | str, dict[str, Any]] = {404: {"model": ErrorResponse}}
_MUTATION_ERRORS: dict[int | str, dict[str, Any]] = {
    **_NOT_FOUND,
    409: {"model": ErrorResponse},
}
_MAINTENANCE_ERRORS: dict[int | str, dict[str, Any]] = {
    400: {"model": ErrorResponse},
    404: {"model": ErrorResponse},
    409: {"model": ErrorResponse},
    503: {"model": ErrorResponse},
}


def _decimal_id(value: str) -> str:
    if re.fullmatch(r"-?[0-9]+", value) is None:
        raise ValueError("use a decimal integer memory ID")
    return value


MemoryId = Annotated[int, BeforeValidator(_decimal_id)]


async def _run[T](call: Awaitable[T]) -> T | JSONResponse:
    try:
        return await call
    except InvalidMemory as exc:
        return error_response(400, str(exc))
    except MemoryNotFound as exc:
        return error_response(404, str(exc))
    except MemoryTraceReadOnly as exc:
        return error_response(409, str(exc), error="memory_trace_read_only")
    except MemoryTraceDisabled as exc:
        return error_response(409, str(exc), error="memory_trace_disabled")
    except MemoryTraceRootMismatch as exc:
        return error_response(400, str(exc), error="memory_trace_root_mismatch")
    except MemoryTraceSourceNotFound as exc:
        return error_response(404, str(exc), error="memory_trace_source_not_found")
    except MemoryTraceRepairInProgress as exc:
        return error_response(503, str(exc), error="memory_trace_repair_busy")
    except MemoryTraceStateUnavailable as exc:
        return error_response(503, str(exc), error="memory_trace_state_unavailable")
    except MemoryBusy as exc:
        return error_response(503, str(exc), error="memory_busy")
    except MemorySchemaError as exc:
        return error_response(503, str(exc), error="memory_schema_error")
    except MemoryWriteUnconfirmed as exc:
        return error_response(503, str(exc), error="memory_write_unconfirmed")
    except MemoryUnavailable:
        return error_response(503, "Memory storage is unavailable.")
    except TimeoutError as exc:
        return error_response(504, str(exc))


@router.post(
    "",
    status_code=201,
    response_model=Receipt,
    response_model_exclude_none=True,
    summary="新建一条笔记",
)
async def create_memory(
    body: MemoryCreateRequest, request: Request
) -> Receipt | JSONResponse:
    memory = get_server(request).runtime.memory
    return await _run(
        memory.create(summary=body.summary, content=body.content, origin=body.origin)
    )


@router.post(
    "/list",
    response_model=Page,
    response_model_exclude_none=True,
    summary="按时间列出记忆摘要",
)
async def list_memory(body: MemoryListRequest, request: Request) -> Page | JSONResponse:
    memory = get_server(request).runtime.memory
    return await _run(
        memory.browse(**cast(BrowseOptions, body.model_dump(exclude_unset=True)))
    )


@router.post(
    "/search",
    response_model=Page,
    response_model_exclude_none=True,
    summary="按关键词搜索记忆摘要",
)
async def search_memory(
    body: MemorySearchRequest, request: Request
) -> Page | JSONResponse:
    memory = get_server(request).runtime.memory
    return await _run(
        memory.browse(**cast(BrowseOptions, body.model_dump(exclude_unset=True)))
    )


@router.get(
    "/status",
    response_model=TraceStatusResponse,
    response_model_exclude_none=True,
    responses=_MAINTENANCE_ERRORS,
    summary="检查 trace 记忆投影状态",
)
async def trace_status(
    request: Request,
    source: str = Query(default="trace"),
    session_id: str | None = None,
    after: str = "",
    limit: int = Query(default=100, ge=1, le=100),
) -> TraceStatusResponse | JSONResponse:
    if source != "trace":
        return error_response(400, "Only the trace memory source is supported.")
    memory = get_server(request).runtime.memory
    result = await _run(
        memory.trace_status(session_id=session_id, after=after, limit=limit)
    )
    if isinstance(result, JSONResponse):
        return result
    source_statuses, next_session_id = result
    statuses = [
        TraceSourceStatusResponse.model_validate(asdict(status))
        for status in source_statuses
    ]
    return TraceStatusResponse(items=statuses, next_session_id=next_session_id)


@router.post(
    "/trace/repair",
    response_model=TraceRepairResponse,
    response_model_exclude_none=True,
    responses=_MAINTENANCE_ERRORS,
    summary="预览或确认重建一个 trace 来源",
)
async def repair_trace(
    body: MemoryTraceRepairRequest, request: Request
) -> TraceRepairResponse | JSONResponse:
    memory = get_server(request).runtime.memory
    result = await _run(
        memory.repair_trace(
            history_root=body.history_root,
            session_id=body.session_id,
            confirm=body.confirm,
            dry_run=body.dry_run,
        )
    )
    if isinstance(result, JSONResponse):
        return result
    return TraceRepairResponse(
        **asdict(result.plan),
        executed=result.executed,
        trace_rows_deleted=result.trace_rows_deleted,
        cursor_deleted=result.cursor_deleted,
        queued=result.queued,
        source_exists=result.source_exists,
    )


@router.get(
    "/{id}",
    response_model=Detail,
    response_model_exclude_none=True,
    responses=_NOT_FOUND,
    summary="按 ID 读取完整记忆",
)
async def get_memory(id: MemoryId, request: Request) -> Detail | JSONResponse:
    return await _run(get_server(request).runtime.memory.get(id))


@router.patch(
    "/{id}",
    response_model=Receipt,
    response_model_exclude_none=True,
    responses=_MUTATION_ERRORS,
    summary="按 ID 编辑一条笔记",
)
async def update_memory(
    body: MemoryUpdateRequest, id: MemoryId, request: Request
) -> Receipt | JSONResponse:
    memory = get_server(request).runtime.memory
    changes = cast(PatchOptions, body.model_dump(exclude_unset=True))
    return await _run(memory.update(id, **changes))


@router.delete(
    "/{id}",
    response_model=MemoryDeleteResponse,
    responses=_MUTATION_ERRORS,
    summary="按 ID 删除一条笔记",
)
async def delete_memory(
    id: MemoryId, request: Request
) -> MemoryDeleteResponse | JSONResponse:
    deleted = await _run(get_server(request).runtime.memory.delete(id))
    if isinstance(deleted, JSONResponse):
        return deleted
    return MemoryDeleteResponse(id=deleted)
