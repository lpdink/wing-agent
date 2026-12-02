"""GET /metrics in Prometheus text format 0.0.4."""

from time import monotonic

from fastapi import APIRouter, HTTPException, Request, Response

from wing.config import get_config
from wing.gateway.metrics import METRICS_PATH, scrape_duration
from wing.gateway.routes._common import get_server
from wing.telemetry.registry import registry

router = APIRouter()


@router.get(METRICS_PATH, include_in_schema=False)
async def metrics(request: Request) -> Response:
    server = get_server(request)
    if not server.in_setup_mode and not get_config().gateway.metrics.enabled:
        raise HTTPException(status_code=404)

    started = monotonic()
    body = registry.render()
    scrape_duration.set(monotonic() - started)
    return Response(body, media_type="text/plain; version=0.0.4; charset=utf-8")
