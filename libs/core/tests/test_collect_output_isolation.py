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

断言的四条边界（都是这条契约的看门人，缺一条就会有下一次无声的回归）：

1. 并发两轮：A 的结论块必须是「❌ …失败」而不是「✅ 全部通过」，两轮各印出自己的
   run 目录、各自的 `python.code` 互不影响；
2. 保留策略（`KEEP_RUNS=5`）：窗口之外**已结束**的 run 目录被裁掉，**还在跑**的那一轮
   不删（长跑的那一轮正是最需要现场的，它跑得越久越容易被后来的轮次挤出窗口）；
3. 时钟回拨：名字比本轮更晚的目录不删（本地时间戳在夏令时回拨那一小时会倒挂）；
4. `.code` 缺失：按失败记（fail-closed）并点明「本轮未写出 .code」，不拿 `tail`
   去读一个已经不存在的日志。
"""

from __future__ import annotations

import json
import os
import re
import shlex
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

check:
\t@bash scripts/collect_output.sh check

test-python check-python:
\t@sleep $(PY_SLEEP); exit $(PY_CODE)

test-probe:
\t@while [ -n "$(WAIT_FOR)" ] && [ ! -f "$(WAIT_FOR)" ]; do sleep 0.05; done; exit 0

test-rust check-rust:
\t@sleep 0.05; exit 0
"""

#: `python` 组跑完后把自己的 run 目录整个删掉——模拟「`.code` 缺失」那一支
#: （真实触发路径：极端并发下被后来的轮次裁掉，或本轮被超时杀掉）。
MAKEFILE_VANISHING_RUN_DIR = """\
test:
\t@bash scripts/collect_output.sh test

test-python:
\t@sleep 0.3; rm -rf "$$(ls -1dt $${TMPDIR}/wing-test-logs-*/*/ | head -1)"

test-probe:
\t@sleep 0.05; exit 0

test-rust:
\t@sleep 0.05; exit 0
"""


def makefile_overwriting_code(content: str) -> str:
    """串行的后续组改写前一组的 `.code`，稳定复现写入后的损坏。"""
    quoted = shlex.quote(content)
    return f"""\\
test:
\t@bash scripts/collect_output.sh test

check:
\t@bash scripts/collect_output.sh check

test-python check-python:
\t@exit 1

test-probe:
\t@run_dir=$$(ls -1dt $${{TMPDIR}}/wing-test-logs-*/*/ | head -1); printf '%b' {quoted} > "$$run_dir/python.code"; printf '%s' 00123 > "$$run_dir/python.dur"; printf '%s' 00123 > "$$run_dir/python.ms"

test-rust:
\t@exit 0

check-rust:
\t@run_dir=$$(ls -1dt $${{TMPDIR}}/wing-check-logs-*/*/ | head -1); printf '%b' {quoted} > "$$run_dir/python.code"; printf '%s' 00123 > "$$run_dir/python.dur"; printf '%s' 00123 > "$$run_dir/python.ms"
"""


@pytest.fixture(autouse=True)
def _require_runner() -> None:
    if not SCRIPT.is_file():
        pytest.skip("scripts/collect_output.sh absent")
    if shutil.which("bash") is None or shutil.which("make") is None:
        pytest.skip("bash / make is not installed")


def _checkout(tmp_path: Path, makefile: str = MAKEFILE) -> Path:
    """一个最小的 checkout：只有脚本副本与受控 Makefile（脚本按 `dirname $0/..` 找根）。"""
    checkout = tmp_path / "checkout"
    (checkout / "scripts").mkdir(parents=True)
    shutil.copy2(SCRIPT, checkout / "scripts" / "collect_output.sh")
    (checkout / "Makefile").write_text(makefile, encoding="utf-8")
    return checkout


def _env(tmp_path: Path, tmp_base: Path, **extra: str) -> dict[str, str]:
    """`TMPDIR` 指到 tmp（不碰宿主机真实的 `wing-*-logs-*`）；`fake_getconf_env` 顺带清掉
    `WING_TEST_SERIAL` / `WING_TEST_BUDGET_*` 等并行旋钮，免得宿主机环境影响时序。"""
    return fake_getconf_env(tmp_path, 8, TMPDIR=str(tmp_base), **extra)


def _run_round(
    checkout: Path,
    tmp_path: Path,
    tmp_base: Path,
    mode: str = "test",
    **extra: str,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["make", mode],
        cwd=checkout,
        capture_output=True,
        text=True,
        env=_env(tmp_path, tmp_base, **extra),
        timeout=120,
        check=False,
    )


def _run_dir(output: str) -> Path:
    """结论块里印出来的「本轮日志：<dir>」。"""
    match = re.search(r"^本轮日志：(.+)$", output, re.MULTILINE)
    assert match is not None, output
    return Path(match.group(1))


def _base_dir(checkout: Path, tmp_path: Path, tmp_base: Path) -> Path:
    """问脚本自己算出来的 BASE_DIR：`--budget` 只建它（记 root 用）、不产 run 目录。"""
    budget = subprocess.run(
        ["bash", "scripts/collect_output.sh", "--budget"],
        cwd=checkout,
        capture_output=True,
        text=True,
        env=_env(tmp_path, tmp_base),
        timeout=120,
        check=False,
    )
    assert budget.returncode == 0, budget.stderr
    bases = list(tmp_base.glob("wing---budget-logs-*"))
    assert len(bases) == 1, bases
    base = bases[0].with_name(bases[0].name.replace("---budget-", "-test-"))
    base.mkdir(parents=True, exist_ok=True)  # `--budget` 不产 run 目录，也就没建它
    return base


def _kept(base: Path) -> list[str]:
    return sorted(entry.name for entry in base.iterdir() if entry.is_dir())


def test_concurrent_runs_do_not_share_exit_codes(tmp_path: Path) -> None:
    checkout = _checkout(tmp_path)
    tmp_base = tmp_path / "tmp"
    tmp_base.mkdir()
    release = tmp_path / "b-finished"

    # A：python 组 exit=1，probe 组卡在标记文件上（结论块因此晚于 B 落下）。
    a = subprocess.Popen(
        ["make", "test"],
        cwd=checkout,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        env=_env(tmp_path, tmp_base, PY_CODE="1", WAIT_FOR=str(release)),
    )
    try:
        # B：全绿，同一秒里同一个 checkout 起跑。
        b = subprocess.run(
            ["make", "test"],
            cwd=checkout,
            capture_output=True,
            text=True,
            env=_env(tmp_path, tmp_base),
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
    a_dir, b_dir = _run_dir(a_out), _run_dir(b.stdout)
    assert a_dir != b_dir
    assert a_dir.is_dir() and b_dir.is_dir()
    # 两轮的退出码各归各的：A 的 python 组失败（make 的退出码是 2），B 的是 0。
    assert (a_dir / "python.code").read_text().strip() != "0"
    assert (b_dir / "python.code").read_text().strip() == "0"


@pytest.mark.parametrize("mode", ["test", "check"])
def test_parallel_failure_is_reported_for_each_make_entrypoint(
    tmp_path: Path, mode: str
) -> None:
    checkout = _checkout(tmp_path)
    tmp_base = tmp_path / "tmp"
    tmp_base.mkdir()

    run = _run_round(checkout, tmp_path, tmp_base, mode=mode, PY_CODE="1")

    assert run.returncode != 0
    assert f"❌ make {mode} 失败" in run.stdout
    assert "未通过（python" in run.stdout
    assert "✅ make " + mode + " 全部通过" not in run.stdout


@pytest.mark.parametrize(
    ("content", "expected_reason"),
    [
        ("", "本轮 .code 无效"),
        ("oops", "本轮 .code 无效"),
        (r"0\n2\n", "本轮 .code 无效"),
        (r"256\n", "本轮 .code 无效"),
        (r"00\n", "本轮 .code 无效"),
    ],
)
def test_invalid_code_file_fails_closed_and_report_is_parseable(
    tmp_path: Path, content: str, expected_reason: str
) -> None:
    checkout = _checkout(tmp_path, makefile=makefile_overwriting_code(content))
    tmp_base = tmp_path / "tmp"
    tmp_base.mkdir()
    report = tmp_path / "report.json"

    run = _run_round(
        checkout,
        tmp_path,
        tmp_base,
        WING_TEST_SERIAL="1",
        WING_TEST_REPORT=str(report),
    )

    assert run.returncode != 0
    assert "✅ make test 全部通过" not in run.stdout
    assert expected_reason in run.stdout
    assert "integer expression expected" not in run.stdout
    data = json.loads(report.read_text(encoding="utf-8"))
    python_entry = next(entry for entry in data["groups"] if entry["label"] == "python")
    assert python_entry["code"] == 1
    assert python_entry["ms"] == 0


@pytest.mark.parametrize(("content", "expected_code"), [(r"7\n", 7), (r"255\n", 255)])
def test_valid_nonzero_code_is_preserved(
    tmp_path: Path, content: str, expected_code: int
) -> None:
    checkout = _checkout(tmp_path, makefile=makefile_overwriting_code(content))
    tmp_base = tmp_path / "tmp"
    tmp_base.mkdir()
    report = tmp_path / "report.json"

    run = _run_round(
        checkout,
        tmp_path,
        tmp_base,
        WING_TEST_SERIAL="1",
        WING_TEST_REPORT=str(report),
    )

    assert run.returncode != 0
    assert f"失败（exit={expected_code}）" in run.stdout
    data = json.loads(report.read_text(encoding="utf-8"))
    codes = {entry["label"]: entry["code"] for entry in data["groups"]}
    assert codes["python"] == expected_code


def test_retention_prunes_finished_runs_but_spares_the_running_one(
    tmp_path: Path,
) -> None:
    checkout = _checkout(tmp_path)
    tmp_base = tmp_path / "tmp"
    tmp_base.mkdir()
    base = _base_dir(checkout, tmp_path, tmp_base)

    # 7 个「已结束」的旧 run 目录（没有 pid 文件 ⇒ 不判活）＋ 1 个还在跑的
    # （pid 是 pytest 自己，活着）。
    finished = [base / f"20260101-00000{i}-1" for i in range(7)]
    for entry in finished:
        entry.mkdir()
        (entry / "python.code").write_text("0\n", encoding="utf-8")
    running = base / "20250101-000000-1"
    running.mkdir()
    (running / "pid").write_text(f"{os.getpid()}\n", encoding="utf-8")

    run = _run_round(checkout, tmp_path, tmp_base)
    assert run.returncode == 0, run.stdout + run.stderr
    current = _run_dir(run.stdout)

    # 窗口 5 个（本轮 + 最新 4 个旧目录）；更老的 3 个被裁；还在跑的那个虽然排在窗口
    # 之外，但因为有活 pid 而保住。
    assert _kept(base) == sorted(
        [current.name, running.name, *(entry.name for entry in finished[3:])]
    )
    # 被裁掉的是真删（连文件一起），留下的目录内容没被动过。
    assert not any(entry.exists() for entry in finished[:3])
    assert (finished[-1] / "python.code").read_text().strip() == "0"


def test_retention_never_deletes_a_run_newer_than_the_current_one(
    tmp_path: Path,
) -> None:
    """时钟回拨（或夏令时回退那一小时）：名字比本轮更晚的目录不是「旧的」，不删。"""
    checkout = _checkout(tmp_path)
    tmp_base = tmp_path / "tmp"
    tmp_base.mkdir()
    base = _base_dir(checkout, tmp_path, tmp_base)

    future = [base / f"29991231-2359{i:02d}-1" for i in range(6)]
    for entry in future:
        entry.mkdir()

    run = _run_round(checkout, tmp_path, tmp_base)
    assert run.returncode == 0, run.stdout + run.stderr
    current = _run_dir(run.stdout)

    # 6 个未来目录 + 本轮，全都在；本轮目录不会被自己的清理删掉。
    assert current.is_dir()
    assert all(entry.is_dir() for entry in future)


def test_missing_code_file_fails_closed_and_says_so(tmp_path: Path) -> None:
    checkout = _checkout(tmp_path, makefile=MAKEFILE_VANISHING_RUN_DIR)
    tmp_base = tmp_path / "tmp"
    tmp_base.mkdir()

    run = _run_round(checkout, tmp_path, tmp_base)

    # fail-closed：三组都没写出 .code（run 目录被删了），一律按失败记。
    assert run.returncode != 0
    assert "✅ make test 全部通过" not in run.stdout
    assert "❌ make test 失败：3/3 组未通过（python、probe、rust" in run.stdout
    # 与「跑完但失败」区分开：进展行、失败详情头部、结论块逐组行三处都点明。
    assert "失败（本轮未写出 .code）" in run.stdout
    assert "（本轮未写出 .code，按失败记）" in run.stdout
    assert run.stdout.count("← 本轮未写出 .code") == 3
    # 日志文件也不在了：直接说明，不 `tail` 一个不存在的文件。
    assert "本轮日志文件也不存在" in run.stdout
    assert "最后 100 行输出" not in run.stdout
