"""就绪握手：``/api/health`` 的 200 **不代表**应答者是我们起的那个进程。

``reserve_port()`` 是 ``bind(0)`` 后立刻释放，从预留到子进程真正 bind 之间有窗口
（子进程要跑完解释器启动 + ``import wing``，过载的 CI 上以秒计）。窗口里另一个
probe env 拿到同一个端口后，那个端口上听的是别人的网关：``/api/health`` 无鉴权、
照常 200。判错的代价不是红而是**假绿**——整套场景对着别人的 ``WING_HOME`` 跑断言
（还会顺手改掉邻居的 config.yaml）。

所以握手有第二道：身份核对（``GET /api/settings/get`` 的 ``config_path`` 与
``fingerprint``——应答者读的那份 config.yaml 的路径与 sha256，而那份文件是本 env 刚
写下的）。本文件覆盖以下判据：

1. 别人的网关不会被当成"就绪"（``GatewayPortCollision`` → 换端口重试 → 起不来就抛）；
2. **同一份 ``config_text``** 的两个 env 也不行（指纹相同，只有路径能分开）；
3. 干净环境下走到的是**真核对**（不是被跳过），auth 打开时用的是场景自己的 admin key；
4. ``wait_for_health`` 拿到 200 之后仍会看子进程（它已退出 ⇒ 应答者不是我们）；
5. 首次 200 才触发身份核对，持续无响应时给出健康超时。
"""

from __future__ import annotations

import asyncio
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import httpx
import pytest

from wing_probe import GatewayPortCollision, ProbeEnv, ProbeEnvError
from wing_probe.env import DEFAULT_HEALTH_TIMEOUT, config_fingerprint, wait_for_health

#: 一份语法错的配置（网关降级到 setup mode，Setting API 仍可用）。
BROKEN_CONFIG = "gateway: [this is not a mapping\n"


def _pin_reserved_port(monkeypatch: pytest.MonkeyPatch, port: int) -> list[str]:
    reservations: list[str] = []

    def _reserve(host: str) -> int:
        reservations.append(host)
        return port

    monkeypatch.setattr("wing_probe.env.reserve_port", _reserve)
    return reservations


def _assert_path_collision(
    error: GatewayPortCollision, neighbour: ProbeEnv, victim: ProbeEnv
) -> None:
    actual = neighbour.gateway_config_path()
    expected = victim.gateway_config_path()
    assert actual != expected
    reason = str(error).partition("\n")[0]
    assert reason.startswith(f"port {neighbour.port} was taken over: ")
    assert reason.endswith(f"reads {actual}, not our {expected}")


@pytest.mark.asyncio
@pytest.mark.timeout(120)
@pytest.mark.parametrize(
    "exit_before_health", [False, True], ids=["natural", "exit-first"]
)
async def test_a_neighbours_gateway_is_never_reported_as_ready(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, exit_before_health: bool
) -> None:
    """邻居先就绪，两次真实启动均争用它的端口，末次因路径不符或端口占用被拒绝。"""
    neighbour = await ProbeEnv.start(tmp_path / "neighbour")
    try:
        assert neighbour.port is not None
        fingerprint = config_fingerprint(neighbour.config_path)
        assert fingerprint is not None
        reservations = _pin_reserved_port(monkeypatch, neighbour.port)

        async def _wait_after_exit(url: str, **kwargs: Any) -> None:
            process = kwargs["process"]
            assert process is not None
            await asyncio.to_thread(process.wait, timeout=DEFAULT_HEALTH_TIMEOUT)
            await wait_for_health(url, **kwargs)

        if exit_before_health:
            monkeypatch.setattr("wing_probe.env.wait_for_health", _wait_after_exit)
        victim = ProbeEnv(
            tmp_path / "victim",
            health_timeout=5.0,
            gateway_attempts=2,
            env_overrides={"PYTHONIOENCODING": "utf-8"},
        )
        try:
            with pytest.raises(ProbeEnvError) as info:
                await victim.start_gateway()
            assert victim.process is None
        finally:
            await victim.stop()

        assert len(reservations) == 2
        error = info.value
        if isinstance(error, GatewayPortCollision):
            assert not exit_before_health
            _assert_path_collision(error, neighbour, victim)
        else:
            assert type(error) is ProbeEnvError
            message = str(error)
            reason = message.partition("\n")[0]
            assert " (attempt 2/2) exited with code 1 " in reason
            assert f"{neighbour.gateway_url}/api/health" in reason
            occupied = f"端口 {neighbour.port} 已被占用"
            assert str(victim.log_path) in message
            assert occupied in message
            log = victim.log_path.read_text(encoding="utf-8")
            last_attempt = log.rpartition("--- probe: starting ")[2]
            header, _, output = last_attempt.partition("\n")
            assert header.endswith("(attempt 2) ---")
            assert occupied in output

        # 邻居毫发无损：还活着、读的还是自己那份配置（收尾不能误杀别人的进程组）。
        assert neighbour.process is not None
        assert neighbour.process.poll() is None
        assert config_fingerprint(neighbour.config_path) == fingerprint
    finally:
        await neighbour.stop()


@pytest.mark.asyncio
@pytest.mark.timeout(120)
async def test_same_config_text_is_not_the_same_identity(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """同一份 ``config_text`` 的两个 env **指纹相同**：只有 ``config_path`` 能分开它们。

    ``config_text`` 逐字落盘、端口由 ``-p`` 覆盖，所以字节（与指纹）可以不唯一；
    只比指纹时这里会静默"就绪"，实际上打在邻居的网关上。
    """
    neighbour = await ProbeEnv.start(tmp_path / "neighbour", config_text=BROKEN_CONFIG)
    try:
        assert neighbour.port is not None
        fingerprint = config_fingerprint(neighbour.gateway_config_path())
        assert fingerprint is not None
        _pin_reserved_port(monkeypatch, neighbour.port)
        # 保持 victim 存活且不监听，让真实邻居应答并走到路径比较。
        fake_gateway = tmp_path / "fake-gateway"
        fake_gateway.write_text("#!/bin/sh\nexec sleep 300\n", encoding="utf-8")
        fake_gateway.chmod(0o755)
        victim = ProbeEnv(
            tmp_path / "victim",
            config_text=BROKEN_CONFIG,
            gateway_bin=fake_gateway,
            health_timeout=5.0,
            gateway_attempts=1,
        )
        with monkeypatch.context() as victim_patch:
            victim_patch.setattr("wing_probe.env.DEFAULT_SHUTDOWN_WAIT", 0.2)
            try:
                with pytest.raises(GatewayPortCollision) as info:
                    await victim.start_gateway()
                assert victim.process is None
            finally:
                await victim.stop()
        _assert_path_collision(info.value, neighbour, victim)
        assert config_fingerprint(victim.gateway_config_path()) == fingerprint
        assert neighbour.process is not None and neighbour.process.poll() is None
        assert config_fingerprint(neighbour.gateway_config_path()) == fingerprint
    finally:
        await neighbour.stop()


@pytest.mark.asyncio
@pytest.mark.timeout(120)
async def test_identity_check_runs_on_a_healthy_env(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """干净环境下身份核对真的跑了（不是被跳过）：把核对结果改成不符 ⇒ 起不来。

    不改端口、只让"期望指纹"错位——如果实现里核对被静默跳过，这个 env 会正常起来，
    用例立刻红。
    """
    calls: list[str] = []
    real = ProbeEnv._verify_identity

    async def _verify(self: ProbeEnv) -> None:
        calls.append(str(self._port))
        await real(self)

    monkeypatch.setattr(ProbeEnv, "_verify_identity", _verify)
    env = await ProbeEnv.start(tmp_path / "env")
    try:
        assert calls and calls[-1] == str(env.port), "就绪握手没有跑身份核对"
    finally:
        await env.stop()

    # 期望指纹错位 = 应答者"读的是别人的文件" ⇒ 必须判为端口被抢。
    monkeypatch.setattr("wing_probe.env.config_fingerprint", lambda path: "0" * 64)
    misaligned = ProbeEnv(tmp_path / "env2", gateway_attempts=1)
    try:
        with pytest.raises(
            GatewayPortCollision,
            match=r"^port \d+ was taken over: [^\n]*fingerprint \w+ != ours 0+\)",
        ):
            await misaligned.start_gateway()
        assert misaligned.process is None
    finally:
        await misaligned.stop()


@pytest.mark.asyncio
@pytest.mark.timeout(120)
async def test_identity_check_uses_the_admin_key_when_auth_is_on(
    tmp_path: Path,
) -> None:
    """auth 打开时核对带的是场景自己写下的 admin key（不带 ⇒ 401 ⇒ 起不来）。"""
    env = await ProbeEnv.start(
        tmp_path / "env",
        auth={"enabled": True, "keys": [{"key": "probe-admin-key"}]},
    )
    try:
        assert env.process is not None and env.process.poll() is None
    finally:
        await env.stop()


@pytest.mark.asyncio
@pytest.mark.timeout(120)
async def test_identity_check_is_skipped_without_an_admin_key(
    tmp_path: Path,
) -> None:
    """只有 tool_runtime key（读不了 Setting API）⇒ 跳过核对，不制造假红。"""
    env = await ProbeEnv.start(
        tmp_path / "env",
        auth={
            "enabled": True,
            "keys": [{"key": "probe-tool-key", "role": "tool_runtime"}],
        },
    )
    try:
        assert env.process is not None and env.process.poll() is None
    finally:
        await env.stop()


class _ProcessStub:
    """``Popen`` 的最小替身：``poll()`` 按序返回给定值（越界后重复最后一个）。"""

    def __init__(self, *codes: int | None) -> None:
        self._codes = list(codes)
        self.returncode: int | None = None

    def poll(self) -> int | None:
        code = self._codes.pop(0) if len(self._codes) > 1 else self._codes[0]
        self.returncode = code
        return code


@pytest.mark.asyncio
@pytest.mark.timeout(60)
async def test_health_200_from_a_dead_child_is_not_ready(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """200 之后再看一眼子进程：它已退出 ⇒ 那个 200 不是它给的。"""

    async def _fake_get(self: Any, url: str, **kwargs: Any) -> Any:
        return httpx.Response(
            200, json={"status": "ok"}, request=httpx.Request("GET", url)
        )

    monkeypatch.setattr(httpx.AsyncClient, "get", _fake_get)
    # 第一次 poll（GET 之前）还活着，第二次（200 之后）已经退出 1。
    process = _ProcessStub(None, 1)

    with pytest.raises(ProbeEnvError, match="^[^\n]*another process") as info:
        await wait_for_health(
            "http://127.0.0.1:1/api/health",
            process=process,  # ty: ignore[invalid-argument-type]
            timeout=5.0,
            log_path=tmp_path / "gateway.log",
        )
    assert type(info.value) is ProbeEnvError


@pytest.mark.asyncio
@pytest.mark.timeout(60)
@pytest.mark.parametrize(
    ("responses", "expected_events", "error_type"),
    [
        pytest.param(
            [(0.0, 200)], ["GET", "identity"], GatewayPortCollision, id="ready"
        ),
        pytest.param(
            [
                (6.0, None),
                (DEFAULT_HEALTH_TIMEOUT - 0.5, 503),
                (DEFAULT_HEALTH_TIMEOUT - 0.5, 200),
            ],
            ["GET", "GET", "GET", "identity"],
            GatewayPortCollision,
            id="late",
        ),
        pytest.param(
            [
                (6.0, None),
                (DEFAULT_HEALTH_TIMEOUT - 0.5, None),
                (DEFAULT_HEALTH_TIMEOUT + 1, None),
            ],
            ["GET", "GET", "GET"],
            ProbeEnvError,
            id="no-response",
        ),
    ],
)
async def test_health_runs_identity_only_after_200(
    monkeypatch: pytest.MonkeyPatch,
    responses: list[tuple[float, int | None]],
    expected_events: list[str],
    error_type: type[ProbeEnvError],
) -> None:
    """首次 200 才核对身份，并原样传播核对失败或健康超时的原因。"""
    now = 0.0
    remaining = iter(responses)
    seen: list[str] = []
    url = "http://127.0.0.1:1/api/health"
    # 替换 probe 的模块引用，保留 asyncio 的真实时钟。
    monkeypatch.setattr("wing_probe.env.time", SimpleNamespace(monotonic=lambda: now))

    async def _fake_get(self: httpx.AsyncClient, url: str) -> httpx.Response:
        nonlocal now
        seen.append("GET")
        response = next(remaining, None)
        assert response is not None, "unexpected extra health request"
        now, status = response
        request = httpx.Request("GET", url)
        if status is None:
            raise httpx.ConnectError("not listening yet", request=request)
        return httpx.Response(status, request=request)

    monkeypatch.setattr(httpx.AsyncClient, "get", _fake_get)

    async def _identity() -> None:
        seen.append("identity")
        raise GatewayPortCollision("not ours")

    with pytest.raises(error_type) as info:
        await wait_for_health(url, interval=0, identity=_identity)
    assert seen == expected_events
    assert type(info.value) is error_type
    if error_type is ProbeEnvError:
        reason = str(info.value).partition("\n")[0]
        assert reason == (
            f"health check timed out after {DEFAULT_HEALTH_TIMEOUT:.1f}s: "
            f"{url} (no response)"
        )
    else:
        assert str(info.value) == "not ours"
