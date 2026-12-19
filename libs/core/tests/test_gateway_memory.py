"""Memory HTTP registration, public response shapes, and gateway lifecycle."""

from pathlib import Path
from unittest.mock import AsyncMock, Mock

import pytest
from fastapi.testclient import TestClient

from wing.config import ApiKeyEntry, AuthConfig, Config, get_config, get_config_path
from wing.gateway.server import GatewayServer
from wing.memory.types import (
    Document,
    Hit,
    Lookup,
    MemoryBusy,
    MemoryUnavailable,
    Search,
    Source,
)

pytestmark = pytest.mark.usefixtures("cleanup_event_bus")

SAVE = "/api/memory/save"
QUERY = "/api/memory/query"
STAMP = "2026-06-01T10:20:00"
NOTE = {"summary": "Use the example config", "content": "  exact body\n"}
SOURCES: frozenset[Source] = frozenset({"explicit", "dream"})


@pytest.fixture
def kernel_factory(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> Mock:
    monkeypatch.setenv("WING_HOME", str(tmp_path / "home"))
    monkeypatch.setenv("WING_SESSIONS_PATH", str(tmp_path / "sessions"))
    kernel = Mock(
        save=AsyncMock(return_value=None),
        query=AsyncMock(return_value=[]),
        close=AsyncMock(),
    )
    factory = Mock(return_value=kernel)
    monkeypatch.setattr("wing.runtime.SQLiteKernel", factory)
    return factory


@pytest.fixture
def kernel(kernel_factory: Mock) -> Mock:
    return kernel_factory.return_value


@pytest.fixture
def client(kernel: Mock) -> TestClient:
    return TestClient(GatewayServer()._app)


@pytest.mark.parametrize("attributed", [False, True])
def test_save_uses_public_receipt(client: TestClient, kernel: Mock, attributed: bool):
    origin = {
        "session_id": "s17",
        "model_name": "private-model",
        "workspace": "/private",
    }
    body = {**NOTE, "origin": origin} if attributed else NOTE
    response = client.post(SAVE, json=body)
    assert response.status_code == 200
    kernel.save.assert_awaited_once()
    doc = kernel.save.call_args.args[0]
    assert (doc.summary, doc.content) == (NOTE["summary"], NOTE["content"])
    assert doc.model_name == (origin["model_name"] if attributed else None)
    assert doc.workspace == (origin["workspace"] if attributed else None)
    expected = {"id": doc.id, "source": "explicit", "ts": doc.ts}
    if attributed:
        expected["session_id"] = origin["session_id"]
    assert response.json() == expected


def test_query_projects_summary_then_detail(client: TestClient, kernel: Mock):
    kernel.query.return_value = [
        Hit(id="m_1", source="explicit", ts=STAMP, summary=NOTE["summary"])
    ]
    response = client.post(QUERY, json={"text": "config"})
    assert response.status_code == 200
    kernel.query.assert_awaited_once_with(Search("config", 5, SOURCES))
    hit = {"id": "m_1", "source": "explicit", "ts": STAMP, "summary": NOTE["summary"]}
    assert response.json() == {"items": [hit]}

    kernel.query.return_value = Document(
        id="m_1",
        source="explicit",
        ts=STAMP,
        summary=NOTE["summary"],
        content=NOTE["content"],
        session_id="s17",
        model_name="private-model",
        workspace="/private",
    )
    response = client.post(QUERY, json={"id": "m_1"})
    assert response.status_code == 200
    assert kernel.query.await_args.args == (Lookup("m_1", SOURCES),)
    assert response.json() == {
        "items": [{**hit, "session_id": "s17", "content": NOTE["content"]}]
    }


def test_query_missing_and_invisible_return_same_error(
    client: TestClient, kernel: Mock
):
    hidden = Document(id="m_1", source="trace", content="private trace")
    for result in (None, hidden):
        kernel.query.return_value = result
        response = client.post(QUERY, json={"id": "m_1"})
        assert response.status_code == 404
        assert response.json() == {"error": "not_found", "detail": "Memory not found."}


@pytest.mark.parametrize(
    ("path", "body", "status", "error"),
    [
        (SAVE, {**NOTE, "source": "trace"}, 422, "validation_error"),
        (SAVE, {**NOTE, "summary": " "}, 400, "bad_request"),
        (QUERY, {"text": None}, 422, "validation_error"),
        (QUERY, {"text": "config", "limit": "5"}, 422, "validation_error"),
        (QUERY, {"text": "config", "id": "m_1"}, 400, "bad_request"),
        (QUERY, {"text": "config", "limit": 0}, 400, "bad_request"),
    ],
)
def test_bad_input(client: TestClient, kernel: Mock, path, body, status, error):
    response = client.post(path, json=body)
    assert response.status_code == status
    assert response.json()["error"] == error
    assert response.json()["detail"]
    kernel.save.assert_not_awaited()
    kernel.query.assert_not_awaited()


@pytest.mark.parametrize(("path", "body"), [(SAVE, NOTE), (QUERY, {"text": "config"})])
@pytest.mark.parametrize(
    ("failure", "status", "error"),
    [
        (MemoryBusy, 503, "memory_busy"),
        (MemoryUnavailable, 503, "service_unavailable"),
        (TimeoutError, 504, "gateway_timeout"),
    ],
)
def test_storage_failure(
    client: TestClient, kernel: Mock, path, body, failure, status, error
):
    operation = kernel.save if path == SAVE else kernel.query
    operation.side_effect = failure("private path and document")
    response = client.post(path, json=body)
    assert response.status_code == status
    assert response.json()["error"] == error
    assert "private" not in response.text
    if failure is MemoryBusy:
        detail = "Memory storage is busy."
        if path == SAVE:
            detail += " This save did not commit."
        assert response.json()["detail"] == f"{detail} Retry shortly."
    if path == SAVE and status == 504:
        assert "Search by keyword before retrying" in response.json()["detail"]
    operation.assert_awaited_once()


@pytest.mark.parametrize(("path", "body"), [(SAVE, NOTE), (QUERY, {"text": "config"})])
def test_auth_requires_admin_header(kernel: Mock, _isolate_config: Config, path, body):
    _isolate_config.gateway.auth = AuthConfig(
        enabled=True,
        keys=[ApiKeyEntry(key="admin"), ApiKeyEntry(key="tool", role="tool_runtime")],
    )
    client = TestClient(GatewayServer()._app)
    for headers, params, status, error in [
        ({}, {}, 401, "unauthorized"),
        ({}, {"api_key": "admin"}, 401, "unauthorized"),
        ({"X-API-Key": "tool"}, {}, 403, "forbidden"),
    ]:
        response = client.post(path, json=body, headers=headers, params=params)
        assert response.status_code == status
        assert response.json()["error"] == error
    kernel.save.assert_not_awaited()
    kernel.query.assert_not_awaited()
    assert (
        client.post(path, json=body, headers={"X-API-Key": "admin"}).status_code == 200
    )


def test_query_surfaces_index_warning(kernel: Mock, _isolate_config: Config):
    _isolate_config.memory.index_history = True
    client = TestClient(GatewayServer()._app)
    response = client.post(QUERY, json={"text": "config"})
    assert response.status_code == 200
    assert response.json() == {"items": [], "warnings": ["轨迹索引尚未追平"]}
    sources: frozenset[Source] = frozenset({"explicit", "dream", "trace"})
    kernel.query.assert_awaited_once_with(Search("config", 5, sources))


def test_setup_mode_does_not_open_memory(kernel_factory: Mock):
    from wing.config import reset_config

    reset_config()
    server = GatewayServer()
    assert server.in_setup_mode
    with TestClient(server._app, client=("127.0.0.1", 12345)) as client:
        for path, body in ((SAVE, NOTE), (QUERY, {"text": "config"})):
            response = client.post(path, json=body)
            assert response.status_code == 503
            assert response.json()["error"] == "setup_mode"
    kernel_factory.assert_not_called()


def test_runtime_uses_startup_config_and_closes_memory(
    kernel_factory: Mock, kernel: Mock, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
):
    server = GatewayServer()
    kernel_factory.assert_called_once_with(
        tmp_path / "home" / "core" / "memory" / "memory.db"
    )
    runtime = server.runtime
    original_stop = server.stop_background
    stopped = False

    async def stop_background():
        nonlocal stopped
        await original_stop()
        stopped = True

    def assert_background_stopped():
        assert stopped

    monkeypatch.setattr(server, "stop_background", stop_background)
    kernel.close.side_effect = assert_background_stopped
    with TestClient(server._app) as client:
        created = client.post("/api/session/create", json={"backend": "file"})
        assert created.status_code == 200
        session_id = created.json()["session_id"]
        session = runtime.get_session(session_id)
        assert session is not None
        assert session.agent.memory is runtime.memory
        assert client.post(
            "/api/session/release", json={"session_id": session_id}
        ).json()["released"]
        path = get_config_path()
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(
            "providers:\n"
            "  - name: default\n"
            "    base_url: http://127.0.0.1:1/v1\n"
            "    api_key: k\n"
            "    models: [{name: gpt-4}]\n"
            "agents: [{name: default, model: gpt-4}]\n"
            "memory: {index_history: true}\n",
            encoding="utf-8",
        )
        assert client.post("/api/system/reload").json()["ok"]
        assert get_config().memory.index_history is True
        assert runtime.trace is None
        assert "memory-trace" not in server._background.jobs
        response = client.post(QUERY, json={"text": "config"})
        assert response.status_code == 200
        assert response.json() == {"items": []}
        kernel.query.assert_awaited_once_with(Search("config", 5, SOURCES))
        kernel.close.assert_not_awaited()

    kernel.close.assert_awaited_once()


def test_trace_is_scheduled_and_closes_before_the_kernel(
    kernel_factory: Mock, _isolate_config: Config, monkeypatch: pytest.MonkeyPatch
):
    kernel = kernel_factory.return_value
    _isolate_config.memory.index_history = True
    trace = Mock(close=AsyncMock(), tick=Mock(return_value=None))
    trace_factory = Mock(return_value=trace)
    monkeypatch.setattr("wing.runtime.TraceIndexer", trace_factory)
    server = GatewayServer()
    assert server.runtime.trace is trace
    assert "memory-trace" in server._background.jobs
    file_store, service, cursors = trace_factory.call_args.args
    assert file_store.root == _isolate_config.sessions.resolved_path()
    assert service is server.runtime.memory
    kernel_factory.assert_called_once_with(
        get_config_path().parent / "memory" / "memory.db"
    )
    kernel.trace_cursors.assert_called_once_with(file_store.root)
    assert cursors is kernel.trace_cursors.return_value
    kernel.close.side_effect = trace.close.assert_awaited_once
    monkeypatch.setattr(
        server._terminals,
        "shutdown",
        AsyncMock(side_effect=RuntimeError("terminal shutdown failed")),
    )

    with (
        pytest.raises(RuntimeError, match="terminal shutdown failed"),
        TestClient(server._app) as client,
    ):
        assert client.get("/api/health").status_code == 200
        trace.close.assert_not_awaited()

    trace.close.assert_awaited_once()
    kernel.close.assert_awaited_once()
