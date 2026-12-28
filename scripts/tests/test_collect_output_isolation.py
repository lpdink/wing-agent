"""同一个 checkout 里并发两轮 `make test`：一轮的退出码不得被另一轮伪造。

`scripts/collect_output.sh` 把日志目录按 checkout 分开（`cksum(ROOT)`），堵住了跨
worktree 的那一半；**同一个 checkout 内**的两轮曾经共用同一批 `*.code` / `*.log`：
后起跑的那轮的 `rm -f *.code`（清掉前一轮已经写下的退出码）与就地截断的 `>*.log`
会把前一轮的判据改掉，而结论块是从 `cat …/${label}.code` 读的——读到的可能是
「另一轮刚写下的 exit=0」。issue #287：A 的 `python` 组 `exit=1`，A 的结论块却印
「✅ 全部通过」。

测试通过临时 checkout 和受控 Makefile 检查并行轮次、各门禁失败和日志保留策略。
同树并发用例先等 A 启动 Python probe，B 完成后才放行 A，因此 A 的结论块在 B 写完
自己的 `.code` 之后才出。两轮的 Go 二进制和执行报告也必须各自保留。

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
import shutil
import subprocess
from pathlib import Path

import pytest
from _repo_support import REPO_ROOT, fake_getconf_env, wait_until_sync

SCRIPT = REPO_ROOT / "scripts" / "collect_output.sh"

MAKEFILE = """\
PY_CODE ?= 0
PROBE_PY_CODE ?= 0
PROBE_GO_CODE ?= 0
GO_CODE ?= 0
GO_RACE_CODE ?= 0
GO_CHECK_CODE ?= 0
TRACE ?= /dev/null
GO_OUT := $(CURDIR)/target/go

.PHONY: test check test-python test-rust test-probe test-probe-go build-probe-wing build-go \\
        test-go test-go-race check-python check-rust check-go

test check:
\t@bash scripts/collect_output.sh $@

test-python:
\t@echo "python:$${WING_TEST_BUDGET_PYTEST:-unset}" >> "$(TRACE)"
\t@i=0; while [ -n "$$PROBE_READY" ] && [ ! -f "$$PROBE_READY" ]; do \\
\t    [ "$$i" -lt 200 ] || exit 1; i=$$((i + 1)); sleep 0.05; done
\t@exit $(PY_CODE)

test-rust:
\t@echo "rust:$${WING_TEST_BUDGET_RUST:-unset}" >> "$(TRACE)"

test-go:
\t@echo "go:$${GOMAXPROCS:-unset}" >> "$(TRACE)"
\t@exit $(GO_CODE)

test-go-race:
\t@echo "go-race:$${GOMAXPROCS:-unset}" >> "$(TRACE)"
\t@exit $(GO_RACE_CODE)

check-python check-rust:
\t@echo "$@" >> "$(TRACE)"

check-go:
\t@echo "$@:$${GOMAXPROCS:-unset}" >> "$(TRACE)"
\t@exit $(GO_CHECK_CODE)

build-probe-wing:
\t@echo cli >> "$(TRACE)"

test-probe: build-probe-wing
\t@printf '%s\\n' '[wing-probe] Python'
\t@echo 'python probe start' >> "$(TRACE)"
\t@if [ -n "$$PROBE_READY" ]; then touch "$$PROBE_READY"; fi
\t@while [ -n "$$WAIT_FOR" ] && [ ! -f "$$WAIT_FOR" ]; do sleep 0.05; done
\t@printf '%s\\n' ' [wing-probe] Go' '[wing-probe] Go '
\t@if [ $(PROBE_PY_CODE) -eq 0 ]; then echo '===== 17 passed in 0.01s ====='; fi
\t@echo 'python probe end' >> "$(TRACE)"
\t@exit $(PROBE_PY_CODE)

build-go:
\t@mkdir -p "$(GO_OUT)"
\t@printf '%s\\n' "$${ROUND_NAME:-single}" > "$(GO_OUT)/wing-gateway"

test-probe-go: build-go build-probe-wing
\t@printf '%s\\n' '[wing-probe] Go'
\t@test "$(GO_PROBE_STRICT)" = 1
\t@echo 'go probe' >> "$(TRACE)"
\t@if [ $(PROBE_GO_CODE) -eq 2 ]; then exit 2; fi
\t@printf '{"round":"%s"}\\n' "$$(cat "$(GO_OUT)/wing-gateway")" > "$(GO_OUT)/probe-go-execution.json"
\t@if [ $(PROBE_GO_CODE) -eq 0 ]; then echo '29 passed, 1 skipped in 0.02s'; \\
\t    else echo '===== 4 failed, 25 passed, 1 skipped in 0.02s ====='; fi
\t@exit $(PROBE_GO_CODE)
"""

# Wait for the other groups to write their status files before simulating log loss.
MAKEFILE_VANISHING_RUN_DIR = MAKEFILE.replace(
    "\t@exit $(PY_CODE)",
    '\t@set -- "$$TMPDIR"/wing-test-logs-*/*/; '
    'while [ ! -f "$$1/probe.code" ] || [ ! -f "$$1/rust.code" ] || [ ! -f "$$1/go.code" ]; '
    'do sleep 0.05; done; rm -rf "$$1"',
)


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
    env = fake_getconf_env(tmp_path, 8)
    for name in ("GOMAXPROCS", "MAKEFLAGS", "MFLAGS", "WING_TEST_REPORT"):
        env.pop(name, None)
    env.update(TMPDIR=str(tmp_base), **extra)
    return env


def _run_round(
    checkout: Path,
    tmp_path: Path,
    tmp_base: Path,
    mode: str = "test",
    *,
    make_args: tuple[str, ...] = (),
    **extra: str,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["make", *make_args, mode],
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
    tmp_base = tmp_path / "tmp space $d `tick` \"quote\" 'single' & #; \\ end"
    tmp_base.mkdir()
    release = tmp_path / "b-finished"
    ready = tmp_path / "a-probe-started"

    # A：python 组 exit=1，probe 组卡在标记文件上（结论块因此晚于 B 落下）。
    a = subprocess.Popen(
        ["make", "test"],
        cwd=checkout,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        env=_env(
            tmp_path,
            tmp_base,
            PY_CODE="1",
            WAIT_FOR=str(release),
            PROBE_READY=str(ready),
            ROUND_NAME="a",
        ),
    )
    try:
        assert wait_until_sync(ready.is_file, timeout=10)
        assert wait_until_sync(
            lambda: any(tmp_base.glob("wing-test-logs-*/*/python.code")), timeout=10
        )
        b = _run_round(checkout, tmp_path, tmp_base, ROUND_NAME="b")
    finally:
        release.touch()
        try:
            a_out, _ = a.communicate(timeout=120)
        except subprocess.TimeoutExpired:
            a.kill()
            a.communicate()
            raise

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
    for run_dir, name in ((a_dir, "a"), (b_dir, "b")):
        assert (run_dir / "go" / "wing-gateway").read_text().strip() == name
        assert json.loads((run_dir / "go" / "probe-go-execution.json").read_text()) == {
            "round": name
        }


@pytest.mark.parametrize("serial", ["0", "1"])
def test_test_runs_both_probes_in_one_make_and_reports_both(
    tmp_path: Path, serial: str
) -> None:
    checkout = _checkout(tmp_path)
    tmp_base = checkout / "relative tmp"
    tmp_base.mkdir()
    trace = tmp_path / "trace"
    report = tmp_path / "report.json"
    default_out = tmp_path / "wrong-go-out"
    run = _run_round(
        checkout,
        tmp_path,
        Path(tmp_base.name),
        make_args=("-j4", f"GO_OUT={default_out}", "GO_PROBE_STRICT=0"),
        TRACE=str(trace),
        WING_TEST_SERIAL=serial,
        WING_TEST_REPORT=str(report),
        PROBE_READY=str(tmp_path / "probe-ready") if serial == "0" else "",
    )
    assert run.returncode == 0, run.stdout + run.stderr
    assert "make -k -j1 test-probe test-probe-go " in run.stdout
    assert not default_out.exists()
    run_dir = _run_dir(run.stdout)
    assert run_dir.is_absolute() and run_dir.is_relative_to(tmp_base)
    assert (run_dir / "go" / "probe-go-execution.json").is_file()
    events = trace.read_text().splitlines()
    probe_events = ["cli", "python probe start", "python probe end", "go probe"]
    if serial == "1":
        assert events == [
            "python:unset",
            *probe_events,
            "rust:unset",
            "go:unset",
            "go-race:unset",
        ]
    else:
        assert [line for line in events if line in probe_events] == probe_events
        assert {line for line in events if line not in probe_events} == {
            "python:2",
            "rust:2",
            "go:2",
            "go-race:2",
        }
        assert events.index("go:2") < events.index("go-race:2")
    groups = {
        group["label"]: group for group in json.loads(report.read_text())["groups"]
    }
    assert set(groups) == {"python", "probe", "rust", "go"}
    stats = "Python: 17 passed in 0.01s | Go: 29 passed, 1 skipped in 0.02s"
    assert stats in run.stdout
    assert groups["probe"]["stat"] == stats
    assert all(group["code"] == 0 and group["ms"] > 0 for group in groups.values())


@pytest.mark.parametrize(
    ("failure", "failed_group"),
    [
        ("GO_CODE=1", "go"),
        ("GO_RACE_CODE=1", "go"),
        ("PROBE_PY_CODE=1", "probe"),
        ("PROBE_GO_CODE=1", "probe"),
        ("PROBE_GO_CODE=2", "probe"),
    ],
)
def test_test_retains_each_failure_and_attempts_both_targets(
    tmp_path: Path, failure: str, failed_group: str
) -> None:
    checkout = _checkout(tmp_path)
    tmp_base = tmp_path / "tmp"
    tmp_base.mkdir()
    trace = tmp_path / "trace"
    run = _run_round(
        checkout, tmp_path, tmp_base, make_args=(failure,), TRACE=str(trace)
    )
    assert run.returncode != 0, run.stdout + run.stderr
    assert f"1/4 组未通过（{failed_group}，" in run.stdout
    assert (_run_dir(run.stdout) / f"{failed_group}.code").read_text().strip() != "0"
    events = trace.read_text().splitlines()
    assert events.index("go:2") < events.index("go-race:2")
    assert events.index("python probe end") < events.index("go probe")
    python_stats = (
        "无 pytest 汇总" if failure == "PROBE_PY_CODE=1" else "17 passed in 0.01s"
    )
    go_stats = {
        "PROBE_GO_CODE=1": "4 failed, 25 passed, 1 skipped in 0.02s",
        "PROBE_GO_CODE=2": "无 pytest 汇总",
    }.get(failure, "29 passed, 1 skipped in 0.02s")
    assert f"Python: {python_stats} | Go: {go_stats}" in run.stdout


def test_check_runs_all_groups_and_reports_go_failure(tmp_path: Path) -> None:
    checkout = _checkout(tmp_path)
    tmp_base = tmp_path / "tmp"
    tmp_base.mkdir()
    trace = tmp_path / "trace"
    run = _run_round(
        checkout, tmp_path, tmp_base, "check", TRACE=str(trace), GO_CHECK_CODE="1"
    )
    assert run.returncode != 0, run.stdout + run.stderr
    assert "1/3 组未通过（go，" in run.stdout
    assert set(trace.read_text().splitlines()) == {
        "check-python",
        "check-rust",
        "check-go:2",
    }


def test_explicit_budgets_are_preserved(tmp_path: Path) -> None:
    checkout = _checkout(tmp_path)
    tmp_base = tmp_path / "tmp"
    tmp_base.mkdir()
    trace = tmp_path / "trace"
    run = _run_round(
        checkout,
        tmp_path,
        tmp_base,
        TRACE=str(trace),
        GOMAXPROCS="3",
        WING_TEST_BUDGET_PYTEST="4",
        WING_TEST_BUDGET_RUST="5",
    )
    assert run.returncode == 0, run.stdout + run.stderr
    assert {"go:3", "go-race:3", "python:4", "rust:5"} <= set(
        trace.read_text().splitlines()
    )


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

    # fail-closed：四组的 .code 随 run 目录消失，一律按失败记。
    assert run.returncode != 0
    assert "✅ make test 全部通过" not in run.stdout
    assert "❌ make test 失败：4/4 组未通过（python、probe、rust、go" in run.stdout
    # 与「跑完但失败」区分开：进展行、失败详情头部、结论块逐组行三处都点明。
    assert "失败（本轮未写出 .code）" in run.stdout
    assert "（本轮未写出 .code，按失败记）" in run.stdout
    assert run.stdout.count("← 本轮未写出 .code") == 4
    # 日志文件也不在了：直接说明，不 `tail` 一个不存在的文件。
    assert "本轮日志文件也不存在" in run.stdout
    assert "最后 100 行输出" not in run.stdout
