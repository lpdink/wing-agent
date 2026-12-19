"""Shared memory HTTP endpoints."""

from __future__ import annotations

from fastapi import APIRouter, HTTPException, Request
from starlette.responses import JSONResponse

from wing.gateway.protocol import ErrorResponse, error_response
from wing.gateway.protocol.memory import MemoryQueryRequest, MemorySaveRequest
from wing.memory.types import (
    InvalidMemory,
    MemoryBusy,
    MemoryNotFound,
    MemoryUnavailable,
    QueryResult,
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


@router.post(
    "/save",
    response_model=Receipt,
    response_model_exclude_none=True,
    summary="保存一条记忆",
)
async def save_memory(
    body: MemorySaveRequest, request: Request
) -> Receipt | JSONResponse:
    memory = get_server(request).runtime.memory
    try:
        return await memory.save_explicit(
            summary=body.summary, content=body.content, origin=body.origin
        )
    except InvalidMemory as exc:
        raise HTTPException(400, str(exc)) from None
    except MemoryBusy as exc:
        return error_response(503, str(exc), error="memory_busy")
    except MemoryUnavailable:
        raise HTTPException(503, "Memory storage unavailable.") from None
    except TimeoutError:
        raise HTTPException(
            504,
            "Memory save timed out. The record may have been saved. "
            "Search by keyword before retrying.",
        ) from None


@router.post(
    "/query",
    response_model=QueryResult,
    response_model_exclude_none=True,
    responses={404: {"model": ErrorResponse}},
    summary="搜索记忆或按 ID 读取正文",
)
async def query_memory(
    body: MemoryQueryRequest, request: Request
) -> QueryResult | JSONResponse:
    memory = get_server(request).runtime.memory
    try:
        return await memory.query(text=body.text, id=body.id, limit=body.limit)
    except InvalidMemory as exc:
        raise HTTPException(400, str(exc)) from None
    except MemoryNotFound:
        raise HTTPException(404, "Memory not found.") from None
    except MemoryBusy as exc:
        return error_response(503, str(exc), error="memory_busy")
    except MemoryUnavailable:
        raise HTTPException(503, "Memory storage unavailable.") from None
    except TimeoutError:
        raise HTTPException(504, "Memory query timed out.") from None
