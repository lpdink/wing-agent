"""Memory HTTP registration, public response shapes, and gateway lifecycle."""

from dataclasses import replace
from pathlib import Path
from unittest.mock import AsyncMock, Mock

import pytest
from fastapi.testclient import TestClient

from wing.config import ApiKeyEntry, AuthConfig, Config, get_config, get_config_path
from wing.gateway.server import GatewayServer
from wing.memory.types import (
    Browse,
    Document,
    Filters,
    Hit,
    MemoryBusy,
    MemorySchemaError,
    MemoryTraceReadOnly,
    MemoryUnavailable,
    MemoryWriteUnconfirmed,
    PageWindow,
    Patch,
    TraceState,
    timestamp_us,
)

pytestmark = pytest.mark.usefixtures("cleanup_event_bus")

MEMORY = "/api/memory"
LIST = f"{MEMORY}/list"
SEARCH = f"{MEMORY}/search"
STAMP = "2026-06-01T10:20:00Z"
NOTE = {"summary": "Use the example config", "content": "  exact body\n"}
ORIGIN = {"session_id": "s17", "model_name": "private-model", "workspace": "/private"}


@pytest.fixture
def kernel_factory(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> Mock:
    monkeypatch.setenv("WING_HOME", str(tmp_path / "home"))
    monkeypatch.setenv("WING_SESSIONS_PATH", str(tmp_path / "sessions"))

    async def create(note):
        return Document(id=1, source=note.source, **vars(note))

    kernel = Mock(
        create=AsyncMock(side_effect=create),
        browse=AsyncMock(return_value=([], False)),
        get=AsyncMock(return_value=None),
        update=AsyncMock(return_value=None),
        delete=AsyncMock(return_value=False),
        trace_state=AsyncMock(return_value=TraceState(False, False)),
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
    return TestClient(GatewayServer()._app, follow_redirects=False)


@pytest.mark.parametrize("attributed", [False, True])
def test_create_uses_public_receipt(client: TestClient, kernel: Mock, attributed: bool):
    body = {**NOTE, "origin": ORIGIN} if attributed else NOTE
    response = client.post(MEMORY, json=body)
    assert response.status_code == 201
    kernel.create.assert_awaited_once()
    doc = kernel.create.call_args.args[0]
    assert (doc.summary, doc.content) == (NOTE["summary"], NOTE["content"])
    expected = {"id": 1, "source": "explicit", "ts": doc.ts}
    assert response.json() == (expected | ORIGIN if attributed else expected)


@pytest.mark.parametrize(
    ("path", "selector"), [(LIST, {}), (SEARCH, {"text": "config"})]
)
def test_browse_forwards_filters_and_projects_page(
    client: TestClient, kernel: Mock, path, selector
):
    fields = {**ORIGIN, "message_uuid": "m17"}
    kernel.browse.return_value = (
        [Hit(id=1, source="dream", ts=STAMP, summary=NOTE["summary"], **fields)],
        True,
    )
    body = {
        **selector,
        **fields,
        "sources": ["dream", "explicit"],
        "since": "2026-06-01T00:00:00+01:00",
        "until": "2026-06-01T20:00:00Z",
        "limit": 1,
        "offset": 9,
    }
    response = client.post(path, json=body)
    assert response.status_code == 200
    kernel.browse.assert_awaited_once_with(
        Browse(
            text=selector.get("text"),
            filters=Filters(
                sources=frozenset({"dream", "explicit"}),
                **fields,
                since_us=timestamp_us(body["since"]),
                until_us=timestamp_us(body["until"]),
            ),
            page=PageWindow(limit=1, offset=9),
        )
    )
    assert response.json() == {
        "items": [
            {
                "id": 1,
                "source": "dream",
                "ts": STAMP,
                "summary": NOTE["summary"],
                **fields,
            }
        ],
        "next_offset": 10,
    }


def test_detail_update_and_delete_use_independent_responses(
    client: TestClient, kernel: Mock
):
    document = Document(
        id=1,
        source="dream",
        ts=STAMP,
        message_uuid="m17",
        summary=NOTE["summary"],
        content=NOTE["content"],
        session_id=ORIGIN["session_id"],
        model_name=ORIGIN["model_name"],
        workspace=ORIGIN["workspace"],
    )
    kernel.get.return_value = document
    new_content = "corrected body"
    edited = replace(document, content=new_content, updated_at="2026-06-01T11:20:00Z")
    kernel.update.return_value = edited
    kernel.delete.return_value = True
    path = f"{MEMORY}/1"
    detail = client.get(path)
    assert detail.status_code == 200
    assert detail.json() == {**document.receipt().model_dump(exclude_none=True), **NOTE}
    kernel.get.assert_awaited_once_with(1)
    update = client.patch(path, json={"content": new_content})
    assert update.status_code == 200
    assert update.json() == edited.receipt().model_dump(exclude_none=True)
    kernel.update.assert_awaited_once_with(1, Patch(content=new_content))
    delete = client.delete(path)
    assert delete.status_code == 200
    assert delete.json() == {"id": 1}
    kernel.delete.assert_awaited_once_with(1)


@pytest.mark.parametrize(
    ("method", "path", "body", "status", "error"),
    [
        ("POST", MEMORY, {**NOTE, "source": "trace"}, 422, "validation_error"),
        ("POST", MEMORY, {**NOTE, "summary": " "}, 400, "bad_request"),
        ("POST", SEARCH, {}, 422, "validation_error"),
        ("POST", SEARCH, {"text": None}, 422, "validation_error"),
        ("POST", SEARCH, {"text": " "}, 400, "bad_request"),
        ("POST", LIST, {"limit": "5"}, 422, "validation_error"),
        ("POST", LIST, {"limit": True}, 422, "validation_error"),
        ("POST", LIST, {"limit": 0}, 400, "bad_request"),
        ("POST", LIST, {"limit": 101}, 400, "bad_request"),
        ("POST", LIST, {"offset": -1}, 400, "bad_request"),
        ("POST", LIST, {"sources": []}, 400, "bad_request"),
        ("POST", LIST, {"since": STAMP, "until": STAMP}, 400, "bad_request"),
        ("GET", f"{MEMORY}/0", None, 400, "bad_request"),
        ("GET", f"{MEMORY}/-1", None, 400, "bad_request"),
        ("GET", f"{MEMORY}/9223372036854775808", None, 400, "bad_request"),
        ("GET", f"{MEMORY}/m_old", None, 422, "validation_error"),
        ("GET", f"{MEMORY}/1.0", None, 422, "validation_error"),
        ("PATCH", f"{MEMORY}/1", {}, 400, "bad_request"),
        ("PATCH", f"{MEMORY}/1", {"content": None}, 422, "validation_error"),
        ("PATCH", f"{MEMORY}/1", {"origin": ORIGIN}, 422, "validation_error"),
    ],
)
def test_bad_input(client: TestClient, kernel: Mock, method, path, body, status, error):
    response = client.request(
        method, path, **({"json": body} if body is not None else {})
    )
    assert response.status_code == status
    assert response.json()["error"] == error
    assert response.json()["detail"]
    kernel.create.assert_not_awaited()
    kernel.browse.assert_not_awaited()
    kernel.get.assert_not_awaited()
    kernel.update.assert_not_awaited()


@pytest.mark.parametrize(
    ("body", "status", "code", "detail"),
    [
        (
            {"sources": ["unknown"]},
            400,
            "bad_request",
            "sources must contain explicit, dream or trace.",
        ),
        ({"sources": [1]}, 422, "validation_error", "Input should be a valid string"),
        ({"limit": "5"}, 422, "validation_error", "Input should be a valid integer"),
        ({"limit": None}, 422, "validation_error", "Value error, omit unused fields"),
    ],
)
def test_list_distinguishes_invalid_values_from_invalid_types(
    client: TestClient, body, status, code, detail
):
    response = client.post(LIST, json=body)
    assert response.status_code == status
    assert response.json() == {"error": code, "detail": detail}


@pytest.mark.parametrize(
    ("method", "body"), [("GET", None), ("PATCH", {"summary": "new"}), ("DELETE", None)]
)
def test_missing_id_returns_404(client: TestClient, method, body):
    response = client.request(method, f"{MEMORY}/1", **({"json": body} if body else {}))
    assert response.status_code == 404
    assert response.json() == {"error": "not_found", "detail": "Memory not found."}


def test_missing_detail_reports_store_pause_without_changing_status(
    client: TestClient, kernel: Mock
):
    kernel.trace_state.return_value = TraceState(True, True)
    response = client.get(f"{MEMORY}/1")
    assert response.status_code == 404
    error = response.json()
    assert set(error) == {"error", "detail"}
    assert error["error"] == "not_found"
    assert error["detail"].startswith("Memory not found. ")
    assert "记忆库" in error["detail"] and "重建轨迹索引" in error["detail"]
    assert response.json() == client.get(f"{MEMORY}/2").json()
    assert client.delete(f"{MEMORY}/1").json() == {
        "error": "not_found",
        "detail": "Memory not found.",
    }


@pytest.mark.parametrize(
    ("method", "body", "operation"),
    [("PATCH", {"summary": "new"}, "update"), ("DELETE", None, "delete")],
)
def test_trace_cannot_be_mutated(
    client: TestClient, kernel: Mock, method, body, operation
):
    getattr(kernel, operation).side_effect = MemoryTraceReadOnly("private detail")
    response = client.request(method, f"{MEMORY}/1", **({"json": body} if body else {}))
    assert response.status_code == 409
    assert response.json()["error"] == "memory_trace_read_only"
    assert "Create a note" in response.json()["detail"]
    assert "private" not in response.text


@pytest.mark.parametrize(
    ("path", "body", "operation"),
    [(MEMORY, NOTE, "create"), (SEARCH, {"text": "config"}, "browse")],
)
@pytest.mark.parametrize(
    ("failure", "status", "error"),
    [
        (MemoryBusy, 503, "memory_busy"),
        (MemoryUnavailable, 503, "service_unavailable"),
        (MemorySchemaError, 503, "memory_schema_error"),
        (MemoryWriteUnconfirmed, 503, "service_unavailable"),
        (TimeoutError, 504, "gateway_timeout"),
    ],
)
def test_storage_failure(
    client: TestClient, kernel: Mock, path, body, operation, failure, status, error
):
    method = getattr(kernel, operation)
    method.side_effect = failure("private path and document")
    response = client.post(path, json=body)
    assert response.status_code == status
    expected_error = (
        "memory_write_unconfirmed"
        if path == MEMORY and failure is MemoryWriteUnconfirmed
        else error
    )
    assert response.json()["error"] == expected_error
    assert "private" not in response.text
    detail = response.json()["detail"]
    if failure is MemorySchemaError:
        assert (
            "Stop the gateway, back up the entire memory database directory" in detail
        )
        assert "move the old database and its sidecars" in detail
    if failure is MemoryBusy:
        assert ("This write did not commit." in detail) == (path == MEMORY)
    if failure in (MemoryWriteUnconfirmed, TimeoutError):
        assert ("Check by ID or search before retrying." in detail) == (path == MEMORY)
    method.assert_awaited_once()


@pytest.mark.parametrize(
    ("path", "body", "ok"),
    [(MEMORY, NOTE, 201), (LIST, {}, 200), (SEARCH, {"text": "config"}, 200)],
)
def test_auth_requires_admin_header(
    kernel: Mock, _isolate_config: Config, path, body, ok
):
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
    kernel.create.assert_not_awaited()
    kernel.browse.assert_not_awaited()
    assert (
        client.post(path, json=body, headers={"X-API-Key": "admin"}).status_code == ok
    )


def test_list_surfaces_index_warning(kernel: Mock, _isolate_config: Config):
    _isolate_config.memory.index_history = True
    client = TestClient(GatewayServer()._app)
    response = client.post(LIST, json={})
    assert response.status_code == 200
    assert response.json() == {"items": [], "warnings": ["轨迹索引尚未追平"]}
    kernel.browse.assert_awaited_once_with(Browse())


def test_setup_mode_does_not_open_memory(kernel_factory: Mock):
    from wing.config import reset_config

    reset_config()
    server = GatewayServer()
    assert server.in_setup_mode
    with TestClient(server._app, client=("127.0.0.1", 12345)) as client:
        for path, body in ((MEMORY, NOTE), (SEARCH, {"text": "config"})):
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
        response = client.post(SEARCH, json={"text": "config"})
        assert response.status_code == 200
        assert response.json() == {"items": []}
        kernel.browse.assert_awaited_once_with(Browse(text="config"))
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
