"""Exercise the real HTTPX transport for both gateway provider protocols."""

from __future__ import annotations

import asyncio

import httpx
import pytest

from _support import anthropic_provider, openai_provider
from wing.schema import Message


@pytest.mark.asyncio
@pytest.mark.parametrize("factory", [openai_provider, anthropic_provider])
async def test_provider_uses_socks_proxy_from_environment(
    factory, monkeypatch: pytest.MonkeyPatch
):
    """An environment SOCKS proxy receives the first request from the provider."""
    for variable in ("http_proxy", "https_proxy", "all_proxy", "no_proxy"):
        monkeypatch.delenv(variable.upper(), raising=False)
        monkeypatch.delenv(variable, raising=False)

    greetings = []

    async def reject_socks_authentication(reader, writer):
        try:
            greetings.append(await reader.readexactly(3))
            writer.write(b"\x05\xff")
            await writer.drain()
        finally:
            writer.close()
            await writer.wait_closed()

    proxy = await asyncio.start_server(reject_socks_authentication, "127.0.0.1", 0)
    async with proxy:
        host, port = proxy.sockets[0].getsockname()
        monkeypatch.setenv("all_proxy", f"socks5://{host}:{port}")
        # The proxy rejects authentication before any upstream connection is made.
        provider = factory(
            "socks-env",
            base_url=f"http://{host}:{port}",
            timeout_total=2,
            max_retries=0,
        )
        try:
            with pytest.raises(httpx.ProxyError):
                await anext(
                    provider.generate([Message(role="user", content="ping")], "m")
                )
        finally:
            await provider.aclose()

    assert greetings == [b"\x05\x01\x00"]
