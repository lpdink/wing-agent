# tests/test_gateway_ws_origin.py
"""WS 握手的来源判据（``gateway.cors.origin_allowed``）：``/ws`` 与 ``/ws/term`` 同一张表。

浏览器对 WebSocket **不做同源约束、也不做预检**，所以「这条连接是不是我愿意服务的
前端」只能由服务端自己判一次：``origin_allowed(headers, allowed_origins=
server.cors_origins)``（``wing/gateway/cors.py``）是 ``/ws``、``/ws/term`` 与 fleet
hub 共用的唯一判据——无 ``Origin`` 放、``gateway.cors.origins`` 里的来源（或 ``*``）
放、loopback 放、同 ``host:port`` 放，其余在 **accept 之前**以 4003 拒。

用**真** ``GatewayServer`` + tmp WING_HOME（真 ``load_config``），所以这里钉的是装配
后的真实行为（被拒的来源不建 viewer、不 attach 终端）。
"""

from __future__ import annotations

import contextlib
from collections.abc import Generator, Iterator
from pathlib import Path

import pytest
from fastapi import WebSocketDisconnect
from fastapi.testclient import TestClient
from starlette.testclient import WebSocketTestSession

from wing.config import load_config, reset_config

#: 合法配置 + 一个显式配置的外部来源（loopback 之外）。
BASE_YAML = """\
providers:
  - name: local
    base_url: https://api.example.com
    api_key: sk-test
    models: [{name: m1}]
agents:
  - name: default
    model: m1
gateway:
  cors:
    origins: ["https://ui.example.com"]
"""

CONFIGURED_ORIGIN = "https://ui.example.com"

#: ``origins: ["*"]`` → 放行一切来源（含 ``null`` / 畸形），与 CORS 的 ``*`` 同义。
STAR_ORIGINS_YAML = BASE_YAML.replace(
    'origins: ["https://ui.example.com"]', 'origins: ["*"]'
)

#: 网关绑 ``0.0.0.0``（远端可达部署）+ 只显式配了一个 loopback 来源：HTTP 面的
#: loopback 回声随之关闭，WS 面的 rule 4 仍然无条件放（见
#: ``test_loopback_origin_stays_allowed_when_bound_elsewhere``）。
BOUND_ELSEWHERE_YAML = """\
providers:
  - name: local
    base_url: https://api.example.com
    api_key: sk-test
    models: [{name: m1}]
agents:
  - name: default
    model: m1
gateway:
  host: 0.0.0.0
  cors:
    origins: ["http://localhost:5173"]
"""


@contextlib.contextmanager
def _gateway(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    *,
    config_text: str | None = None,
    host: str | None = None,
) -> Generator[TestClient, None, None]:
    monkeypatch.setenv("WING_HOME", str(tmp_path))
    monkeypatch.setenv("WING_SESSIONS_PATH", str(tmp_path / "sessions"))
    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.setenv("SHELL", "/bin/sh")
    config_path = tmp_path / "core" / "config.yaml"
    config_path.parent.mkdir(parents=True)
    config_path.write_text(config_text or BASE_YAML, encoding="utf-8")
    reset_config()

    from wing.gateway.server import GatewayServer

    # 与 cli 同口径：host 由调用方解析后传入（缺省 = 默认 127.0.0.1）。
    server = GatewayServer(host=host) if host is not None else GatewayServer()
    try:
        with TestClient(server._app) as tc:
            yield tc
    finally:
        reset_config()


@pytest.fixture
def client(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Iterator[TestClient]:
    with _gateway(tmp_path, monkeypatch) as tc:
        yield tc


def _allow_origin(response) -> str | None:
    return response.headers.get("access-control-allow-origin")


def _attach(terminal_id: str, cols: int = 80, rows: int = 24) -> str:
    return f"/ws/term?id={terminal_id}&cols={cols}&rows={rows}"


def _endpoint_url(client: TestClient, endpoint: str) -> str:
    """``/ws``，或一个**已创建**终端上的 ``/ws/term``（被拒的连接走不到终端查找）。"""
    if endpoint == "ws":
        return "/ws"
    response = client.post("/api/terminal/create", json={"cols": 80, "rows": 24})
    assert response.status_code == 200, response.text
    return _attach(response.json()["terminal"]["id"])


def _hello(ws: WebSocketTestSession, endpoint: str) -> dict:
    """读握手后的第一个文本帧（``/ws`` 是 ``connected``，``/ws/term`` 是 ``attached``）。"""
    frame = ws.receive_json()
    if endpoint == "ws":
        assert frame["type"] == "connected"
    else:
        assert frame["type"] == "attached"
        assert isinstance(ws.receive_bytes(), bytes)  # 终端回放（RESET 前缀）
    return frame


def _assert_allowed(client: TestClient, endpoint: str, headers: dict[str, str]) -> dict:
    url = _endpoint_url(client, endpoint)
    with client.websocket_connect(url, headers=headers) as ws:
        return _hello(ws, endpoint)


def _assert_rejected(
    client: TestClient, endpoint: str, headers: dict[str, str]
) -> None:
    url = _endpoint_url(client, endpoint)
    with (
        pytest.raises(WebSocketDisconnect) as closed,
        client.websocket_connect(url, headers=headers),
    ):
        pytest.fail("Origin must be rejected before accept")
    assert closed.value.code == 4003


ENDPOINTS = ["ws", "term"]

ALLOWED_HEADERS = [
    pytest.param({}, id="no-origin"),
    pytest.param({"Origin": "http://localhost:5173"}, id="loopback-localhost"),
    pytest.param({"Origin": "http://127.0.0.1:3000"}, id="loopback-127"),
    pytest.param({"Origin": "http://[::1]:8080"}, id="loopback-ipv6"),
    pytest.param({"Origin": "https://testserver"}, id="same-host"),
    pytest.param(
        {"Origin": "http://192.168.0.110:8080", "host": "192.168.0.110:8080"},
        id="same-host-lan-reverse-proxy",
    ),
    pytest.param({"Origin": CONFIGURED_ORIGIN}, id="configured-origin"),
]

REJECTED_HEADERS = [
    pytest.param({"Origin": "https://evil.example.com"}, id="foreign"),
    pytest.param({"Origin": "http://localhost.evil.example.com"}, id="loopback-prefix"),
    pytest.param({"Origin": "null"}, id="null"),
    pytest.param({"Origin": "http://[invalid"}, id="malformed"),
    pytest.param({"Origin": "https://testserver:444"}, id="same-host-other-port"),
    pytest.param(
        {"Origin": "http://192.168.0.110:8081", "host": "192.168.0.110:8080"},
        id="lan-reverse-proxy-other-port",
    ),
    pytest.param(
        {"Origin": "http://192.168.0.111:8080", "host": "192.168.0.110:8080"},
        id="lan-reverse-proxy-other-host",
    ),
]


@pytest.mark.parametrize("endpoint", ENDPOINTS)
@pytest.mark.parametrize("headers", ALLOWED_HEADERS)
def test_allowed_origins(
    client: TestClient, endpoint: str, headers: dict[str, str]
) -> None:
    """无 Origin、loopback、同 host:port、显式配置的来源在两端点都放行。"""
    _assert_allowed(client, endpoint, headers)


@pytest.mark.parametrize("endpoint", ENDPOINTS)
@pytest.mark.parametrize("headers", REJECTED_HEADERS)
def test_rejected_origins(
    client: TestClient, endpoint: str, headers: dict[str, str]
) -> None:
    """其余来源在 accept 之前被 4003 拒（与 ``/ws/term`` 既有口径同一码）。"""
    _assert_rejected(client, endpoint, headers)


@pytest.mark.parametrize("endpoint", ENDPOINTS)
@pytest.mark.parametrize(
    "headers",
    [
        pytest.param({"Origin": "https://evil.example.com"}, id="foreign"),
        pytest.param({"Origin": "null"}, id="null"),
    ],
)
def test_configured_wildcard_allows_every_origin(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    endpoint: str,
    headers: dict[str, str],
) -> None:
    """``cors.origins: ["*"]`` 放行一切来源——先于解析，``null`` / 畸形也放。"""
    with _gateway(tmp_path, monkeypatch, config_text=STAR_ORIGINS_YAML) as tc:
        _assert_allowed(tc, endpoint, headers)


def test_rejected_origin_does_not_claim_client_id(client: TestClient) -> None:
    """被拒的来源不得先占掉 ``?client_id=``（先来先得，占住就是让合法客户端等它断）。"""
    with (
        pytest.raises(WebSocketDisconnect) as closed,
        client.websocket_connect(
            "/ws?client_id=free-id", headers={"Origin": "https://evil.example.com"}
        ),
    ):
        pytest.fail("Origin must be rejected before accept")
    assert closed.value.code == 4003

    with client.websocket_connect("/ws?client_id=free-id") as ws:
        assert ws.receive_json()["client_id"] == "free-id"


def test_origin_list_is_a_boot_snapshot(
    client: TestClient, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """``gateway.cors.origins`` 是 restart 域：换了配置单例，WS 的判决**不变**。

    ``/api/system/reload`` 走 ``load_config(reload=True)`` 换掉单例；HTTP 的 CORS 中间件
    在 app 装配时就固定了，WS 的来源闸必须看同一份启动期快照——否则「改清单 + 热重载」
    之后 WS 按新清单判、HTTP 仍按旧清单，两边分叉。
    """
    added = "https://added.example.com"
    rewritten = BASE_YAML.replace(
        f'origins: ["{CONFIGURED_ORIGIN}"]', f'origins: ["{added}"]'
    )
    (tmp_path / "core" / "config.yaml").write_text(rewritten, encoding="utf-8")
    reset_config()  # 等价于 /api/system/reload：换掉配置单例
    assert load_config().gateway.cors.origins == [added]

    # HTTP 面：没有 ACAO（中间件是装配期那一份）
    health = client.get("/api/health", headers={"Origin": added})
    assert _allow_origin(health) is None
    # WS 面：同样不放行新来源，也不因换单例丢掉旧来源
    _assert_rejected(client, "ws", {"Origin": added})
    _assert_allowed(client, "ws", {"Origin": CONFIGURED_ORIGIN})


def test_loopback_origin_stays_allowed_when_bound_elsewhere(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """绑 ``0.0.0.0`` 时 HTTP 面关掉 loopback 回声，WS 面**无条件**放——有意保留的口径差。

    ``origin_allowed`` 的 rule 4 不接 ``bound_loopback``（与 ``install_cors`` 故意不同，
    与抽出前的 ``terminal/routes.py::_allowed_origin`` 逐字一致）。这里用**不在**
    ``BOUND_ELSEWHERE_YAML`` 的 ``origins`` 里的 loopback 来源 ``http://localhost:9999``：
    它在这个网关下只有 rule 4 无条件才会被放行（``http://localhost:5173`` 在 origins
    里，走 rule 2，是对照组）。

    **这条在 develop 上也绿**（``/ws`` 还没有闸时本来就通）——它钉的不是本改动的
    红/绿，而是将来「照着 HTTP 口径顺手给 rule 4 加一个 ``bound_loopback`` 门」的漂移：
    真加了，下面前两条 WS 断言会在 ``host="0.0.0.0"`` 下红。``test_terminal.py`` 的
    loopback 用例跑在 127.0.0.1 绑定下，加不加都绿，挡不住这件事。
    """
    loopback = {"Origin": "http://localhost:9999"}
    with _gateway(
        tmp_path, monkeypatch, config_text=BOUND_ELSEWHERE_YAML, host="0.0.0.0"
    ) as tc:
        # HTTP 面：bound_loopback=False → 只剩 rule 2，而这个来源不在 origins 里 → 关
        health = tc.get("/api/health", headers=loopback)
        assert health.status_code == 200
        assert _allow_origin(health) is None

        # WS 面：只能来自 rule 4 无条件
        for endpoint in ENDPOINTS:
            _assert_allowed(tc, endpoint, loopback)

        # 对照组：显式写进 origins 的 loopback 来源走 rule 2
        _assert_allowed(tc, "ws", {"Origin": "http://localhost:5173"})
