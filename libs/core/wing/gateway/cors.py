# wing/gateway/cors.py — 跨源访问（CORS）装配

"""跨源访问（CORS）装配：默认放通 loopback 来源（网关自身绑 loopback 时），
外部来源走显式配置。

部署口径：**推荐同源部署**——前端静态文件与 API 走同一个反向代理（同源），该形态
下 CORS 完全不被用到、网关零配置。默认放通 loopback 来源（``http(s)://localhost`` /
``127.0.0.1`` / ``[::1]``，任意端口）只服务本机开发便利与边缘场景，且**要求网关自身
绑在 loopback 上**（绑 ``0.0.0.0`` / 外部地址是远端可达的部署，本机页面不应拿到跨源
读权限——要放就显式写 ``origins``）；异机前端是**跨源**的，需要把来源写进
``gateway.cors.origins``。WebSocket 不受 CORS 约束（浏览器不做预检），因此由
**服务端**自己判一次来源：``origin_allowed()``，用的是同一份 loopback +
``gateway.cors.origins`` 口径——但 loopback 那条无条件放（见那里的 docstring）。

安全姿态：能过鉴权即全权（反代 / HTTPS / 应用层鉴权在 CORS 之前）。对**本机进程**
这层不构成新权限（不受同源策略约束，本就能直连 API）；对**页面**它放开的正是
「本机页面可读全盘」——所以 loopback 回声额外要求 loopback 绑定，且网关绑非
loopback 地址（或不是本人可控的机器）时必须开鉴权。``allow_credentials`` 恒
``False``：API key 走 header，不用 cookie。
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from urllib.parse import urlsplit

from fastapi import FastAPI
from starlette.middleware.cors import CORSMiddleware

from wing.gateway.auth import LOOPBACK_HOSTS

#: 默认放通的 loopback 来源：http/https + localhost / 127.0.0.1 / [::1] + 任意端口。
#: CORS 规范不支持端口通配，所以用 host 谓词匹配、按请求回声具体 origin
#: （``CORSMiddleware`` 的 ``allow_origin_regex`` 即此语义）。注意 ``file://`` 页面的
#: Origin 是字面量 ``null``，不在这里面——「本机页面」指本机 http(s) 服务上的页面。
#: WS 侧的同一口径在 ``origin_allowed`` 的 rule 4（那边**不带** ``bound_loopback``
#: 条件，是有意的差异，见该函数的 docstring）。
LOOPBACK_ORIGIN_REGEX = r"^https?://(localhost|127\.0\.0\.1|\[::1\])(:\d+)?$"

#: 跨源请求允许的方法 / 请求头（前端最小需求，预检要能应答）。
CORS_METHODS = ["GET", "POST", "HEAD", "OPTIONS"]
CORS_HEADERS = ["Authorization", "Content-Type", "X-API-Key", "X-Client-Id"]

#: 跨源前端能读到的响应头：Fetch 规范的 safelist 只有 Cache-Control / Content-Language /
#: Content-Length / Content-Type / Expires / Last-Modified / Pragma——`read` 的 Range /
#: inline 文件名素材（Content-Range / Content-Disposition / ETag / Accept-Ranges）
#: 必须显式 expose，否则 JS 里读到 null。
CORS_EXPOSE_HEADERS = [
    "Content-Range",
    "Content-Disposition",
    "ETag",
    "Accept-Ranges",
]


def install_cors(app: FastAPI, origins: list[str], *, bound_loopback: bool) -> None:
    """装配位于鉴权外侧的 CORS 中间件，直接应答无凭据的预检。

    ``origins`` 来自 ``gateway.cors.origins``——app 装配时读一次，属 **restart 域**
    （改完要重启网关）。

    ``bound_loopback``：网关自身绑在 loopback 地址上才放通 loopback 来源（绑
    ``0.0.0.0`` / 外部地址时那不是「本机开发」形态，本机任意页面的跨源读权限随之
    关闭——要用显式写进 ``origins``）。
    """
    app.add_middleware(
        CORSMiddleware,
        allow_origins=list(origins),
        allow_origin_regex=LOOPBACK_ORIGIN_REGEX if bound_loopback else None,
        allow_credentials=False,
        allow_methods=CORS_METHODS,
        allow_headers=CORS_HEADERS,
        expose_headers=CORS_EXPOSE_HEADERS,
    )


def origin_allowed(
    headers: Mapping[str, str], *, allowed_origins: Sequence[str]
) -> bool:
    """WS 握手（``/ws``、``/ws/term``、fleet hub）的唯一来源判据。

    浏览器对 WebSocket **不做同源约束、也不做预检**，所以「这条连接是不是我愿意
    服务的前端」只能由服务端在这里判一次。``headers`` 是握手请求头（Starlette
    ``Headers`` 是 ``Mapping``，读 ``origin`` 大小写不敏感）；``allowed_origins``
    来自 ``gateway.cors.origins``——与 HTTP 面的 CORS 中间件同一份清单。逐条口径：

    1. 没有 ``Origin`` 头 → 放。原生客户端（Rust CLI/TUI、SDK、probe driver）不发
       ``Origin``（tungstenite 只发 Host / Upgrade / Sec-WebSocket-Key）。
    2. ``"*"`` 在 ``allowed_origins`` 里 → 放，**先于**下面全部解析（``null`` /
       畸形 ``Origin`` 也放）；否则 ``Origin`` 逐字在 ``allowed_origins`` 里 → 放。
       ``"*"`` 的语义与 CORS 的 ``origins: ["*"]`` 同义，不要求再过第 3 条。
    3. ``Origin`` 解析不出 hostname / 带 userinfo / 带 path·query·fragment /
       scheme 不是 http(s) → 拒（``null``、``http://[invalid`` 落这一条）。
    4. hostname ∈ {``localhost``, ``127.0.0.1``, ``::1``} → 放。**无条件**——见下。
    5. hostname:port 等于 ``Host`` 头 → 放（同源反代，LAN / VPN 的明文入口；比对照
       抄端口字面量：``Origin: http://x``（port ``None``）对 ``Host: x:80``（port 80）
       **不等 → 拒**，这是既有行为，不做端口归一）。
    6. 其余 → 拒。

    **rule 4 与 HTTP 面故意不同**：``install_cors`` 的 loopback 放通是**有条件**的
    （``allow_origin_regex=LOOPBACK_ORIGIN_REGEX if bound_loopback else None``——绑
    ``0.0.0.0`` 时 HTTP 面不对 loopback 来源回声）；这里**不接** ``bound_loopback``，
    rule 4 无条件放，与抽出前 ``terminal/routes.py`` 的 ``_allowed_origin`` 逐字一致。
    这不是「保留旧行为」那么被动：三处 WS 端点共用这一个函数，就得是同一个判决——
    ``/ws`` 此前没有判据，这里取与 ``/ws/term`` 一致的无条件 loopback（否则本机页面
    开得了终端却开不了 ``/ws``）；要收的话是三处一起收，且得连 HTTP 面的
    ``bound_loopback`` 姿态一起谈（CORS 的另一篇议题）。
    ``tests/test_gateway_ws_origin.py`` 里 ``host="0.0.0.0"`` 那条用例把「HTTP 关 /
    WS 开」写成了断言。

    这不是 DNS-rebinding 防御：rebinding 页面发的 ``Origin`` 与 ``Host`` 配对一致，
    rule 5 分辨不出来。终端 / 工具权限来自网关鉴权或部署边缘的访问控制，从不来自
    这条判据（理由同 ``terminal/routes.py`` 抽出前的注释）。
    """
    origin = headers.get("origin")
    if origin is None:
        return True
    if "*" in allowed_origins or origin in allowed_origins:
        return True
    try:
        url = urlsplit(origin)
        if (
            not url.hostname
            or url.username is not None
            or url.path
            or url.query
            or url.fragment
            or url.scheme not in {"http", "https"}
        ):
            return False
        if url.hostname in LOOPBACK_HOSTS:
            return True
        host = urlsplit(f"{url.scheme}://{headers.get('host', '')}")
        return url.hostname == host.hostname and url.port == host.port
    except ValueError:
        return False
