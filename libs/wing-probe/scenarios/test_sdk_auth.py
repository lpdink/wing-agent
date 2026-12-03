"""鉴权（opt-in API key）与远程工具注册面：**SDK 客户端**与网关两条边界的整机证据。

`scenarios/test_gateway_auth.py` 已经拥有"裸 HTTP / WS + 401 / 403 / 免鉴权"的主证据；
本文件补的是它没覆盖的三块，全部落在 probe lane 的 remote_tools / auth 范围里：

1. **SDK 消费者真的能用/被拒**：`wing_sdk.ToolHost` 带 `tool_runtime` key 时不仅能注册，
   还能**服务调用**（`test_gateway_auth.py` 只到注册为止）；`wing_sdk.GatewayClient` 带同一把
   key 在 allowlist 外的端点上得到 403，坏 key / 无 key 得到 401（SDK 的
   `raise_for_status` 是这两条路径的唯一出口）。
2. **key 提取的支路**：`X-API-Key`、非 Bearer 的 `Authorization` 不遮蔽它、Bearer 值前导
   空白被 strip、`?api_key=` **只在字节直出端点上**生效（`/api/workspace/read` 200 /
   `/api/session/list` 401）、WS 无请求头时按 query 取 key。
3. **远程工具注册的四条拒绝路径**（缺 `X-Client-Id` / 该 client 无活跃 WS / 请求内重名 /
   同命名空间重注册）：都是"注册要么全成、要么全不成"的对外承诺，失败后注册表不变。

响应体文案（401 的 `unauthorized` 形状、403 的 `forbidden`）归 `test_gateway_auth.py`
所有，这里只在它没钉的地方补（403 的精确 detail）。三个用例的调度都经真网关。
"""

from __future__ import annotations

import httpx
import pytest
from wing_sdk import ToolHost
from wing_sdk.http_client import GatewayClient

from _metrics_helpers import scrape_metrics
from _sdk_helpers import TURN_WITHIN, host_running
from wing_probe import (
    DriverHttp,
    DriverHttpError,
    GatewayWS,
    Probe,
    ToolCall,
    Turn,
    ws_url,
)
from wing_probe.metrics_text import MetricsText

AUTH_MODEL = "probe/sdk-auth"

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


def auth_env() -> dict:
    return {"enabled": True, "keys": AUTH_KEYS}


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
    async with host_running(host):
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

        # 坏 key / 无 key：401（响应体形状由 `test_gateway_auth.py` 逐字拥有，
        # 这里只钉 SDK 侧的出口——`raise_for_status` 把 401 变成异常）。
        for api_key in (WRONG_KEY, None):
            client = GatewayClient(probe.env.gateway_url, api_key=api_key)
            try:
                with pytest.raises(httpx.HTTPStatusError) as rejected:
                    await client.get_models()
                assert rejected.value.response.status_code == 401, (
                    rejected.value.response.text
                )
            finally:
                await client.close()

        # 拒绝计数进 `/metrics`（driver 自带 admin key）。
        metrics = await scrape_metrics(probe.driver_required.http)
        for reason in ("role_forbidden", "invalid_key", "missing_key"):
            assert rejection_count(metrics, reason) >= 1, (
                reason,
                sorted(metrics.families()),
            )


@pytest.mark.probe_env(models=[AUTH_MODEL], auth=auth_env(), api_key=ADMIN_KEY)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_key_extraction_paths(probe: Probe) -> None:
    """`X-API-Key` / 空 Bearer 回落 / `?api_key=` 的 allowlist 与 WS 变体。"""
    # 每个用例都必须用**无 Authorization 的**客户端：driver 的 client 自带
    # `Authorization: Bearer <admin>`，httpx 会把请求级 headers 合并进去，Bearer 优先命中
    # → X-API-Key 分支根本走不到（那条断言会变成空断言）。
    keyless = DriverHttp(probe.env.gateway_url, started_at=probe.env.started_at)
    try:
        # 只有 X-API-Key：与 Bearer 同等有效。
        assert await keyless.request(
            "GET", "/api/session/list", headers={"X-API-Key": ADMIN_KEY}
        ) == {"sessions": []}

        # 非 Bearer 的 Authorization 不得遮蔽 X-API-Key；Bearer 值前导空白被 strip 掉。
        for headers in (
            {"Authorization": "Basic abc", "X-API-Key": ADMIN_KEY},
            {"Authorization": f"Bearer    {ADMIN_KEY}"},
        ):
            assert await keyless.request(
                "GET", "/api/session/list", headers=headers
            ) == {"sessions": []}, headers

        # 无任何请求头的客户端：`?api_key=` 在字节直出端点上真的放行。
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


@pytest.mark.probe_env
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
    async with host_running(host):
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
