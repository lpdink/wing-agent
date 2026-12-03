"""覆盖率采集在**收尾**路径上的契约：SIGKILL 之前必须先把数据刷盘。

背景：coverage 只在进程退出时落盘，而 probe 的快收尾是 SIGKILL —— 少了刷盘这一步，
每个网关收集到的数据整份丢掉，采集看起来"跑过了"却什么也没有（静默降级，最坏的
那种）。``WING_PROBE_COVERAGE=1`` 时 probe 先发刷盘信号、再按原样组杀；本文件把这条
链路钉在外部可观察量上：日志里的刷盘标记、退出码仍是 SIGKILL、数据里真的有执行行。

另外钉住三个模块间的常量一致性：``wing_probe.env``（收尾侧）与
``scripts/ci/probe_coverage_boot.py`` + ``scripts/ci/probe_coverage.py``（采集侧）
分居两个包，引导脚本必须能被独立拷进 ``PYTHONPATH``（不能 import wing_probe），
所以环境变量名与信号只能各写一份 —— 漂移由断言挡掉。
"""

from __future__ import annotations

import ast
import os
import subprocess
import sys
from pathlib import Path
from typing import Any

import pytest

import wing_probe.env as env_module

#: 仓库根。两个采集侧脚本住在仓库的 ``scripts/ci/``：安装到 site-packages 后它们不在，
#: 依赖它们的用例会以 ``missing ...`` 明确失败（而不是静默跳过）。
REPO_ROOT = Path(__file__).resolve().parents[3]
BOOT_SCRIPT = REPO_ROOT / "scripts" / "ci" / "probe_coverage_boot.py"
RUNNER_SCRIPT = REPO_ROOT / "scripts" / "ci" / "probe_coverage.py"


def _module_constants(path: Path) -> dict[str, Any]:
    """取脚本顶层的字面量常量赋值（不执行脚本：它 import coverage、还带副作用）。"""
    tree = ast.parse(path.read_text(encoding="utf-8"))
    values: dict[str, Any] = {}
    for node in tree.body:
        if not isinstance(node, ast.Assign) or len(node.targets) != 1:
            continue
        target = node.targets[0]
        if not isinstance(target, ast.Name):
            continue
        try:
            values[target.id] = ast.literal_eval(node.value)
        except ValueError:
            continue  # signal.SIGUSR1 这类表达式在后面单独解析
    return values


def _signal_member(path: Path, name: str) -> str | None:
    """取 ``NAME = signal.SIGXXX`` 形式赋值里的成员名（不 import 脚本）。"""
    tree = ast.parse(path.read_text(encoding="utf-8"))
    for node in tree.body:
        if not isinstance(node, ast.Assign) or len(node.targets) != 1:
            continue
        target = node.targets[0]
        if not isinstance(target, ast.Name) or target.id != name:
            continue
        value = node.value
        if (
            isinstance(value, ast.Attribute)
            and isinstance(value.value, ast.Name)
            and value.value.id == "signal"
        ):
            return value.attr
    return None


def test_coverage_env_name_is_shared_by_all_three_places() -> None:
    """``WING_PROBE_COVERAGE`` 在收尾侧与两个采集侧脚本里必须是同一个名字。"""
    assert BOOT_SCRIPT.is_file(), f"missing {BOOT_SCRIPT}"
    assert RUNNER_SCRIPT.is_file(), f"missing {RUNNER_SCRIPT}"
    boot = _module_constants(BOOT_SCRIPT)
    runner = _module_constants(RUNNER_SCRIPT)
    assert boot["COVERAGE_ENV"] == env_module.COVERAGE_ENV, boot["COVERAGE_ENV"]
    assert runner["COVERAGE_ENV"] == env_module.COVERAGE_ENV, runner["COVERAGE_ENV"]


def test_flush_signal_is_shared_by_probe_and_bootstrap() -> None:
    """刷盘信号同理：probe 发什么，引导脚本就得注册什么。"""
    assert _signal_member(BOOT_SCRIPT, "FLUSH_SIGNAL") == (
        env_module.COVERAGE_FLUSH_SIGNAL.name
    )


def test_coverage_enabled_reads_the_switch(monkeypatch: pytest.MonkeyPatch) -> None:
    """只认显式的开启值；缺省 / 假值一律关（采集不能默认打开——它会拖慢每个网关）。"""
    monkeypatch.delenv(env_module.COVERAGE_ENV, raising=False)
    assert not env_module.coverage_enabled()
    for value in ("0", "false", "no", " ", ""):
        monkeypatch.setenv(env_module.COVERAGE_ENV, value)
        assert not env_module.coverage_enabled(), value
    for value in ("1", "true", "yes"):
        monkeypatch.setenv(env_module.COVERAGE_ENV, value)
        assert env_module.coverage_enabled(), value


@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_stop_flushes_coverage_before_killing(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """``stop()`` 采集开启时：数据落盘，退出码仍是 SIGKILL（被测语义不变）。"""
    coverage = pytest.importorskip("coverage")
    assert BOOT_SCRIPT.is_file(), f"missing {BOOT_SCRIPT}"

    raw = tmp_path / "raw"
    raw.mkdir()
    bootstrap = tmp_path / "bootstrap"
    bootstrap.mkdir()
    # sitecustomize 必须叫这个名字（site 模块按名字导入），内容与采集链路同一份。
    (bootstrap / "sitecustomize.py").write_bytes(BOOT_SCRIPT.read_bytes())
    rcfile = tmp_path / "coveragerc"
    rcfile.write_text(
        "[run]\n"
        f"data_file = {raw / '.coverage'}\n"
        "branch = true\n"
        "parallel = true\n"
        "source =\n"
        "    wing\n",
        encoding="utf-8",
    )

    from wing_probe import ProbeEnv

    monkeypatch.setenv(env_module.COVERAGE_ENV, "1")
    env = await ProbeEnv.start(
        tmp_path / "probe",
        env_overrides={
            "COVERAGE_PROCESS_START": str(rcfile),
            "PYTHONPATH": str(bootstrap),
            env_module.COVERAGE_ENV: "1",
        },
    )
    process = env.process
    assert process is not None
    await env.stop()

    log = env.log_tail(max_lines=200)
    assert "--- probe: coverage flush ---" in log, log
    assert "--- probe: gateway exited (code=-9) ---" in log, log

    cov = coverage.Coverage(config_file=str(rcfile), data_file=str(raw / ".coverage"))
    cov.combine()
    measured = cov.get_data().measured_files()
    assert measured, "no coverage data was written before the gateway was killed"
    assert any("/wing/" in name for name in measured), sorted(measured)[:5]
    assert any(name.endswith("/wing/gateway/server.py") for name in measured), (
        "the gateway's own modules are missing from the collected data"
    )


def test_worker_flushes_coverage_before_reporting_completion(tmp_path: Path) -> None:
    coverage = pytest.importorskip("coverage")
    source = tmp_path / "observed.py"
    source.write_text("observed = 42\n", encoding="utf-8")
    directory = tmp_path / "raw"
    directory.mkdir()
    data_file = directory / ".coverage"
    config = tmp_path / "coveragerc"
    config.write_text(
        f"[run]\ndata_file = {data_file}\nbranch = true\nparallel = true\nsource = {tmp_path}\n",
        encoding="utf-8",
    )
    script = """\
import os
import runpy
import sys
from types import SimpleNamespace

runpy.run_path(sys.argv[1])
worker = SimpleNamespace(config=SimpleNamespace(workeroutput={}))
runpy.run_path(sys.argv[2])["pytest_sessionfinish"](worker)
os._exit(0)
"""
    env = dict(os.environ)
    env.pop("COVERAGE_FILE", None)
    env.update(COVERAGE_PROCESS_START=str(config), WING_PROBE_COVERAGE="1")
    subprocess.run(
        [
            sys.executable,
            "-c",
            script,
            str(source),
            str(Path(__file__).parents[1] / "conftest.py"),
        ],
        env=env,
        timeout=15,
        check=True,
    )
    measured = coverage.Coverage(config_file=str(config))
    measured.combine(strict=True)
    assert measured.get_data().lines(str(source)) == [1]
