"""Metrics exposition, collection boundaries and ASGI accounting."""

from __future__ import annotations

import asyncio
from types import SimpleNamespace

import pytest
from fastapi.testclient import TestClient

from wing.config import get_config_path, reset_config
from wing.config.models import ApiKeyEntry, AuthConfig
from wing.db import close_database, database_path, database_ready, get_database
from wing.db.maintenance import reclaim_free_pages
from wing.gateway import metrics as gateway_metrics
from wing.gateway.routes import metrics as metrics_route
from wing.gateway.server import GatewayServer
from wing.telemetry.registry import Registry, registry

LOOPBACK = ("127.0.0.1", 41000)


def _sample(body: str, selector: str) -> float:
    for line in body.splitlines():
        if line.startswith(selector + " "):
            return float(line.split(" ", 1)[1])
    return 0.0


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
    initial = client.get("/metrics", headers={"Authorization": "Bearer admin"})
    assert initial.status_code == 200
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
        assert _sample(valid.text, selector) == _sample(initial.text, selector) + delta


def test_setup_scrape_never_touches_runtime_config_or_sqlite(monkeypatch):
    server = _setup_server()
    client = TestClient(server._app, client=LOOPBACK)
    initial = client.get("/metrics")
    assert initial.status_code == 200
    assert "\nwing_gateway_setup_mode 1\n" in initial.text
    assert "\nwing_db_ready 0\n" in initial.text

    config_path = get_config_path()
    config_path.write_text(
        "providers: [{name: local, base_url: 'http://127.0.0.1:1/v1', "
        "api_key: test, models: [{name: m}]}]\n"
        "agents: [{name: default, model: m}]\n",
        encoding="utf-8",
    )
    other = GatewayServer()
    assert not other.in_setup_mode
    assert other._app.state.loop_lag_sampler is not server._app.state.loop_lag_sampler
    other._app.state.terminals.terminals["another"] = object()
    touched = []

    def forbidden():
        touched.append(True)
        raise AssertionError("setup scrape must only read independent sources")

    monkeypatch.setattr(GatewayServer, "runtime", property(lambda _: forbidden()))
    monkeypatch.setattr(metrics_route, "get_config", forbidden)
    monkeypatch.setattr("wing.db.get_database", forbidden)
    response = client.get("/metrics")
    assert response.status_code == 200
    assert "\nwing_gateway_setup_mode 1\n" in response.text
    assert (
        "\nwing_db_ready 1\n" in response.text
    )  # The operational app opened the process DB.
    assert "\nwing_terminals 0\n" in response.text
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
    scrape = TestClient(_setup_server()._app, client=LOOPBACK)
    before = scrape.get("/metrics")
    assert before.status_code == 200
    assert client.get("/metrics").status_code == 403
    after = scrape.get("/metrics")
    assert after.status_code == 200
    assert _sample(after.text, selector) == _sample(before.text, selector) + 1


def test_unbound_registry_render_skips_gateway_readouts(server, monkeypatch):
    touched = []

    def forbidden(*_args):
        touched.append(True)
        raise AssertionError("gateway readouts require a bound scrape")

    monkeypatch.setattr(server, "backlog_stats", forbidden)
    monkeypatch.setattr(server.runtime.sm, "iter_sessions", forbidden)
    monkeypatch.setattr(gateway_metrics, "database_path", forbidden)
    monkeypatch.setattr(gateway_metrics.pool, "inflight", forbidden)
    monkeypatch.setattr(gateway_metrics.process, "host_memory", forbidden)
    monkeypatch.setattr(gateway_metrics.process, "disk_usage", forbidden)

    text = registry.render()
    assert "\nwing_build_info{" in text
    for sample in (
        "wing_gateway_setup_mode ",
        "wing_terminals ",
        "wing_sessions_live{",
        "wing_process_open_fds ",
        "wing_db_size_bytes ",
        "wing_db_free_bytes ",
        "wing_provider_inflight{",
    ):
        assert f"\n{sample}" not in text
    assert not touched


def test_collector_failure_keeps_scrape_available(server, monkeypatch):
    def fail():
        raise RuntimeError("collector failed")

    isolated = Registry()
    isolated.gauge("wing_test_failed", "Failing readout", read=fail)
    isolated.gauge("wing_test_healthy", "Healthy readout", read=lambda: 42)
    monkeypatch.setattr(gateway_metrics, "registry", isolated)
    response = TestClient(server._app).get("/metrics")
    assert response.status_code == 200
    assert "\nwing_test_failed " not in response.text
    assert "\nwing_test_healthy 42\n" in response.text
    assert (
        '\nwing_metrics_collector_errors_total{collector="wing_test_failed"} 1\n'
        in response.text
    )
    assert response.text.count("\nwing_metrics_collector_errors_total{") == 1


def test_scalar_overflow_keeps_scrape_available(server, monkeypatch):
    isolated = Registry()
    counter = isolated.counter("wing_test_positive_total", "Positive accumulation")
    gauge = isolated.gauge("wing_test_negative", "Negative accumulation")
    isolated.gauge("wing_test_healthy", "Healthy readout").set(7)
    monkeypatch.setattr(gateway_metrics, "registry", isolated)
    client = TestClient(server._app, raise_server_exceptions=False)
    magnitude = 2**1023

    counter.inc(magnitude)
    gauge.add(-magnitude)
    finite = client.get("/metrics")
    assert finite.status_code == 200
    assert _sample(finite.text, "wing_test_positive_total") == magnitude
    assert _sample(finite.text, "wing_test_negative") == -magnitude

    counter.inc(magnitude)
    gauge.add(-magnitude)
    for _ in range(2):
        response = client.get("/metrics")
        assert response.status_code == 200
        assert "\nwing_test_positive_total +Inf\n" in response.text
        assert "\nwing_test_negative -Inf\n" in response.text
        assert "\nwing_test_healthy 7\n" in response.text

    gauge.add(magnitude)
    recovered = client.get("/metrics")
    assert recovered.status_code == 200
    assert _sample(recovered.text, "wing_test_negative") == -magnitude
    assert "\nwing_test_positive_total +Inf\n" in recovered.text
    assert "\nwing_test_healthy 7\n" in recovered.text


def test_unavailable_host_readings_omit_samples_without_collector_errors(
    server, monkeypatch
):
    process = gateway_metrics.process
    monkeypatch.setattr(process, "sys", SimpleNamespace(platform="darwin"))
    calls = []

    def fail_sysctl(name, *_args):
        calls.append(name)
        return -1

    client = TestClient(server._app)
    initial = client.get("/metrics")
    assert initial.status_code == 200
    monkeypatch.setattr(process, "_sysctlbyname", lambda: fail_sysctl)
    response = client.get("/metrics")
    assert response.status_code == 200
    assert "\nwing_process_threads " in response.text
    for metric in (
        "wing_host_memory_total_bytes",
        "wing_host_memory_available_bytes",
        "wing_host_swap_total_bytes",
        "wing_host_swap_used_bytes",
    ):
        selector = f'wing_metrics_collector_errors_total{{collector="{metric}"}}'
        assert f"\n{metric} " not in response.text
        assert _sample(response.text, selector) == _sample(initial.text, selector)
    assert calls == [b"hw.memsize", b"vm.swapusage"]


def test_shared_reader_exception_counts_for_each_family(server, monkeypatch):
    calls = 0

    def fail():
        nonlocal calls
        calls += 1
        raise OSError("host memory read failed")

    client = TestClient(server._app)
    initial = client.get("/metrics")
    assert initial.status_code == 200

    monkeypatch.setattr(gateway_metrics.process, "host_memory", fail)
    response = client.get("/metrics")
    assert response.status_code == 200
    assert "\nwing_process_threads " in response.text
    for metric in ("wing_host_memory_total_bytes", "wing_host_memory_available_bytes"):
        selector = f'wing_metrics_collector_errors_total{{collector="{metric}"}}'
        assert f"\n{metric} " not in response.text
        assert _sample(response.text, selector) == _sample(initial.text, selector) + 1
    assert calls == 1


def test_resource_gauges_use_one_fresh_snapshot_per_scrape(server, monkeypatch):
    readings = [
        ("host_swap", iter([{"total": 100, "used": 90}, {"total": 200, "used": 150}])),
        ("host_memory", iter([{"total": 100}, {"total": 200, "available": 180}])),
        ("disk_usage", iter([(100, 90), (200, 150)])),
    ]
    with monkeypatch.context() as patches:
        for name, values in readings:
            patches.setattr(
                gateway_metrics.process, name, lambda *_, values=values: next(values)
            )
        client = TestClient(server._app)
        first = client.get("/metrics")
        second = client.get("/metrics")
    for response, total, used in ((first, 100, 90), (second, 200, 150)):
        assert response.status_code == 200
        assert f"\nwing_host_swap_total_bytes {total}\n" in response.text
        assert f"\nwing_host_swap_used_bytes {used}\n" in response.text
        assert f"\nwing_home_disk_total_bytes {total}\n" in response.text
        assert f"\nwing_home_disk_free_bytes {used}\n" in response.text
        assert f"\nwing_host_memory_total_bytes {total}\n" in response.text
    assert "\nwing_host_memory_available_bytes " not in first.text
    assert "\nwing_host_memory_available_bytes 180\n" in second.text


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
    wal_path = db_path.with_name(db_path.name + "-wal")
    wal_path.write_bytes(b"wal")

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
    assert "\nwing_db_free_bytes " not in response.text  # 库没开就不为一次 scrape 去开
    assert (
        _sample(response.text, "wing_process_start_time_seconds")
        == server.started_at.timestamp()
    )
    assert not database_ready()

    wal_path.unlink()
    wal_path.mkdir()
    response = client.get("/metrics")
    assert response.status_code == 200
    assert "wing_db_size_bytes 2\n" in response.text


def test_scrape_reports_free_pages_held_inside_the_database(server):
    """``wing_db_free_bytes`` = freelist_count × page_size：空洞看得见，回收后归零。"""
    db = get_database()
    assert db.ready
    assert db.execute("CREATE TABLE bloat (payload BLOB)")
    assert db.executemany(
        "INSERT INTO bloat (payload) VALUES (?)", [(b"x" * 1_000_000,)] * 4
    )
    assert db.execute("DROP TABLE bloat")  # 页挂回 freelist，文件一点都不缩

    client = TestClient(server._app)
    freed = _sample(client.get("/metrics").text, "wing_db_free_bytes")
    page_size = int(db.query("PRAGMA page_size")[0][0])
    freelist = int(db.query("PRAGMA freelist_count")[0][0])
    assert freelist > 0
    assert freed == freelist * page_size, (freed, freelist, page_size)

    result = reclaim_free_pages(db.path, min_free_bytes=0, min_free_ratio=0.25)
    assert result.error is None and not result.skipped
    assert "\nwing_db_free_bytes 0\n" in client.get("/metrics").text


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
    initial = client.get("/metrics")
    assert initial.status_code == 200

    assert client.get("/metrics-test/caller-value").status_code == 200
    assert client.request("CUSTOM", "/missing-custom").status_code == 404
    assert client.get("/missing-get").status_code == 404
    assert client.get("/metrics-test-failure").status_code == 500
    assert client.get("/api/health").status_code == 200
    mounted = TestClient(server._app, root_path="/wing")
    assert mounted.get("/wing/api/health").status_code == 200
    scraped = mounted.get("/wing/metrics")
    assert scraped.status_code == 200
    body = client.get("/metrics").text
    deltas = {
        get_template: 1,
        unknown_method: 1,
        get_unmatched: 1,
        get_failure: 1,
        get_health: 2,
        get_scrape: 0,
        template_count: 1,
    }
    for selector, delta in deltas.items():
        assert _sample(body, selector) == _sample(initial.text, selector) + delta
    assert 'wing_http_request_duration_seconds_count{route="/api/health"}' not in body
    assert 'wing_http_request_duration_seconds_count{route="/metrics"}' not in body
    assert all(
        path not in body for path in ("caller-value", "missing-custom", "missing-get")
    )


def test_lifespan_sampler_is_read_and_stopped_by_its_app(server, monkeypatch):
    async def run(sampler):
        sampler.last = sampler._max = 0.25
        await asyncio.Event().wait()

    monkeypatch.setattr(gateway_metrics.LoopLagSampler, "_run", run)
    sampler = server._app.state.loop_lag_sampler
    with TestClient(server._app) as client:
        task = sampler._task
        assert task is not None and not task.done()
        first = client.get("/metrics")
        second = client.get("/metrics")
        assert "\nwing_event_loop_lag_seconds 0.25\n" in first.text
        assert "\nwing_event_loop_lag_max_seconds 0.25\n" in first.text
        assert "\nwing_event_loop_lag_seconds 0.25\n" in second.text
        assert "\nwing_event_loop_lag_max_seconds 0\n" in second.text
    assert task.cancelled() and sampler._task is None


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
