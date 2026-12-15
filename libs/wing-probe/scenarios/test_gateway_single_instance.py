"""一个 ``WING_HOME`` 一个网关：实例锁（``<wing_home>/gateway.lock`` 的 flock）。

端口探针拦不住双写：uvicorn 优雅关闭的第一件事就是关监听套接字，然后才等回合收尾
——那段时间端口自由而旧进程还活着，第二个网关于是合法地起在同一个 ``WING_HOME``
上，和它一起把同一会话的 ``history.jsonl`` 写成分叉（两个 loop 各自 append，
``parent_uuid`` 取自各自的 ``_last_uuid``）。

本场景经**真网关进程**钉住锁的三面：

1. 探针自己起的网关持锁 → 同一个 ``WING_HOME`` 上再起一个网关（**换一个空闲端口**，
   把「端口被占用」那条无关出口排除在外）→ 退出码 ``INSTANCE_LOCKED``，输出点名
   占位者（数据目录 / pid / ``host:port``）；
2. 被拒的第二个进程不扰动占位者：原网关进程还活着、``/api/health`` 仍 200；
3. 反向：**另一个 ``WING_HOME``** 的网关照常起——全部 probe 场景都依赖这条（一个
   场景一个临时 home），锁认的是数据目录，不是「全机只许一个网关」。
"""

from __future__ import annotations

import asyncio
from pathlib import Path

import pytest

from wing_probe import Probe, ProbeEnv, reserve_port
from wing_probe.env import DEFAULT_HOST

#: 被锁拦住的第二个网关必须在启动阶段就退出。它活着（锁没生效）时我们等到超时再
#: 判失败：正常路径下退出在 1s 上下（解释器 + 导入 + 读配置）。
LOCKED_OUT_TIMEOUT = 30.0

#: 网关的「同一个数据目录已被占」退出码（``wing.gateway.instance_lock`` 的
#: ``EXIT_CODE_INSTANCE_LOCKED``）。probe 不能 import wing，这里照抄一份——
#: 两侧一旦分叉，下面这条场景立刻红。
INSTANCE_LOCKED = 75


async def _run_locked_out_gateway(env: ProbeEnv, port: int) -> tuple[int, str]:
    """在 ``env`` 的 ``WING_HOME`` 上再起一个网关，等它自己退出。

    返回 ``(退出码, stdout+stderr)``。进程一直不退出 ⇒ 锁没有拦住它（今天的双实例
    形态）——超时判失败，并由自己收掉进程。
    """
    binary = env.gateway_bin
    assert binary is not None
    proc = await asyncio.create_subprocess_exec(
        str(binary),
        "-p",
        str(port),
        cwd=str(env.root),
        env=env.env_vars(),
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.STDOUT,
    )
    try:
        out, _ = await asyncio.wait_for(proc.communicate(), LOCKED_OUT_TIMEOUT)
    except TimeoutError:
        proc.kill()
        await proc.wait()
        pytest.fail(
            f"a second gateway on the same WING_HOME stayed alive for "
            f"{LOCKED_OUT_TIMEOUT:.0f}s (port {port}): the instance lock did not "
            "stop it"
        )
    assert proc.returncode is not None
    return proc.returncode, out.decode("utf-8", "replace")


@pytest.mark.asyncio
async def test_second_gateway_on_the_same_wing_home_is_locked_out(
    probe: Probe,
) -> None:
    env = probe.env
    holder = env.process
    assert holder is not None and holder.pid is not None
    assert env.port is not None

    code, output = await _run_locked_out_gateway(env, reserve_port())

    assert code == INSTANCE_LOCKED, (
        f"expected exit code {INSTANCE_LOCKED} from the locked-out gateway:\n{output}"
    )
    assert str(env.wing_home / "core") in output, output  # 是哪个数据目录
    assert f"pid {holder.pid}" in output, output
    assert f"{DEFAULT_HOST}:{env.port}" in output, output
    assert "WING_HOME" in output, output

    # 被拒的第二个进程不碰占位者：进程还在、health 照常
    assert holder.poll() is None
    health = await probe.driver_required.http.health()
    assert health["status"] == "ok"


@pytest.mark.asyncio
async def test_gateway_on_another_wing_home_starts_while_the_first_is_locked(
    probe: Probe, tmp_path: Path
) -> None:
    """锁只按 ``WING_HOME`` 认人：另一个数据目录照常起（全部 probe 场景的前提）。"""
    first = probe.env
    assert first.process is not None and first.port is not None

    async with ProbeEnv(tmp_path / "second-home") as second:
        assert second.port is not None and second.port != first.port
        # 起得来 = 健康检查 + 身份核对都过了（ProbeEnv.start_gateway 的判据）
        assert second.process is not None and second.process.poll() is None

    # 第二个 env 收尾（SIGKILL）之后，第一个仍然健康
    assert first.process.poll() is None
    health = await probe.driver_required.http.health()
    assert health["status"] == "ok"
