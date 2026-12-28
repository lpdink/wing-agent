"""两条停机路径的**可观察差别**（``stop()`` 快 vs ``shutdown()`` 优雅）。

fixture teardown 默认调用 ``stop()``。SIGKILL 使 SQLite 来不及清理 WAL，文件留在盘上。
显式调用 ``shutdown()`` 时，网关应完成清理并以 SIGTERM 退出，日志中也不应出现兜底信号。
"""

from __future__ import annotations

import signal
from pathlib import Path

import pytest

from wing_probe import Probe, ProbeEnv

SIGKILL_EXIT = -signal.SIGKILL
SIGTERM_EXIT = -signal.SIGTERM

#: auth 场景的两把 key：`/api/shutdown` 不在 tool_runtime 的 allowlist 里，
#: 优雅收尾必须挑到 admin 那一把（`ProbeEnv.shutdown_api_key`）。
ADMIN_KEY = "probe-stop-admin"
TOOL_RUNTIME_KEY = "probe-stop-tool"


def _wal(env: ProbeEnv) -> Path:
    """进程级 SQLite 的 WAL 边车文件。"""
    return env.wing_home / "core" / "wing.db-wal"


@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_fast_stop_skips_the_lifespan_teardown(probe: Probe) -> None:
    """``stop()``：SIGKILL，lifespan 一行不跑（WAL 留在盘上）。"""
    # 前提：网关启动期真的建过库并写下 WAL——否则下面的断言是空转。
    assert _wal(probe.env).exists(), "gateway never opened wing.db in WAL mode"
    process = probe.env.process
    assert process is not None and process.poll() is None

    await probe.stop()

    assert process.returncode == SIGKILL_EXIT, process.returncode
    assert _wal(probe.env).exists(), (
        "fast stop removed the WAL — lifespan teardown ran, so stop() is not fast"
    )
    log = probe.env.log_tail(max_lines=200)
    assert "--- probe: fast stop (no lifespan) ---" in log, log
    assert "--- probe: gateway exited (code=-9) ---" in log, log
    assert "--- probe: terminate() ---" not in log, log


@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_shutdown_runs_the_lifespan_teardown(probe: Probe) -> None:
    """``shutdown()``：网关正常关闭数据库并清理 WAL。"""
    assert _wal(probe.env).exists(), "gateway never opened wing.db in WAL mode"
    process = probe.env.process
    assert process is not None and process.poll() is None

    await probe.shutdown()

    assert not _wal(probe.env).exists(), "shutdown() left the WAL behind"
    assert process.returncode == SIGTERM_EXIT, process.returncode
    log = probe.env.log_tail(max_lines=200)
    # 自己退干净的证据：没有落到 terminate()/kill() 兜底。
    assert "--- probe: gateway exited (code=-15) ---" in log, log
    assert "--- probe: terminate() ---" not in log, log
    assert "--- probe: kill() ---" not in log, log


@pytest.mark.probe_env(
    auth={
        "enabled": True,
        "keys": [{"key": ADMIN_KEY}, {"key": TOOL_RUNTIME_KEY, "role": "tool_runtime"}],
    },
    api_key=ADMIN_KEY,
)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_shutdown_uses_an_admin_key_when_auth_is_on(probe: Probe) -> None:
    """auth 打开时优雅收尾要挑对 key（``/api/shutdown`` 不在 tool_runtime 的 allowlist 里）。

    挑错 key 的后果是 401 → 收尾退到 ``terminate`` 兜底：退出码同样是 SIGTERM，
    所以**不能**只看退出码——这里钉的是「没有落到兜底」（日志里没有 terminate 标记）。
    """
    assert probe.env.shutdown_api_key == ADMIN_KEY
    process = probe.env.process
    assert process is not None

    await probe.shutdown()

    log = probe.env.log_tail(max_lines=200)
    assert "--- probe: terminate() ---" not in log, log
    assert process.returncode == SIGTERM_EXIT, process.returncode


@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_shutdown_is_a_noop_after_stop(probe: Probe) -> None:
    """单向闸门：``stop()`` 之后 ``shutdown()`` 不再碰已经停掉的环境。

    fixture teardown 随后还会调一次 ``stop()``——三条路径共用同一个闸门，重复调用是
    no-op（不会去连一个已死的网关，也不会重复收假 Provider）。
    """
    process = probe.env.process
    assert process is not None

    await probe.stop()
    assert process.returncode == SIGKILL_EXIT
    await probe.shutdown()
    await probe.stop()

    assert probe.env.provider.started is False
    assert probe.env.process is None
