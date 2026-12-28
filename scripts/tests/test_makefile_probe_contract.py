"""Makefile 的 probe 并行契约。

`make test-probe` 有三条被 CI 依赖的性质：

1. xdist 按**文件**派发（`--dist loadfile`）——probe 的场景隔离靠它，跨文件的时序耦合不得
   落进同一个 worker；
2. worker 数 = 1.5 × 核数、上限 32（probe 是延迟受限的，多给 worker 才快）；
3. 串行的三条路（核数解析成 1、`WING_TEST_SERIAL=1`、显式 `PROBE_WORKERS=1`）不带
   `-n` / `--dist`——逃生舱要的是原样的串行，不是「xdist 里只开一个 worker」。

断言方式：给 PATH 前置一个假 `getconf`（只回答核数），跑 `make -n test-probe` 读真实的
命令行产物。公式只在 Makefile 里声明一次，测试消费它的输出，不抄数字。
"""

from __future__ import annotations

import re
import shutil
import subprocess
from pathlib import Path

import pytest
from _repo_support import REPO_ROOT, fake_getconf_env

MAKEFILE = REPO_ROOT / "Makefile"
_WORKERS = re.compile(r"(?:^|\s)-n\s+(\d+)\b")


def probe_command(
    tmp_path: Path, cores: int, target: str = "test-probe", **env: str
) -> str:
    """`make -n test-probe` 在「n 核」下打印的命令行。"""
    if shutil.which("make") is None:
        pytest.skip("make is not installed")
    result = subprocess.run(
        ["make", "-n", target],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        env=fake_getconf_env(tmp_path, cores, **env),
        check=False,
    )
    assert result.returncode == 0, result.stderr
    return result.stdout


def worker_count(command: str) -> int | None:
    match = _WORKERS.search(command)
    return None if match is None else int(match.group(1))


@pytest.fixture(autouse=True)
def _require_makefile() -> None:
    if not MAKEFILE.is_file():
        pytest.skip("Makefile absent")


def test_probe_runs_one_and_a_half_workers_per_core(tmp_path: Path) -> None:
    assert worker_count(probe_command(tmp_path, 4)) == 6
    assert worker_count(probe_command(tmp_path, 8)) == 12
    assert worker_count(probe_command(tmp_path, 3)) == 4  # 3 + 1（整数除法）


def test_probe_workers_cap_at_thirty_two(tmp_path: Path) -> None:
    assert worker_count(probe_command(tmp_path, 24)) == 32  # 24 + 12 = 36 → 封顶
    assert worker_count(probe_command(tmp_path, 64)) == 32


def test_probe_distributes_by_file(tmp_path: Path) -> None:
    command = probe_command(tmp_path, 4)
    assert "--dist loadfile" in command
    assert "uv run --project libs/wing-probe " in command
    assert 'scripts/ci/go_probe.py --tree "' in command
    assert f'WING_BIN="{REPO_ROOT}/target/debug/wing"' in command
    assert f'--binary "{REPO_ROOT}/target/go/wing-gateway"' in command
    assert (
        f'--execution-report "{REPO_ROOT}/target/go/probe-go-execution.json"' in command
    )


def test_local_selection_requires_explicit_opt_out(tmp_path: Path) -> None:
    filtered = probe_command(tmp_path, 4, GO_PROBE_ARGS="-k gzip")
    assert "--execution-report" in filtered and "-k gzip" in filtered
    local = probe_command(tmp_path, 4, GO_PROBE_ARGS="-k gzip", GO_PROBE_STRICT="0")
    assert "--execution-report" not in local and "-k gzip" in local


def test_serial_paths_drop_xdist_entirely(tmp_path: Path) -> None:
    """三条串行路径都不带 `-n` / `--dist`。"""
    for command in (
        probe_command(tmp_path, 1),  # 核数解析成 1
        probe_command(tmp_path, 8, WING_TEST_SERIAL="1"),  # 逃生舱
        probe_command(tmp_path, 8, PROBE_WORKERS="1"),  # 显式覆盖
    ):
        assert worker_count(command) is None, command
        assert "--dist" not in command, command


def test_coverage_uses_the_same_worker_budget_and_separate_outputs(
    tmp_path: Path,
) -> None:
    command = probe_command(tmp_path, 4, "test-probe-cov")
    assert 'PROBE_WORKERS="6"' in command
    assert "scripts/ci/go_probe_coverage.py" in command
    assert f'--out-dir "{REPO_ROOT}/target/go/probe-coverage"' in command
    serial = probe_command(tmp_path, 4, "test-probe-cov", WING_TEST_SERIAL="1")
    assert 'PROBE_WORKERS="1"' in serial
