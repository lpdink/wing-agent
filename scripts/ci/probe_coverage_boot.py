"""probe 覆盖率采集的进程内引导（由 ``probe_coverage.py`` 拷成 ``sitecustomize.py``）。

**启动**不需要这份文件：coverage ≥ 7.7 自带 ``a1_coverage.pth``，只要
``COVERAGE_PROCESS_START`` 在环境里，任何 Python 进程（含网关子进程）在 ``site``
阶段就自动被追踪。``.pth`` 先于 ``sitecustomize`` 执行，因此这里的
``process_startup()`` 通常返回 ``None``——两种情况都用 ``Coverage.current()`` 兜住。

这份文件只负责**落盘时机**：coverage 在进程退出时才写数据，而 probe 的快收尾是
SIGKILL，不答这一手每个网关收集的数据会整份丢掉。``WING_PROBE_COVERAGE=1`` 时注册
一个刷盘信号的处理函数，probe 收尾先发它、再按原样组杀兜底。

环境变量缺席时它是**哑弹**，只该由 ``scripts/ci/probe_coverage.py`` 摆进 PYTHONPATH。
"""

from __future__ import annotations

import os
import signal
import sys

import coverage

#: 与 ``wing_probe.env.COVERAGE_ENV`` 同名：采集侧（本文件）与收尾侧（probe）共用。
COVERAGE_ENV = "WING_PROBE_COVERAGE"
#: 与 ``wing_probe.env.COVERAGE_FLUSH_SIGNAL`` 同名：probe 收尾时发它换数据落盘。
FLUSH_SIGNAL = signal.SIGUSR1

_cov = coverage.process_startup() or coverage.Coverage.current()


def _enabled() -> bool:
    value = os.environ.get(COVERAGE_ENV, "").strip().lower()
    return value not in ("", "0", "false", "no")


def _flush_and_die(signum: int, frame: object | None) -> None:
    """刷盘后以 SIGKILL 自杀。

    用 SIGKILL 而不是 ``os._exit``：退出码与被测进程该有的观测面（``-9``、不跑
    atexit / lifespan）与采集关闭时逐字一致。
    """
    if _cov is not None:
        _cov.stop()
        _cov.save()
    os.kill(os.getpid(), signal.SIGKILL)


if _cov is not None and _enabled():
    signal.signal(FLUSH_SIGNAL, _flush_and_die)
elif _enabled():  # pragma: no cover - 只在 coverage 配置缺失时走
    print(
        "probe coverage: no running coverage instance found; "
        "scenarios will run unmeasured",
        file=sys.stderr,
    )
