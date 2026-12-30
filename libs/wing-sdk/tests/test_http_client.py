"""`GatewayClient` — 全量 HTTP 客户端的方法面。

三类测试：
  - 请求契约（路径 / body / query / header）：用记录型替身锁住，不需要真实网关；
  - 生效超时预算：真 `httpx.AsyncClient` + `MockTransport`，读
    `request.extensions["timeout"]`——记录型替身只看得见「传了什么」，看不见
    「最终生效什么」；
  - 生命周期（api_key header、close、async with）：直接查 httpx.AsyncClient 的实例状态。

协议里模型标识是单一引用词 `model_id`：客户端只发 `model_id`，不发调用名 /
provider——切换只认引用词。
"""

from __future__ import annotations

from typing import Any

import httpx
import pytest

from wing_sdk.http_client import COMPACT_TIMEOUT, GatewayClient

pytestmark = pytest.mark.asyncio


class _FakeResponse:
    def __init__(self, payload: dict) -> None:
        self._payload = payload

    def raise_for_status(self) -> None:
        return None

    def json(self) -> dict:
        return self._payload


class _RecordingClient:
    """记录请求的最小替身（替代 httpx.AsyncClient）。

    ``timeout`` 的缺省跟 httpx 一样是 ``USE_CLIENT_DEFAULT``（「用 client 级默认」），
    只在调用方**显式**给出预算时才记录：显式 `None` 在 httpx 里是「关掉全部超时」，
    不能与「没给」记成同一件事。
    """

    def __init__(self) -> None:
        self.calls: list[dict[str, Any]] = []

    async def post(
        self,
        path: str,
        json: dict | None = None,
        headers: dict | None = None,
        timeout: Any = httpx.USE_CLIENT_DEFAULT,
    ) -> _FakeResponse:
        entry: dict[str, Any] = {
            "method": "POST",
            "path": path,
            "json": json,
            "headers": headers or {},
        }
        if timeout is not httpx.USE_CLIENT_DEFAULT:
            entry["timeout"] = timeout
        self.calls.append(entry)
        return _FakeResponse({"ok": True})

    async def get(self, path: str, params: dict | None = None) -> _FakeResponse:
        self.calls.append({"method": "GET", "path": path, "params": params})
        return _FakeResponse({"ok": True})


@pytest.fixture
def client() -> GatewayClient:
    c = GatewayClient("http://127.0.0.1:32523")
    recording = _RecordingClient()
    setattr(c, "_client", recording)
    return c


def _calls(client: GatewayClient) -> list[dict[str, Any]]:
    return getattr(client, "_client").calls


# ── 生命周期 ──────────────────────────────────────────────────


async def test_base_url_trailing_slash_stripped():
    c = GatewayClient("http://127.0.0.1:32523/")
    try:
        assert c.gateway_url == "http://127.0.0.1:32523"
    finally:
        await c.close()


async def test_api_key_becomes_bearer_header():
    c = GatewayClient("http://127.0.0.1:32523", api_key="sk-1")
    try:
        assert c._client.headers["authorization"] == "Bearer sk-1"
    finally:
        await c.close()


async def test_no_api_key_no_authorization_header():
    c = GatewayClient("http://127.0.0.1:32523")
    try:
        assert "authorization" not in c._client.headers
    finally:
        await c.close()


async def test_async_context_manager_closes():
    c = GatewayClient("http://127.0.0.1:32523")
    async with c as entered:
        assert entered is c
        assert c._client.is_closed is False
    assert c._client.is_closed is True


# ── Session 生命周期 ──────────────────────────────────────────


async def test_create_session_minimal_body(client: GatewayClient):
    await client.create_session()
    assert _calls(client) == [
        {"method": "POST", "path": "/api/session/create", "json": {}, "headers": {}}
    ]


async def test_create_session_full_body(client: GatewayClient):
    await client.create_session(
        template_name="tpl", workspace="/ws", agent={"model_id": "m"}, backend="memory"
    )
    assert _calls(client)[0]["json"] == {
        "template_name": "tpl",
        "workspace": "/ws",
        "agent": {"model_id": "m"},
        "backend": "memory",
    }


async def test_resume_fork_and_rewind(client: GatewayClient):
    await client.resume_session("S-1")
    await client.fork_session("S-1", "u-9")
    await client.rewind_session("S-1", "u-3")
    assert [(c["path"], c["json"]) for c in _calls(client)] == [
        ("/api/session/resume", {"session_id": "S-1"}),
        (
            "/api/session/fork",
            {"source_session_id": "S-1", "target_uuid": "u-9"},
        ),
        ("/api/session/rewind", {"session_id": "S-1", "target_uuid": "u-3"}),
    ]


async def test_subscribe_and_unsubscribe_carry_client_id_header(client: GatewayClient):
    await client.subscribe("S-1", "c-7")
    await client.unsubscribe("S-1", "c-7")
    assert _calls(client) == [
        {
            "method": "POST",
            "path": "/api/session/subscribe",
            "json": {"session_id": "S-1"},
            "headers": {"X-Client-Id": "c-7"},
        },
        {
            "method": "POST",
            "path": "/api/session/unsubscribe",
            "json": {"session_id": "S-1"},
            "headers": {"X-Client-Id": "c-7"},
        },
    ]


# ── 消息与操作 ────────────────────────────────────────────────


async def test_send_message_without_tool_call_id(client: GatewayClient):
    await client.send_message("S-1", "hi")
    assert _calls(client)[0]["json"] == {"session_id": "S-1", "content": "hi"}


async def test_send_message_with_tool_call_id(client: GatewayClient):
    await client.send_message("S-1", "yes", tool_call_id="call-1")
    assert _calls(client)[0]["json"] == {
        "session_id": "S-1",
        "content": "yes",
        "tool_call_id": "call-1",
    }


async def test_send_message_with_empty_tool_call_id_keeps_the_field(
    client: GatewayClient,
):
    # 显式给出的空串也是「显式值」：原样送到服务端，由服务端判「没有这个等待项」
    # 并拒绝（400）。客户端吞掉它等于把一次定向答复悄悄改写成一句新话。
    await client.send_message("S-1", "yes", tool_call_id="")
    assert _calls(client)[0]["json"] == {
        "session_id": "S-1",
        "content": "yes",
        "tool_call_id": "",
    }


async def test_interrupt_and_compact(client: GatewayClient):
    await client.interrupt_session("S-1")
    await client.compact_session("S-1")
    await client.compact_session("S-1", instruction="keep decisions")
    assert [(c["path"], c["json"]) for c in _calls(client)] == [
        ("/api/session/interrupt", {"session_id": "S-1"}),
        ("/api/session/compact", {"session_id": "S-1"}),
        (
            "/api/session/compact",
            {"session_id": "S-1", "instruction": "keep decisions"},
        ),
    ]
    # 压缩单独给足预算（client 级 60s 会让长压缩"本地先超时、后端照样改写链"）；
    # 其余调用**不传** timeout，交给 client 默认（`"timeout" not in calls[0]`）。
    calls = _calls(client)
    assert "timeout" not in calls[0]
    assert [c["timeout"] for c in calls[1:]] == [COMPACT_TIMEOUT, COMPACT_TIMEOUT]


async def test_update_session_omits_none_valued_fields(client: GatewayClient):
    await client.update_session("S-1", thinking=False, yolo=True)
    # False 是「显式关闭」的合法值，不能被 is not None 之外的判断吞掉
    assert _calls(client)[0]["json"] == {
        "session_id": "S-1",
        "thinking": False,
        "yolo": True,
    }


async def test_update_session_sends_sparse_and_full_model_updates(
    client: GatewayClient,
):
    await client.update_session("S-1", model_id="ds-flash", title="renamed")
    await client.update_session(
        "S-1",
        model_id="m",
        agent="a",
        title="t",
        thinking=True,
        reasoning_effort="high",
        yolo=False,
        workspace="/ws",
        tools=["Read"],
        tools_add=["Write"],
        tools_remove=["Bash"],
    )
    assert _calls(client) == [
        {
            "method": "POST",
            "path": "/api/session/update",
            "headers": {},
            "json": {"session_id": "S-1", "model_id": "ds-flash", "title": "renamed"},
        },
        {
            "method": "POST",
            "path": "/api/session/update",
            "headers": {},
            "json": {
                "session_id": "S-1",
                "model_id": "m",
                "agent": "a",
                "title": "t",
                "thinking": True,
                "reasoning_effort": "high",
                "yolo": False,
                "workspace": "/ws",
                "tools": ["Read"],
                "tools_add": ["Write"],
                "tools_remove": ["Bash"],
            },
        },
    ]


# ── 查询与系统 ────────────────────────────────────────────────


async def test_query_endpoints(client: GatewayClient):
    await client.list_sessions()
    await client.get_session("S-1")
    await client.get_session_info("S-1")
    await client.get_branches("S-1")
    await client.health()
    await client.get_commands()
    await client.get_models()
    await client.get_agents()
    assert _calls(client) == [
        {"method": "GET", "path": "/api/session/list", "params": None},
        {"method": "GET", "path": "/api/session/get", "params": {"session_id": "S-1"}},
        {"method": "GET", "path": "/api/session/info", "params": {"session_id": "S-1"}},
        {
            "method": "GET",
            "path": "/api/session/branches",
            "params": {"session_id": "S-1"},
        },
        {"method": "GET", "path": "/api/health", "params": None},
        {"method": "GET", "path": "/api/commands", "params": None},
        {"method": "GET", "path": "/api/models", "params": None},
        {"method": "GET", "path": "/api/agents", "params": None},
    ]


async def test_system_endpoints(client: GatewayClient):
    await client.reload()
    await client.shutdown()
    assert [(c["path"], c["json"]) for c in _calls(client)] == [
        ("/api/system/reload", {}),
        ("/api/shutdown", {}),
    ]


async def test_response_payload_returned(client: GatewayClient):
    assert await client.health() == {"ok": True}


# ── 生效超时预算 ──────────────────────────────────────────────

#: 每个公开出网口 → (调用参数, 期望路径, 四阶段统一预算)。
#: 预算来自 client 级默认 60 s，只有 compact 自带 `COMPACT_TIMEOUT`。
_BUDGET_CALLS: list[tuple[str, tuple[str, ...], str, float]] = [
    ("health", (), "/api/health", 60.0),
    ("create_session", (), "/api/session/create", 60.0),
    ("resume_session", ("S-1",), "/api/session/resume", 60.0),
    ("fork_session", ("S-1", "u-9"), "/api/session/fork", 60.0),
    ("subscribe", ("S-1", "c-1"), "/api/session/subscribe", 60.0),
    ("unsubscribe", ("S-1", "c-1"), "/api/session/unsubscribe", 60.0),
    ("send_message", ("S-1", "hi"), "/api/session/send", 60.0),
    ("interrupt_session", ("S-1",), "/api/session/interrupt", 60.0),
    ("compact_session", ("S-1",), "/api/session/compact", COMPACT_TIMEOUT),
    ("rewind_session", ("S-1", "u-3"), "/api/session/rewind", 60.0),
    ("update_session", ("S-1",), "/api/session/update", 60.0),
    ("reload", (), "/api/system/reload", 60.0),
    ("shutdown", (), "/api/shutdown", 60.0),
]


@pytest.mark.parametrize(
    ("method", "args", "path", "budget"),
    _BUDGET_CALLS,
    ids=[case[0] for case in _BUDGET_CALLS],
)
async def test_effective_time_budget_per_endpoint(
    method: str,
    args: tuple[str, ...],
    path: str,
    budget: float,
) -> None:
    """每个出网口最终生效的超时（`request.extensions["timeout"]`，四个阶段都要）。

    只有真 client + `MockTransport` 看得见这一层：记录型替身只看得见「传了什么」，
    看不见「最终生效什么」。`_post` 曾把缺省 `timeout=None` 显式传给 httpx——在
    httpx 里那是「关掉全部超时」而不是「用默认」——写入口因此没有任何上限，网关
    停滞时编排方永久挂起。这里把**每个**写入口逐个钉住：新增调用点顺手带上
    `timeout=None` 就会红。
    """
    seen: list[tuple[str, dict[str, float | None]]] = []

    def handler(request: httpx.Request) -> httpx.Response:
        seen.append((request.url.path, request.extensions["timeout"]))
        return httpx.Response(200, json={"ok": True})

    c = GatewayClient("http://127.0.0.1:32523")
    default_timeout = c._client.timeout
    await c.close()  # 丢弃 `__init__` 建的原 client（未发过任何请求）
    setattr(
        c,
        "_client",
        httpx.AsyncClient(
            base_url="http://127.0.0.1:32523",
            transport=httpx.MockTransport(handler),
            timeout=default_timeout,
        ),
    )
    try:
        await getattr(c, method)(*args)
    finally:
        await c.close()

    assert default_timeout == httpx.Timeout(60.0)
    assert seen == [
        (path, {"connect": budget, "read": budget, "write": budget, "pool": budget})
    ]
