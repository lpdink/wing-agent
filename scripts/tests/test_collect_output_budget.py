"""`scripts/collect_output.sh --budget` 的分档公式。

`make test` 四组并行时，Python / Rust / Go 单测各自按「我独占整机」配并行度会把机器压到两倍以上
超订，**每一组都变慢**。份额的算法只声明一次（`scripts/collect_output.sh` 的 `SHARE`），
`--budget` 就是给这条公式留的出口（`scripts/bench_tests.py --selftest` 的消费口）。

断言的边界（核数 → 份额）：1→2、6→2、9→3、12→4、64→4，即 `核数/3`、下界 2、上界 4；串行模式
（`WING_TEST_SERIAL=1`）不设预算。核数用 PATH 前置的假 `getconf` 注入，`TMPDIR` 指到 tmp
目录——`--budget` 也会建日志目录，不碰宿主机真实的 `/tmp/wing-*-logs-*`。

与 `scripts/bench_tests.py --selftest` 的分工：那边按**宿主机真实**核数钉一次（跑 `make
check-python` 就会过一遍），这里注入核数把下限 / 上界 / 中间值三个分支都走到。
"""

from __future__ import annotations

import shutil
import subprocess
from pathlib import Path

import pytest
from _repo_support import REPO_ROOT, fake_getconf_env

SCRIPT = REPO_ROOT / "scripts" / "collect_output.sh"


def budget(tmp_path: Path, cores: int, **env: str) -> str:
    tmp_base = tmp_path / "tmp"
    tmp_base.mkdir(exist_ok=True)
    result = subprocess.run(
        ["bash", str(SCRIPT), "--budget"],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        env=fake_getconf_env(tmp_path, cores, TMPDIR=str(tmp_base), **env),
        check=False,
    )
    assert result.returncode == 0, result.stderr
    return result.stdout.strip()


@pytest.fixture(autouse=True)
def _require_script() -> None:
    if not SCRIPT.is_file():
        pytest.skip("scripts/collect_output.sh absent")
    if shutil.which("bash") is None:
        pytest.skip("bash is not installed")


@pytest.mark.parametrize(
    ("cores", "share"), [(1, "2"), (6, "2"), (9, "3"), (12, "4"), (64, "4")]
)
def test_share_has_a_floor_of_two_and_a_cap_of_four(
    tmp_path: Path, cores: int, share: str
) -> None:
    assert budget(tmp_path, cores) == share


def test_serial_mode_takes_no_budget(tmp_path: Path) -> None:
    assert budget(tmp_path, 8, WING_TEST_SERIAL="1").startswith("(serial")
