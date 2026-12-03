"""鉴权（opt-in API key）与远程工具注册面：经 **SDK 客户端** 走的整机证据。

`docs/dev/http-api.md` 的鉴权面 + `gateway/auth.py` 的 key 提取路径，之前只有
`scenarios/test_gateway_auth.py` 用裸 WS / 裸 HTTP 覆盖了一半；本文件补的是
**SDK 消费者视角**（`wing_sdk.ToolHost` 与 `wing_sdk.GatewayClient` 真的带 key /
被告知 403）以及三条 key 提取支路（`X-API-Key`、空 Bearer 回落、URL `?api_key=`
的 allowlist）。远程工具注册的三条拒绝路径（无活跃 WS / 请求内重名 / 同命名空间
重注册）也在这里钉——它们都是"注册要么全成、要么全不成"的对外承诺。

三个用例：

- ``test_tool_runtime_host_serves_calls_and_is_scoped``：`tool_runtime` 角色的 SDK
  宿主能注册**并服务**调用（不只是注册成功）；同一把 key 的 SDK HTTP 客户端在
  allowlist 外的端点上得到 403（`error=forbidden`），坏 key / 无 key 得到 401
  （`error=unauthorized`），`/api/health` 免鉴权；`/metrics` 里三条拒绝计数各自 ≥1。
- ``test_key_extraction_paths``：`X-API-Key` 与 `Authorization: Bearer`（含前后空白）
  都能过；URL `?api_key=` **只在字节直出端点上**生效（`/api/workspace/read` 200、
  `/api/session/list` 401）；WS 也接受 `?api_key=`（无请求头时）。
- ``test_tool_registration_rejections``：缺 `X-Client-Id` / 该 client 无活跃 WS /
  请求内重名 / 同命名空间重注册各自 400 且文案可辨；失败后注册表内容不变。
"""

from __future__ import annotations

import asyncio

import httpx
import pytest
from wing_sdk import ToolHost
from wing_sdk.http_client import GatewayClient

from wing_probe import (
    DriverHttp,
    DriverHttpError,
    GatewayWS,
    Probe,
    ToolCall,
    Turn,
    ws_url,
)
from _metrics_helpers import scrape_metrics
from wing_probe.metrics_text import MetricsText

AUTH_MODEL = "probe/sdk-auth"
REGISTER_MODEL = "probe/sdk-register"

ADMIN_KEY = "sdk-admin-key"
TOOL_RUNTIME_KEY = "sdk-tool-key"
WRONG_KEY = "sdk-wrong-key"

AUTH_KEYS = [
    {"key": ADMIN_KEY},
    {"key": TOOL_RUNTIME_KEY, "role": "tool_runtime"},
]

#: SDK 宿主声明的 client_id（= 工具命名空间）。
TOOL_HOST_ID = "probeauth"

#: 拒绝计数器的名字（`gateway/auth.py`）。
REJECTION_METRIC = "wing_auth_rejections_total"

REGISTRATION_TIMEOUT = 30.0
TURN_WITHIN = 60.0


def auth_env() -> dict:
    return {"enabled": True, "keys": AUTH_KEYS}


async def start_host(host: ToolHost) -> asyncio.Task[None]:
    task = asyncio.create_task(host.run())
    await asyncio.wait_for(host.ready.wait(), REGISTRATION_TIMEOUT)
    return task


async def stop_host(task: asyncio.Task[None]) -> None:
    task.cancel()
    await asyncio.gather(task, return_exceptions=True)


def rejection_count(metrics: MetricsText, reason: str) -> float:
    return metrics.value(REJECTION_METRIC, reason=reason)


@pytest.mark.probe_env(models=[AUTH_MODEL], auth=auth_env(), api_key=ADMIN_KEY)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_tool_runtime_host_serves_calls_and_is_scoped(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> None:
    """tool_runtime 宿主服务调用；RBAC 之外一律 403，坏 key / 无 key 401。"""
    # SDK 客户端用 httpx 的默认 trust_env：把 loopback 放进 NO_PROXY，开发机系统代理
    # 就不会把 127.0.0.1 的请求转走（driver 为此自己重建了 client）。
    monkeypatch.setenv("NO_PROXY", "127.0.0.1,localhost")

    async def _echo(text: str) -> str:
        return f"echo:{text}"

    host = ToolHost(TOOL_HOST_ID, probe.env.gateway_url, api_key=TOOL_RUNTIME_KEY)
    host.tool(name="Echo")(_echo)
    task = await start_host(host)
    try:
        probe.register(
            AUTH_MODEL,
            Turn.of(tool_calls=[ToolCall("Echo", {"text": "authed"})]),
            Turn.of(text="done"),
        )
        session = await probe.session(
            model=AUTH_MODEL, tools=[f"{TOOL_HOST_ID}.Echo"], yolo=True
        )
        result = await session.chat("call the authed remote tool", within=TURN_WITHIN)
        assert result.data["subtype"] == "success", result.data
        session.watch.assert_never("error")
        tool_result = session.watch.events(type="tool_call_result")[0]
        assert tool_result.data["tool_result"] == "echo:authed", tool_result.data
        assert tool_result.data["tool_success"] is True, tool_result.data

        # 同一把 tool_runtime key 的 SDK HTTP 客户端：allowlist 外 403（不是 401）。
        tool_client = GatewayClient(probe.env.gateway_url, api_key=TOOL_RUNTIME_KEY)
        try:
            assert (await tool_client.health())["status"] == "ok"
            with pytest.raises(httpx.HTTPStatusError) as forbidden:
                await tool_client.list_sessions()
            assert forbidden.value.response.status_code == 403, (
                forbidden.value.response.text
            )
            body = forbidden.value.response.json()
            assert body["error"] == "forbidden", body
            assert body["detail"] == "Role not permitted to access this endpoint", body
        finally:
            await tool_client.close()

        # 坏 key / 无 key：401（`unauthorized`），文案不泄露"key 存在但错"。
        for api_key in (WRONG_KEY, None):
            client = GatewayClient(probe.env.gateway_url, api_key=api_key)
            try:
                with pytest.raises(httpx.HTTPStatusError) as rejected:
                    await client.get_models()
                assert rejected.value.response.status_code == 401, (
                    rejected.value.response.text
                )
                assert rejected.value.response.json() == {
                    "error": "unauthorized",
                    "detail": "Invalid or missing API key",
                }, rejected.value.response.json()
            finally:
                await client.close()

        # 拒绝计数进 `/metrics`（driver 自带 admin key）。
        metrics = await scrape_metrics(probe.driver_required.http)
        for reason in ("role_forbidden", "invalid_key", "missing_key"):
            assert rejection_count(metrics, reason) >= 1, (
                reason,
                sorted(metrics.families()),
            )
    finally:
        await stop_host(task)


@pytest.mark.probe_env(models=[AUTH_MODEL], auth=auth_env(), api_key=ADMIN_KEY)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_key_extraction_paths(probe: Probe) -> None:
    """`X-API-Key` / 空 Bearer 回落 / `?api_key=` 的 allowlist 与 WS 变体。"""
    http = probe.driver_required.http

    # 只有 X-API-Key：与 Bearer 同等有效。
    listed = await http.request(
        "GET", "/api/session/list", headers={"X-API-Key": ADMIN_KEY}
    )
    assert listed == {"sessions": []}, listed

    # 非 Bearer 的 Authorization 不得遮蔽 X-API-Key；Bearer 值前导空白被 strip 掉。
    for headers in (
        {"Authorization": "Basic abc", "X-API-Key": ADMIN_KEY},
        {"Authorization": f"Bearer    {ADMIN_KEY}"},
    ):
        assert await http.request("GET", "/api/session/list", headers=headers) == {
            "sessions": []
        }, headers

    # 无任何请求头的客户端：`?api_key=` 在字节直出端点上真的放行。
    keyless = DriverHttp(probe.env.gateway_url, started_at=probe.env.started_at)
    try:
        target = probe.workspace / "query-key.txt"
        target.write_text("served without headers", encoding="utf-8")
        call, body = await keyless.request_raw(
            "GET",
            "/api/workspace/read",
            params={"path": str(target), "api_key": ADMIN_KEY},
        )
        assert call.status == 200, call.render()
        assert body == b"served without headers", body

        # 同一把 query key 在非 allowlist 端点上一律不认（只有请求头才算数）。
        with pytest.raises(DriverHttpError) as query_ignored:
            await keyless.request(
                "GET", "/api/session/list", params={"api_key": ADMIN_KEY}
            )
        assert query_ignored.value.status == 401, query_ignored.value.call.render()
    finally:
        await keyless.close()

    # WS：没有请求头时按 query param 取 key（长连接侧既有行为）。
    ws = await GatewayWS.connect(f"{ws_url(probe.env.gateway_url)}?api_key={ADMIN_KEY}")
    try:
        assert ws.client_id, ws.client_id
    finally:
        await ws.close()


@pytest.mark.probe_env(models=[REGISTER_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_tool_registration_rejections(probe: Probe) -> None:
    """四条注册拒绝路径各自 400，且注册表内容不变（原子性）。"""
    http = probe.driver_required.http
    spec = {"name": "Echo", "description": "echo", "params": []}

    # ① 缺 X-Client-Id。
    with pytest.raises(DriverHttpError) as missing_header:
        await http.request("POST", "/api/tools/register", body={"tools": [spec]})
    assert missing_header.value.status == 400, missing_header.value.call.render()
    assert missing_header.value.call.response["detail"] == "missing X-Client-Id header"

    # ② 声明了 client_id 但该 client 没有活跃 WS。
    with pytest.raises(DriverHttpError) as no_ws:
        await http.request(
            "POST",
            "/api/tools/register",
            body={"tools": [spec]},
            headers={"X-Client-Id": "ghost-host"},
        )
    assert no_ws.value.status == 400, no_ws.value.call.render()
    assert no_ws.value.call.response["detail"] == (
        "client 'ghost-host' has no active WebSocket connection"
    )

    async def _echo(text: str) -> str:
        return f"echo:{text}"

    host = ToolHost(TOOL_HOST_ID, probe.env.gateway_url)
    host.tool(name="Echo")(_echo)
    task = await start_host(host)
    try:
        # ③ 同一命名空间重注册同名工具。
        with pytest.raises(DriverHttpError) as taken:
            await http.request(
                "POST",
                "/api/tools/register",
                body={"tools": [spec]},
                headers={"X-Client-Id": TOOL_HOST_ID},
            )
        assert taken.value.status == 400, taken.value.call.render()
        assert taken.value.call.response["detail"] == (
            f"Tool 'Echo' already registered in namespace '{TOOL_HOST_ID}'"
        )

        # ④ 请求内重名：整个请求被拒（不留半份注册）。
        with pytest.raises(DriverHttpError) as duplicate:
            await http.request(
                "POST",
                "/api/tools/register",
                body={"tools": [{"name": "Dup"}, {"name": "Dup"}]},
                headers={"X-Client-Id": TOOL_HOST_ID},
            )
        assert duplicate.value.status == 400, duplicate.value.call.render()
        assert duplicate.value.call.response["detail"] == (
            "duplicate tool names in request: ['Dup']"
        )

        listed = await http.list_tools()
        refs = sorted(
            tool["ref"] for tool in listed["tools"] if tool["namespace"] == TOOL_HOST_ID
        )
        assert refs == [f"{TOOL_HOST_ID}.Echo"], refs
        assert "Dup" not in [tool["name"] for tool in listed["tools"]]
    finally:
        await stop_host(task)
