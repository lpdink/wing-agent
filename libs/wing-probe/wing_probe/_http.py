"""Probe 的本机 HTTP 客户端。"""

from collections.abc import Mapping

import httpx

# HTTPX 即使只发明文 HTTP 也会加载 CA。每个 worker 只初始化一次默认验证配置，
# 连接池、凭据和 cookie 仍归每次调用新建的 client，系统代理和环境证书均不参与。
_TLS = httpx.create_ssl_context(trust_env=False)


def local_client(
    *, timeout: float, base_url: str = "", headers: Mapping[str, str] | None = None
) -> httpx.AsyncClient:
    return httpx.AsyncClient(
        base_url=base_url,
        headers=headers,
        timeout=timeout,
        trust_env=False,
        verify=_TLS,
    )
