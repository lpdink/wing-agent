"""Prometheus scrape shared by gateway scenarios."""

from __future__ import annotations

from collections.abc import Mapping

from wing_probe import DriverHttp
from wing_probe.metrics_text import MetricsText, parse

CONTENT_TYPE = "text/plain; version=0.0.4; charset=utf-8"


async def scrape_metrics(
    http: DriverHttp, *, headers: Mapping[str, str] | None = None
) -> MetricsText:
    call, body = await http.request_raw("GET", "/metrics", headers=headers)
    assert call.status == 200, call.render()
    assert call.response_headers.get("content-type") == CONTENT_TYPE, (
        call.response_headers
    )
    try:
        return parse(body.decode("utf-8"))
    except ValueError as exc:
        raise AssertionError(f"{call.render()}\n{exc}") from exc


def delta(before: MetricsText, after: MetricsText, name: str, **labels: str) -> float:
    """A lazy series can be absent before the action, but must exist afterwards."""
    initial = before.samples.get((name, tuple(sorted(labels.items()))))
    return after.value(name, **labels) - (initial.value if initial else 0)
