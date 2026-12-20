from types import SimpleNamespace
from unittest.mock import AsyncMock

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient

from wing.gateway.routes.memory import router
from wing.memory.types import (
    MemoryTraceDisabled,
    MemoryTraceRepairInProgress,
    MemoryTraceRootMismatch,
    MemoryTraceSourceNotFound,
    MemoryTraceStateUnavailable,
    TraceRepairPlan,
    TraceRepairResult,
)

pytestmark = pytest.mark.asyncio


def _client(memory: SimpleNamespace) -> TestClient:
    app = FastAPI()
    app.state.server = SimpleNamespace(runtime=SimpleNamespace(memory=memory))
    app.include_router(router)
    return TestClient(app)


async def test_maintenance_route_reports_stable_errors_and_success_shapes() -> None:
    memory = SimpleNamespace(
        trace_status=AsyncMock(return_value=([], None)),
        repair_trace=AsyncMock(
            return_value=TraceRepairResult(
                plan=TraceRepairPlan(
                    history_root="/history",
                    session_id="s1",
                    trace_rows=1,
                    cursor_present=True,
                    action="reset_and_reindex",
                    requires_confirmation=False,
                ),
                executed=True,
                trace_rows_deleted=1,
                cursor_deleted=True,
                queued=True,
                source_exists=True,
            )
        ),
    )
    client = _client(memory)
    assert client.get("/api/memory/status?source=explicit").status_code == 400
    assert client.get("/api/memory/status?source=trace").status_code == 200
    assert (
        client.post(
            "/api/memory/trace/repair",
            json={"session_id": "s1", "confirm": True, "dry_run": False},
        ).status_code
        == 200
    )

    for error, status, code in (
        (MemoryTraceDisabled("disabled"), 409, "memory_trace_disabled"),
        (MemoryTraceRootMismatch("root"), 400, "memory_trace_root_mismatch"),
        (MemoryTraceSourceNotFound("missing"), 404, "memory_trace_source_not_found"),
        (MemoryTraceRepairInProgress("busy"), 503, "memory_trace_repair_busy"),
        (
            MemoryTraceStateUnavailable("scan"),
            503,
            "memory_trace_state_unavailable",
        ),
    ):
        memory.trace_status.side_effect = error
        response = client.get("/api/memory/status?source=trace")
        assert response.status_code == status
        assert response.json()["error"] == code
        memory.trace_status.side_effect = None
    memory.repair_trace.side_effect = MemoryTraceSourceNotFound("missing")
    response = client.post(
        "/api/memory/trace/repair",
        json={"session_id": "s1", "confirm": True, "dry_run": False},
    )
    assert response.status_code == 404
    assert response.json()["error"] == "memory_trace_source_not_found"
