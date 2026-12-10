"""HTTP 动作封装 —— 复用 ``wing_sdk.GatewayClient`` + 全程留档。

driver 只经公开协议驱动网关，因此 HTTP 通道直接用「系统外面」的官方客户端：
``DriverHttp`` 继承 ``wing_sdk.GatewayClient``（会话生命周期 / 查询 / 变更全部方法），
只改写它唯一的两处出网口（``_post`` / ``_get``）来做两件事：

1. **留档**：method / path / 请求体 / 状态码 / 响应体 / 相对时间——断言"网关回了什么"
   不靠重放，靠留档（``http.calls`` / ``last_call`` / ``find``）；
2. **非 2xx 报错**：抛 ``DriverHttpError``，错误消息里带请求体与响应体——不允许
   "静默失败"，否则场景会以莫名其妙的下游断言失败告终。

JSON 之外的响应（畸形 body / 网关 500 的 HTML/纯文本）原样截断保留在 ``HttpCall.text``，
出错报告直接引用它。
"""

from __future__ import annotations

import json
import time
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, field
from typing import Any

import httpx
from wing_sdk.http_client import GatewayClient

#: 原始响应文本的保留上限（解析后的 JSON 全量保留；原始文本只为诊断畸形 body）。
HTTP_TEXT_LIMIT = 8 * 1024

#: 默认单请求超时（覆盖 GatewayClient 的 60s；probe 场景都在本地）。
DEFAULT_TIMEOUT = 30.0


@dataclass(frozen=True, slots=True)
class HttpCall:
    """一次 HTTP 调用的留档。"""

    method: str
    path: str
    body: dict[str, Any] | None
    status: int
    response: Any = None
    """解析后的 JSON 响应（非 JSON 响应为 None）。"""
    text: str = ""
    """响应文本摘要（至多 ``HTTP_TEXT_LIMIT``；字节流端点只解前缀，不做整包解码）。"""
    params: Mapping[str, Any] | None = None
    at: float = 0.0
    """相对 env 启动的单调时钟（秒）。"""
    duration_ms: float = 0.0
    detail: str | None = None
    """留档之外的补充说明（如"响应不是 JSON 对象"）。"""
    response_headers: Mapping[str, str] = field(default_factory=dict)
    """原始响应头（字节流端点 / Range 断言的素材；所有调用都留；键恒小写）。"""

    @property
    def ok(self) -> bool:
        return 200 <= self.status < 300

    def render(self, *, limit: int = 400) -> str:
        """一行摘要（报告与排查用）。"""
        parts = [
            f"{self.method} {self.path} → {self.status} ({self.duration_ms:.1f}ms)"
        ]
        if self.body is not None:
            parts.append(f"  request: {_truncate_json(self.body, limit)}")
        if self.response is not None:
            parts.append(f"  response: {_truncate_json(self.response, limit)}")
        elif self.text:
            parts.append(f"  response text: {_truncate(self.text, limit)}")
        if self.detail:
            parts.append(f"  detail: {self.detail}")
        return "\n".join(parts)


def _append_detail(existing: str | None, note: str) -> str:
    """把一条留档说明追加到已有说明之后（``; `` 分隔）。"""
    return f"{existing}; {note}" if existing else note


def _truncate(text: str, limit: int) -> str:
    return (
        text if len(text) <= limit else f"{text[:limit]}…(+{len(text) - limit} chars)"
    )


def _truncate_json(value: Any, limit: int) -> str:
    try:
        body = json.dumps(value, ensure_ascii=False, sort_keys=True, default=str)
    except (TypeError, ValueError):  # pragma: no cover - default=str 已兜底
        body = repr(value)
    return _truncate(body, limit)


class DriverHttpError(RuntimeError):
    """非 2xx 响应（或响应形态不符预期）——错误里带请求体与响应体。"""

    def __init__(self, call: HttpCall, *, detail: str | None = None) -> None:
        self.call = call
        self.status = call.status
        super().__init__(render_http_failure(call, detail=detail))


def render_http_failure(call: HttpCall, *, detail: str | None = None) -> str:
    """HTTP 失败报告（状态码 + 请求 + 响应；不含网关日志——那是 env 的职责）。"""
    line = f"{call.method} {call.path} failed with HTTP {call.status}"
    if detail:
        line += f" ({detail})"
    return f"{line}\n{call.render()}"


class DriverHttp(GatewayClient):
    """带留档的 ``GatewayClient``（driver 的 HTTP 通道）。

    用法：

        http = DriverHttp(env.gateway_url, started_at=env.started_at)
        resp = await http.create_session(workspace=str(tmp))
        http.last_call(path="/api/session/create").status == 200

    **与 ``wing_sdk`` 的耦合**：留档完全依赖上游把出网收敛到 ``_post`` / ``_get``
    这两个**私有**方法上（本类只覆盖它们）。上游若改名 / 改调用点，留档会**静默
    全空**（`http.calls` 一直是 `[]`），断言"网关回了什么"的场景随之失真。
    这不是注释能守住的，由装配层自测兜住：``tests/test_driver_transport.py`` 用桩网关
    调用**公开**方法（``health()`` 等）并断言首个调用确实被留档——上游改缝即红。
    """

    def __init__(
        self,
        gateway_url: str,
        api_key: str | None = None,
        *,
        started_at: float | None = None,
        clock: Callable[[], float] = time.monotonic,
        timeout: float = DEFAULT_TIMEOUT,
        max_calls: int = 2000,
        text_limit: int = HTTP_TEXT_LIMIT,
    ) -> None:
        super().__init__(gateway_url, api_key=api_key)
        # 只连 loopback：重建 client 以关闭环境 / 系统代理信任——httpx 的
        # `get_environment_proxies()` 读 `urllib.request.getproxies()`，macOS
        # 系统代理（scutil）会被继承，连 127.0.0.1 都送进代理（health/请求假红）。
        # GatewayClient 不暴露 trust_env 透传，所以替换实例；被丢弃的 client
        # 未发出过任何请求（无连接、无后台任务），无需收尾。
        self._client = httpx.AsyncClient(
            base_url=self.gateway_url,
            headers=dict(self._client.headers),
            timeout=httpx.Timeout(timeout),
            trust_env=False,
        )
        self._clock = clock
        self._started_at = clock() if started_at is None else started_at
        self._calls: list[HttpCall] = []
        self._max_calls = max_calls
        self._text_limit = text_limit

    # ── 留档 ──────────────────────────────────────────────────

    @property
    def calls(self) -> list[HttpCall]:
        """全部调用（按发生顺序）。"""
        return list(self._calls)

    def last_call(
        self, *, path: str | None = None, method: str | None = None
    ) -> HttpCall | None:
        """最近一次调用（可按 path / method 过滤；没有则 None）。"""
        for call in reversed(self._calls):
            if path is not None and call.path != path:
                continue
            if method is not None and call.method != method.upper():
                continue
            return call
        return None

    def find(self, path: str, *, method: str | None = None) -> list[HttpCall]:
        """按 path（精确匹配）检索全部调用。"""
        return [
            call
            for call in self._calls
            if call.path == path and (method is None or call.method == method.upper())
        ]

    def clear(self) -> None:
        """清空留档（场景内分段断言时用）。"""
        self._calls.clear()

    def _record(self, call: HttpCall) -> HttpCall:
        self._calls.append(call)
        if len(self._calls) > self._max_calls:
            del self._calls[0 : len(self._calls) - self._max_calls]
        return call

    # ── 出网口（GatewayClient 唯一的两处） ────────────────────

    async def _post(
        self,
        path: str,
        body: dict,
        headers: dict[str, str] | None = None,
        *,
        timeout: float | None = None,
    ) -> dict:
        # timeout 由 SDK 的长耗时端点（压缩）给出；留档不需要它（驱动的是本地网关，
        # 场景关心的是请求/响应形状，不是链路耗时）。
        call, payload = await self._call("POST", path, body=body, headers=headers)
        return self._as_object(call, payload)

    async def _get(self, path: str, params: dict | None = None) -> dict:
        call, payload = await self._call("GET", path, params=params)
        return self._as_object(call, payload)

    # ── 具名动作（上游 SDK 未覆盖的端点） ────────────────────

    async def set_session_tools(self, session_id: str, tools: Sequence[str]) -> dict:
        """``POST /api/session/update`` 的 ``tools`` 字段（全量替换工具集）。

        ``wing_sdk.GatewayClient.update_session`` 没有 ``tools`` 形参（其余字段
        都有），而工具热切换场景只需要它——补一个具名动作，而不是让场景散落
        低层 ``request("POST", …)``。
        """
        return await self._post(
            "/api/session/update", {"session_id": session_id, "tools": list(tools)}
        )

    async def release_session(self, session_id: str) -> dict:
        """``POST /api/session/release``（逐出会话内存态）。

        被钉住（忙碌 / 有后台任务 / 被订阅 / 非持久后端）时端点回 409 →
        抛 ``DriverHttpError``。
        """
        return await self._post("/api/session/release", {"session_id": session_id})

    async def list_tools(self) -> dict:
        """``GET /api/tools``（全局注册表视图：ref / namespace / name / llm_name）。

        端点住 ``routes/system.py``，上游 SDK 没有对应方法——场景用它做"配置里的
        名字能不能解析"的实时对账（而不是把探针写死的名字清单当成事实）。
        """
        return await self._get("/api/tools")

    async def create_wake(
        self,
        *,
        kind: str,
        target_session_id: str,
        source_session_id: str | None = None,
        on_events: str | None = None,
        spec: str | None = None,
        prompt: str | None = None,
        times: int | None = None,
        cycle_guard: bool | None = None,
    ) -> dict:
        """``POST /api/wake/create``（注册唤醒触发器；响应 ``{wake: …}``）。

        只发非 ``None`` 的字段：wire 上「缺席」与「null」的语义不同（缺省值由网关补齐）。
        校验失败（400）/ 会话不存在（404）/ 隐式登记闭环（409 ``wake_cycle``）由
        ``DriverHttpError`` 带出。
        """
        body: dict[str, Any] = {"kind": kind, "target_session_id": target_session_id}
        optional = {
            "source_session_id": source_session_id,
            "on_events": on_events,
            "spec": spec,
            "prompt": prompt,
            "times": times,
            "cycle_guard": cycle_guard,
        }
        body.update(
            {key: value for key, value in optional.items() if value is not None}
        )
        return await self._post("/api/wake/create", body)

    async def list_wakes(self, *, all: bool = False) -> dict:
        """``GET /api/wake/list``（缺省只看 ``active``；``all`` 含已终结）。"""
        return await self._get("/api/wake/list", {"all": "true"} if all else None)

    async def cancel_wake(self, wake_id: int) -> dict:
        """``POST /api/wake/cancel``（幂等；id 不存在 → 404 → ``DriverHttpError``）。"""
        return await self._post("/api/wake/cancel", {"id": wake_id})

    async def upload_media(
        self, session_id: str, data: bytes, *, name: str | None = None
    ) -> dict:
        """``POST /api/session/media``（**原始字节体**）——用户贴图的上传端点。

        ``data`` 就是图片原始字节（非 JSON / 非 multipart，也不声明内容类型）；``name``
        缺省 = 不记录展示名。非 2xx 抛 ``DriverHttpError``——负路径断言从
        ``failure.value.call.status`` / ``.response`` 读（与其它调用同一个留档面）。
        """
        params: dict[str, Any] = {"session_id": session_id}
        if name is not None:
            params["name"] = name
        call, payload = await self._call(
            "POST", "/api/session/media", content=data, params=params
        )
        return self._as_object(call, payload)

    async def request(
        self,
        method: str,
        path: str,
        *,
        body: Any = None,
        params: Mapping[str, Any] | None = None,
        headers: Mapping[str, str] | None = None,
        content: bytes | None = None,
    ) -> Any:
        """低层口子：任意端点的留档调用（非 2xx 抛 ``DriverHttpError``）。

        ``body`` 是 JSON 体、``content`` 是**原始字节体**（互斥）——两个低层口子
        都能带原始体，场景碰上新 raw-body 端点时不必再动驱动。
        """
        _, payload = await self._call(
            method, path, body=body, params=params, headers=headers, content=content
        )
        return payload

    async def request_raw(
        self,
        method: str,
        path: str,
        *,
        params: Mapping[str, Any] | None = None,
        headers: Mapping[str, str] | None = None,
        content: bytes | None = None,
    ) -> tuple[HttpCall, bytes]:
        """低层口子：任意端点的留档调用，返回**原始字节**（非 2xx 抛错）。

        与 ``request`` 的唯一区别是不做 JSON 解析——断言二进制响应 / Range 的
        ``content-range`` 这类"载荷不是 JSON"的端点用它；响应头一并留在
        ``HttpCall.response_headers``。``content`` 语义同 ``request``。
        """
        call, payload = await self._call(
            method,
            path,
            params=params,
            headers=headers,
            parse_json=False,
            content=content,
        )
        return call, payload

    async def _call(
        self,
        method: str,
        path: str,
        *,
        body: Any = None,
        params: Mapping[str, Any] | None = None,
        headers: Mapping[str, str] | None = None,
        parse_json: bool = True,
        content: bytes | None = None,
    ) -> tuple[HttpCall, Any]:
        """执行一次请求：留档（无论成败）→ 非 2xx 抛错。

        ``body`` 是 JSON 体，``content`` 是**原始字节体**——两者**互斥**，同时给
        即 ``TypeError``（httpx 会让 ``content`` 静默胜出，而留档的 ``HttpCall.body``
        会记下与线上一字不符的 JSON）。字节不进 ``HttpCall.body``，只在 ``detail``
        里记长度：图片体积灌进现场转储没有信息量，只有噪声。detail 是**累积**的
        （原始体长度 + 非 JSON 响应各自成句）：raw-body 请求撞上非 JSON 响应
        （500 的 HTML 错误页）时两条事实都要留在留档里。
        """
        if body is not None and content is not None:
            raise TypeError(
                "DriverHttp._call: body (JSON) and content (raw bytes) are "
                "mutually exclusive — httpx would silently drop the JSON, and the "
                "recorded HttpCall.body would not match what was sent"
            )
        started = self._clock()
        at = started - self._started_at
        response = await self._client.request(
            method.upper(),
            path,
            json=body,
            content=content,
            params=dict(params) if params is not None else None,
            headers=dict(headers) if headers is not None else None,
        )
        duration_ms = (self._clock() - started) * 1000.0
        payload: Any = None
        detail: str | None = (
            f"raw body: {len(content)} byte(s)" if content is not None else None
        )
        if parse_json:
            try:
                payload = response.json()
            except ValueError:
                detail = _append_detail(detail, "response body is not JSON")
            text = _truncate(response.text, self._text_limit)
        else:
            payload = response.content
            # 字节流端点只解前缀：大二进制不做整包解码（内存翻倍、留档还是乱码）。
            text = response.content[: self._text_limit].decode("utf-8", "replace")
        call = self._record(
            HttpCall(
                method=method.upper(),
                path=path,
                body=body if isinstance(body, dict) else None,
                status=response.status_code,
                response=payload if parse_json else None,
                text=text,
                params=dict(params) if params is not None else None,
                at=at,
                duration_ms=duration_ms,
                detail=detail,
                response_headers=dict(response.headers),
            )
        )
        if not call.ok:
            raise DriverHttpError(call)
        return call, payload

    # ── 内部 ──────────────────────────────────────────────────

    @staticmethod
    def _as_object(call: HttpCall, payload: Any) -> dict:
        """``GatewayClient`` 的方法约定返回 JSON 对象——形状不符即显式失败。"""
        if isinstance(payload, dict):
            return payload
        raise DriverHttpError(
            call, detail=f"expected a JSON object, got {type(payload).__name__}"
        )
