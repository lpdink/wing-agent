"""同一个 checkout 里并发两轮 `make test`：一轮的退出码不得被另一轮伪造。

`scripts/collect_output.sh` 把日志目录按 checkout 分开（`cksum(ROOT)`），堵住了跨
worktree 的那一半；**同一个 checkout 内**的两轮曾经共用同一批 `*.code` / `*.log`：
后起跑的那轮的 `rm -f *.code`（清掉前一轮已经写下的退出码）与就地截断的 `>*.log`
会把前一轮的判据改掉，而结论块是从 `cat …/${label}.code` 读的——读到的可能是
「另一轮刚写下的 exit=0」。issue #287：A 的 `python` 组 `exit=1`，A 的结论块却印
「✅ 全部通过」。

这里在 tmp 里造一个受控 checkout（脚本副本 + 只认 `PY_*` 环境变量的 Makefile），
并发起两轮：A 的 `python` 组失败，B 全绿。**时序不靠 sleep 猜**：A 的 `probe` 组
等一个由本测试在「B 跑完之后」才建出来的标记文件，因此 A 的结论块必然在 B 写完
自己的 `.code` 之后才出——正是撞车的那一刻，且整条用例 ≈ 0.3 s。

断言的边界：A 的结论块必须是「❌ …失败」而不是「✅ 全部通过」；两轮的
「本轮日志：<dir>」指向两个不同且都还在的 run 目录（每个 checkout 只留最近
`KEEP_RUNS=5` 轮，两轮都在窗口里）。
"""

from __future__ import annotations

import re
import shutil
import subprocess
from pathlib import Path

import pytest
from _support import REPO_ROOT, fake_getconf_env

SCRIPT = REPO_ROOT / "scripts" / "collect_output.sh"

#: 受控 Makefile：三组只睡 / 退出，不碰仓库任何东西。`PY_*` / `WAIT_FOR` 从环境里来
#: （`?=` 只在本轮没传时给默认值）。
MAKEFILE = """\
PY_SLEEP ?= 0.05
PY_CODE ?= 0
WAIT_FOR ?=

test:
\t@bash scripts/collect_output.sh test

test-python:
\t@sleep $(PY_SLEEP); exit $(PY_CODE)

test-probe:
\t@while [ -n "$(WAIT_FOR)" ] && [ ! -f "$(WAIT_FOR)" ]; do sleep 0.05; done; exit 0

test-rust:
\t@sleep 0.05; exit 0
"""


@pytest.fixture(autouse=True)
def _require_runner() -> None:
    if not SCRIPT.is_file():
        pytest.skip("scripts/collect_output.sh absent")
    if shutil.which("bash") is None or shutil.which("make") is None:
        pytest.skip("bash / make is not installed")


def _checkout(tmp_path: Path) -> Path:
    """一个最小的 checkout：只有脚本副本与受控 Makefile（脚本按 `dirname $0/..` 找根）。"""
    checkout = tmp_path / "checkout"
    (checkout / "scripts").mkdir(parents=True)
    shutil.copy2(SCRIPT, checkout / "scripts" / "collect_output.sh")
    (checkout / "Makefile").write_text(MAKEFILE, encoding="utf-8")
    return checkout


def test_concurrent_runs_do_not_share_exit_codes(tmp_path: Path) -> None:
    checkout = _checkout(tmp_path)
    tmp_base = tmp_path / "tmp"
    tmp_base.mkdir()
    release = tmp_path / "b-finished"

    def env(**extra: str) -> dict[str, str]:
        # TMPDIR 指到 tmp：不碰宿主机真实的 wing-*-logs-*；fake_getconf_env 顺带清掉
        # WING_TEST_SERIAL / WING_TEST_BUDGET_* 等并行旋钮，免得宿主机环境影响时序。
        return fake_getconf_env(tmp_path, 8, TMPDIR=str(tmp_base), **extra)

    # A：python 组 exit=1，probe 组卡在标记文件上（结论块因此晚于 B 落下）。
    a = subprocess.Popen(
        ["make", "test"],
        cwd=checkout,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        env=env(PY_CODE="1", WAIT_FOR=str(release)),
    )
    try:
        # B：全绿，同一秒里同一个 checkout 起跑。
        b = subprocess.run(
            ["make", "test"],
            cwd=checkout,
            capture_output=True,
            text=True,
            env=env(),
            timeout=120,
            check=False,
        )
        release.write_text("", encoding="utf-8")
        a_out, _ = a.communicate(timeout=120)
    finally:
        if a.poll() is None:  # 用例自己在断言前炸了：别留一个卡住的 make
            a.kill()
            a.communicate()

    assert b.returncode == 0, b.stdout + b.stderr
    assert "✅ make test 全部通过" in b.stdout

    # 判据本身：A 的 python 组失败，结论块必须这么说（develop 上报的是「✅ 全部通过」）。
    assert "❌ make test 失败" in a_out, a_out
    assert "未通过（python" in a_out, a_out
    assert "✅ make test 全部通过" not in a_out, a_out
    assert a.returncode != 0

    # 现场可认领：两轮各印出自己的 run 目录，且是两个都还在的目录。
    a_dir = re.search(r"^本轮日志：(.+)$", a_out, re.MULTILINE)
    b_dir = re.search(r"^本轮日志：(.+)$", b.stdout, re.MULTILINE)
    assert a_dir is not None and b_dir is not None, a_out
    assert a_dir.group(1) != b_dir.group(1)
    assert Path(a_dir.group(1)).is_dir() and Path(b_dir.group(1)).is_dir()
    # 两轮的退出码各归各的：A 的 python 组失败（make 的退出码是 2），B 的是 0。
    assert Path(a_dir.group(1), "python.code").read_text().strip() != "0"
    assert Path(b_dir.group(1), "python.code").read_text().strip() == "0"
