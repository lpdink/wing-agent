"""GET /metrics in Prometheus text format 0.0.4."""

from fastapi import APIRouter, HTTPException, Request, Response

from wing.config import get_config
from wing.gateway import metrics as gateway_metrics
from wing.gateway.routes._common import get_server

router = APIRouter()


@router.get(gateway_metrics.METRICS_PATH, include_in_schema=False)
async def metrics(request: Request) -> Response:
    server = get_server(request)
    if not server.in_setup_mode and not get_config().gateway.metrics.enabled:
        raise HTTPException(status_code=404)

    body = gateway_metrics.render(
        server, request.app.state.terminals, request.app.state.loop_lag_sampler
    )
    return Response(body, media_type="text/plain; version=0.0.4; charset=utf-8")
