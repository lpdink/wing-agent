"""query param API key 白名单与「字节直出端点」的一致性门禁。

`gateway/auth.py` 的 `QUERY_KEY_ALLOWED_PATHS` 只登记**字节直出**的 GET：浏览器发起的子资源
请求（`<img>` / `<video>` / `<iframe>`）带不了自定义请求头，只能把 key 放在 URL 里。写面与普通
查询一律只认请求头——否则 key 会留在浏览器历史与中间层日志里。

两个方向都要钉住（任一方向破了都正是这一条要防的事）：

- 白名单 ⊆ 声明了非 JSON 响应的路由：JSON 端点不得获得「key 放 URL」的旁路；
- 声明了非 JSON 响应的路由 ⊆ 白名单：新增字节端点必须登记，否则浏览器拿不到字节。

「字节直出」用路由的 `response_class` 判定（`FileResponse` / `Response` / …，即声明为非
`JSONResponse` 的 `Response` 子类）。`/metrics` 运行时也吐 text 字节，但它声明的是默认 JSON
响应、且不是浏览器子资源的目标，因此不在投影内、也不该进白名单。

条件中立：`wing.gateway` 路由始终存在（它是产品代码），本检查不依赖任何文档。
"""

from __future__ import annotations

from collections.abc import Iterable, Iterator
from typing import Any

from fastapi import FastAPI
from starlette.responses import JSONResponse, Response

from wing.gateway.auth import QUERY_KEY_ALLOWED_PATHS
from wing.gateway.routes import register_routes


def registered_routes() -> list[Any]:
    """`register_routes` 装出来的全部 HTTP 路由（递归展开嵌套 router）。"""
    app = FastAPI()
    register_routes(app)
    return list(_flatten(app.routes))


def _flatten(routes: Iterable[Any]) -> Iterator[Any]:
    for route in routes:
        nested = getattr(route, "original_router", None)
        if nested is not None:
            yield from _flatten(nested.routes)
        elif hasattr(route, "response_class") and hasattr(route, "path"):
            yield route


def declared_byte_paths() -> set[str]:
    """声明了非 JSON `Response` 的路由路径集。"""
    paths: set[str] = set()
    for route in registered_routes():
        response_class = route.response_class
        if not isinstance(response_class, type):
            continue  # FastAPI 的默认占位（= JSON 响应）
        if issubclass(response_class, Response) and not issubclass(
            response_class, JSONResponse
        ):
            paths.add(route.path)
    return paths


def test_query_key_allowlist_matches_byte_endpoints() -> None:
    assert QUERY_KEY_ALLOWED_PATHS == declared_byte_paths(), (
        "query-key 白名单与声明为字节直出的路由不一致："
        f"\n  白名单多出（JSON 端点不得接受 URL 里的 key）："
        f"{sorted(QUERY_KEY_ALLOWED_PATHS - declared_byte_paths())}"
        f"\n  白名单缺少（字节端点必须登记，否则浏览器拿不到字节）："
        f"{sorted(declared_byte_paths() - QUERY_KEY_ALLOWED_PATHS)}"
    )


def test_projection_sees_the_known_byte_endpoints() -> None:
    """投影自证：媒体读取与工作区文件读取都在里面（否则上一条会空转成「两边都空」）。"""
    paths = declared_byte_paths()
    assert "/api/session/media" in paths
    assert "/api/workspace/read" in paths
    # JSON 端点不在投影里：写面与普通查询没有任何合法的无头场景。
    assert "/api/settings/set" not in paths
    assert "/metrics" not in paths
