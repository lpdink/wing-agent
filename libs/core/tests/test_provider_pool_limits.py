"""provider 连接池上限（``providers[].max_connections``）的装配契约。

被守的语义：

- **默认值是有意的**：``max_connections`` 未声明时装配成 ``Limits(2000, 20)``。httpx 的默认池
  只有 100 条，第 101 个并发调用会在 ``send(stream=True)`` 里排队，被 ``timeout_first_chunk``
  包住 ⇒ 表现为「卡满首块超时后失败并重试」，而不是变慢（容量实测见 ``docs/dev/capacity.md``
  §3.1）。显式写 ``null`` 才是「交回 httpx 默认」——那种情况下**根本**不传 ``limits`` 这个键；
- 声明值 → ``Limits(max_connections=n, max_keepalive_connections=min(n, 20))``；
- 非法值（``0`` / 负数）落在**配置校验期**并带精确路径，而不是等到构造 provider 才炸栈；
- 两个协议实现同形（openai / anthropic 各一个 ``AsyncClient``）。

证据方式是**捕获构造 kwargs**：``provider._client`` 是 httpx 内部状态的间接投影，
而「传没传 ``limits``」只有构造那一刻是事实。
"""

from __future__ import annotations

from typing import Any

import httpx
import pytest

from _support import anthropic_provider, openai_provider
from wing.config import ProviderConfig
from wing.config.document import locate_problems
from wing.provider.base import ModelProvider
from wing.provider.transport import make_http_limits, make_http_timeout

#: 协议 → 构造入口（provider 无状态，只有 ``AsyncClient`` 构造是本次的被测面）。
FACTORIES = {"openai": openai_provider, "anthropic": anthropic_provider}

#: provider 构造只碰这三个 httpx 关键字——多一个就是行为变化。
BASE_CLIENT_KWARGS = {"base_url", "headers", "timeout"}


@pytest.fixture
def client_kwargs(monkeypatch: pytest.MonkeyPatch) -> list[dict[str, Any]]:
    """截获 ``httpx.AsyncClient`` 的构造 kwargs（两个 provider 模块共用同一份 httpx）。"""
    captured: list[dict[str, Any]] = []

    class _CapturingClient:
        """替身：provider 构造期不碰 IO，只记录参数。"""

        def __init__(self, **kwargs: Any) -> None:
            captured.append(kwargs)

    monkeypatch.setattr(httpx, "AsyncClient", _CapturingClient)
    return captured


def make_provider(protocol: str, **overrides: Any) -> ModelProvider:
    """按协议构造一个 provider（配置走 conftest 的 Config 单例，headers 可解析）。"""
    return FACTORIES[protocol](f"limit-{protocol}", **overrides)


# ── 1. 缺省零变化 ──────────────────────────────────────────────


@pytest.mark.parametrize("protocol", tuple(FACTORIES))
def test_default_pool_is_not_the_httpx_default(
    protocol: str, client_kwargs: list[dict[str, Any]]
) -> None:
    """未配置时装配成 ``Limits(2000, 20)``：httpx 的 100 会让第 101 个调用排队超时。"""
    make_provider(protocol)

    assert len(client_kwargs) == 1
    kwargs = client_kwargs[0]
    assert kwargs["limits"] == httpx.Limits(
        max_connections=2000, max_keepalive_connections=20
    ), kwargs["limits"]
    assert set(kwargs) == BASE_CLIENT_KWARGS | {"limits"}, sorted(kwargs)
    assert kwargs["timeout"] == make_http_timeout(), kwargs["timeout"]


@pytest.mark.parametrize("protocol", tuple(FACTORIES))
def test_explicit_null_hands_the_pool_back_to_httpx(
    protocol: str, client_kwargs: list[dict[str, Any]]
) -> None:
    """显式写 ``max_connections: null`` 才是「交回 httpx 默认」：不传 ``limits``。"""
    make_provider(protocol, max_connections=None)

    assert set(client_kwargs[0]) == BASE_CLIENT_KWARGS, sorted(client_kwargs[0])


# ── 2. 声明值 → httpx.Limits ───────────────────────────────────


@pytest.mark.parametrize("protocol", tuple(FACTORIES))
def test_declared_limit_reaches_async_client(
    protocol: str, client_kwargs: list[dict[str, Any]]
) -> None:
    """配置 7 → 连接上限 7、keepalive 上限 7。"""
    make_provider(protocol, max_connections=7)

    assert client_kwargs[0]["limits"] == httpx.Limits(
        max_connections=7, max_keepalive_connections=7
    )


@pytest.mark.parametrize("protocol", tuple(FACTORIES))
def test_keepalive_is_capped_at_twenty(
    protocol: str, client_kwargs: list[dict[str, Any]]
) -> None:
    """调大连接上限不抬高空闲 socket 驻留量：keepalive 钳在 20。"""
    make_provider(protocol, max_connections=64)

    assert client_kwargs[0]["limits"] == httpx.Limits(
        max_connections=64, max_keepalive_connections=20
    )


def test_make_http_limits_returns_none_when_unset() -> None:
    """``None`` 是「不设限」的唯一表达（调用方据此决定不传该键）。"""
    assert make_http_limits(None) is None
    assert make_http_limits(1) == httpx.Limits(
        max_connections=1, max_keepalive_connections=1
    )
    assert make_http_limits(100) == httpx.Limits(
        max_connections=100, max_keepalive_connections=20
    )


# ── 3. 非法值落在配置校验期 ────────────────────────────────────


@pytest.mark.parametrize("bad", [0, -3])
def test_non_positive_limit_is_rejected_at_parse_time(bad: int) -> None:
    """``0`` / 负数 → 配置校验报错（不是运行期构造 provider 时抛栈）。"""
    with pytest.raises(ValueError) as err:
        ProviderConfig(
            name="bad",
            base_url="https://x",
            api_key="k",
            models=[{"name": "m"}],
            max_connections=bad,
        )

    assert "max_connections" in str(err.value)


@pytest.mark.parametrize("bad", [0, -3])
def test_non_positive_limit_keeps_its_path(bad: int) -> None:
    """设置面（文档校验）拿到带精确路径的问题，而不是文档级兜底。"""
    raw = {
        "providers": [
            {
                "name": "p",
                "base_url": "https://x",
                "api_key": "k",
                "models": [{"name": "m"}],
                "max_connections": bad,
            }
        ],
        "agents": [{"name": "a", "model": "m"}],
    }

    problems = locate_problems(raw)

    assert [p.path for p in problems] == ["providers[0].max_connections"]
    assert "greater than 0" in problems[0].message


@pytest.mark.asyncio
@pytest.mark.parametrize("protocol", tuple(FACTORIES))
async def test_provider_constructs_with_socks_proxy_in_environment(
    protocol: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    for variable in ("http_proxy", "https_proxy", "all_proxy", "no_proxy"):
        monkeypatch.delenv(variable.upper(), raising=False)
        monkeypatch.delenv(variable, raising=False)
    monkeypatch.setenv("all_proxy", "socks5://127.0.0.1:7891")

    provider = make_provider(protocol)
    await provider.aclose()
