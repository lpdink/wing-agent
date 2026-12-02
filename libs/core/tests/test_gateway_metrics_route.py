"""Metrics exposition, collection boundaries and ASGI accounting."""

from __future__ import annotations

import asyncio
from pathlib import Path
from types import SimpleNamespace

import pytest
from fastapi.testclient import TestClient

from wing.config import get_config_path, reset_config
from wing.config.models import ApiKeyEntry, AuthConfig
from wing.db import close_database, database_path, database_ready
from wing.gateway import metrics as gateway_metrics
from wing.gateway.routes import metrics as metrics_route
from wing.gateway.server import GatewayServer
from wing.telemetry.registry import registry

LOOPBACK = ("127.0.0.1", 41000)


def _sample(body: str, selector: str) -> float:
    for line in body.splitlines():
        if line.startswith(selector + " "):
            return float(line.split(" ", 1)[1])
    return 0.0


def _counter(selector: str) -> float:
    return _sample(registry.render(), selector)


@pytest.fixture
def server():
    server = GatewayServer()
    assert not server.in_setup_mode
    return server


def _setup_server(host: str = "127.0.0.1") -> GatewayServer:
    reset_config()
    path = get_config_path()
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("providers: [", encoding="utf-8")
    server = GatewayServer(host=host)
    assert server.in_setup_mode
    return server


def test_scrape_contract_and_hot_toggle(server, _isolate_config):
    with TestClient(server._app) as client:
        scrape = client.get("/metrics")
        assert scrape.status_code == 200
        assert (
            scrape.headers["content-type"] == "text/plain; version=0.0.4; charset=utf-8"
        )
        assert "# TYPE wing_llm_calls_total counter\n" in scrape.text
        assert "\nwing_build_info{" in scrape.text
        assert "\nwing_process_open_fds " in scrape.text
        assert "\nwing_gateway_setup_mode 0\n" in scrape.text
        assert "/metrics" not in client.get("/openapi.json").json()["paths"]

        _isolate_config.gateway.metrics.enabled = False
        disabled = client.get("/metrics")
        missing = client.get("/missing")
        assert disabled.status_code == missing.status_code == 404
        assert (
            disabled.json()
            == missing.json()
            == {"error": "not_found", "detail": "Not Found"}
        )

        _isolate_config.gateway.metrics.enabled = True
        enabled = client.get("/metrics")
        assert enabled.status_code == 200
        assert _sample(enabled.text, "wing_metrics_scrape_duration_seconds") > 0


def test_scrape_follows_auth_and_does_not_allow_query_keys(server, _isolate_config):
    _isolate_config.gateway.auth = AuthConfig(
        enabled=True,
        keys=[ApiKeyEntry(key="admin"), ApiKeyEntry(key="tool", role="tool_runtime")],
    )
    client = TestClient(server._app)
    reasons = {
        'wing_auth_rejections_total{reason="missing_key"}': 2,
        'wing_auth_rejections_total{reason="invalid_key"}': 1,
        'wing_auth_rejections_total{reason="role_forbidden"}': 1,
    }
    before = {selector: _counter(selector) for selector in reasons}
    assert client.get("/metrics").status_code == 401
    assert client.get("/metrics?api_key=admin").status_code == 401
    assert (
        client.get("/metrics", headers={"Authorization": "Bearer wrong"}).status_code
        == 401
    )
    assert (
        client.get("/metrics", headers={"Authorization": "Bearer tool"}).status_code
        == 403
    )
    valid = client.get("/metrics", headers={"Authorization": "Bearer admin"})
    assert valid.status_code == 200
    for selector, delta in reasons.items():
        assert _sample(valid.text, selector) == before[selector] + delta


def test_setup_scrape_never_touches_runtime_config_or_sqlite(monkeypatch):
    server = _setup_server()
    touched = []

    def forbidden():
        touched.append(True)
        raise AssertionError("setup scrape must only read independent sources")

    monkeypatch.setattr(GatewayServer, "runtime", property(lambda _: forbidden()))
    monkeypatch.setattr(metrics_route, "get_config", forbidden)
    monkeypatch.setattr("wing.db.get_database", forbidden)
    response = TestClient(server._app, client=LOOPBACK).get("/metrics")
    assert response.status_code == 200
    assert "\nwing_gateway_setup_mode 1\n" in response.text
    assert "\nwing_db_ready 0\n" in response.text
    assert "\nwing_sessions_live{" not in response.text
    assert "\nwing_asks_open " not in response.text
    assert not touched


@pytest.mark.parametrize(
    ("host", "client_host", "reason"),
    [
        ("127.0.0.1", "192.0.2.10", "setup_non_loopback"),
        ("0.0.0.0", "127.0.0.1", "setup_non_loopback_bind"),
    ],
)
def test_setup_scrape_is_loopback_only(host, client_host, reason):
    server = _setup_server(host)
    client = TestClient(server._app, client=(client_host, 41000))
    selector = f'wing_auth_rejections_total{{reason="{reason}"}}'
    before = _counter(selector)
    assert client.get("/metrics").status_code == 403
    assert _counter(selector) == before + 1


def test_collector_failure_keeps_scrape_available(server, monkeypatch):
    def fail():
        raise RuntimeError("collector failed")

    selector = (
        'wing_metrics_collector_errors_total{collector="wing_host_memory_total_bytes"}'
    )
    before = _counter(selector)
    monkeypatch.setattr(gateway_metrics.process, "host_memory", fail)
    response = TestClient(server._app).get("/metrics")
    assert response.status_code == 200
    assert "\nwing_host_memory_total_bytes " not in response.text
    assert "\nwing_process_open_fds " in response.text
    assert _sample(response.text, selector) == before + 1


def test_scrape_reads_live_session_backlog_and_database_state(server, monkeypatch):
    def session(status: str, pending: set[str]) -> SimpleNamespace:
        return SimpleNamespace(
            status=status, agent=SimpleNamespace(pending_ask_ids=lambda: pending)
        )

    sessions = [session("idle", set()), session("waiting", {"a", "b"})]
    monkeypatch.setattr(server.runtime.sm, "iter_sessions", lambda: sessions)
    server._event_senders.update(
        {
            object(): SimpleNamespace(pending_bytes=120),
            object(): SimpleNamespace(pending_bytes=310),
        }
    )
    assert server.backlog_stats() == (430, 310)
    client = TestClient(server._app)
    assert database_ready()
    assert "wing_db_ready 1\n" in client.get("/metrics").text
    close_database()
    assert not database_ready()
    db_path = database_path()
    assert db_path == get_config_path().with_name("wing.db")
    db_path.write_bytes(b"db")
    Path(str(db_path) + "-wal").write_bytes(b"wal")

    response = client.get("/metrics")
    assert response.status_code == 200
    assert 'wing_sessions_live{status="idle"} 1\n' in response.text
    assert 'wing_sessions_live{status="working"} 0\n' in response.text
    assert 'wing_sessions_live{status="waiting"} 1\n' in response.text
    assert "wing_asks_open 2\n" in response.text
    assert "wing_ws_send_backlog_bytes 430\n" in response.text
    assert "wing_ws_send_backlog_max_bytes 310\n" in response.text
    assert "wing_db_ready 0\n" in response.text
    assert "wing_db_size_bytes 5\n" in response.text
    assert (
        _sample(response.text, "wing_process_start_time_seconds")
        == server.started_at.timestamp()
    )
    assert not database_ready()


def test_http_middleware_labels_templates_and_excludes_scrape_and_health(server):
    @server._app.get("/metrics-test/{item}")
    async def lookup(item: str):
        return {"item": item}

    @server._app.get("/metrics-test-failure")
    async def fail():
        raise RuntimeError("handler failed")

    client = TestClient(server._app, raise_server_exceptions=False)
    get_template = 'wing_http_requests_total{method="GET",route="/metrics-test/{item}",status="200"}'
    unknown_method = (
        'wing_http_requests_total{method="other",route="unmatched",status="404"}'
    )
    get_unmatched = (
        'wing_http_requests_total{method="GET",route="unmatched",status="404"}'
    )
    get_failure = 'wing_http_requests_total{method="GET",route="/metrics-test-failure",status="500"}'
    get_health = (
        'wing_http_requests_total{method="GET",route="/api/health",status="200"}'
    )
    get_scrape = 'wing_http_requests_total{method="GET",route="/metrics",status="200"}'
    template_count = (
        'wing_http_request_duration_seconds_count{route="/metrics-test/{item}"}'
    )
    before = {
        selector: _counter(selector)
        for selector in (
            get_template,
            unknown_method,
            get_unmatched,
            get_failure,
            get_health,
            get_scrape,
            template_count,
        )
    }

    assert client.get("/metrics-test/caller-value").status_code == 200
    assert client.request("CUSTOM", "/missing-custom").status_code == 404
    assert client.get("/missing-get").status_code == 404
    assert client.get("/metrics-test-failure").status_code == 500
    assert client.get("/api/health").status_code == 200
    scraped = client.get("/metrics")
    assert scraped.status_code == 200
    body = client.get("/metrics").text
    for selector, value in before.items():
        assert _sample(body, selector) == value + (0 if selector == get_scrape else 1)
    assert 'wing_http_request_duration_seconds_count{route="/api/health"}' not in body
    assert 'wing_http_request_duration_seconds_count{route="/metrics"}' not in body
    assert all(
        path not in body for path in ("caller-value", "missing-custom", "missing-get")
    )


@pytest.mark.asyncio
async def test_loop_lag_keeps_cadence_and_resets_max(monkeypatch):
    sampler = gateway_metrics.LoopLagSampler()
    times = iter([0.0, 0.0, 3.25, 3.25, 4.125, 4.125])
    delays = []

    async def sleep(delay):
        delays.append(delay)
        if len(delays) == 3:
            raise asyncio.CancelledError

    with monkeypatch.context() as patches:
        patches.setattr(
            gateway_metrics.asyncio,
            "get_running_loop",
            lambda: SimpleNamespace(time=lambda: next(times)),
        )
        patches.setattr(gateway_metrics.asyncio, "sleep", sleep)
        with pytest.raises(asyncio.CancelledError):
            await sampler._run()

    assert delays == [1.0, 0.75, 0.875]
    assert sampler.last == 0.125
    assert sampler.take_max() == 2.25
    assert sampler.take_max() == 0.0
    sampler.start()
    task = sampler._task
    sampler.start()
    assert sampler._task is task and task is not None
    await sampler.stop()
    await sampler.stop()
    assert task.cancelled()
