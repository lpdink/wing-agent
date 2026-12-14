"""``run_rg`` 的流式 / 有界 / 可取消语义（假 ``rg`` shim，确定性、不需要大语料）。

被守的语义（`tools/internal/rg.py` + `tools/builtin/grep.py`）：

- **不阻塞事件循环**：Grep 期间 5 ms ticker 至少前进一次（同步的 `subprocess.run`
  版本恒为 0 次——判据是「有没有让出循环」，不是时间阈值）；
- **有界**：读满 `head_limit` 就杀掉 ripgrep（不留孤儿），返回的行数与截断标记
  与改造前 `stdout.splitlines()` + `len(lines) > head_limit` 的判据逐字等价；
- **可超时 / 可取消**：`RG_TIMEOUT` 到点或 `task.cancel()` 都 SIGKILL 整个进程组；
- **prompt 判错的判据**（写死的取舍，两侧各一条）：提前终止前 rg 已经写过 stderr
  → 仍然报 `grep: error: …`；截断先发生、stderr 一直是空的 → 返回截断结果；
- 三个常量各有断言：`LINE_LIMIT`（超长行照读）、`STDERR_LIMIT`（只留尾部）、
  以及 `--max-columns=200`（真 rg，content 模式的长行占位串）。
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import os
import sys
import time
from pathlib import Path
from typing import Any

import pytest

from wing.schema import ToolError
from wing.tools import glob_files, grep_files
from wing.tools.builtin import glob as glob_module
from wing.tools.internal import rg as rg_module

#: 假 ``rg``：按剧本演出（``RG_SHIM_SPEC`` 指向的 JSON）。它的"命令行参数"一概
#: 不看——被断言的是**我们**怎么读它的输出、什么时候停手，不是 ripgrep 的匹配。
SHIM_SOURCE = '''#!__PYTHON__
"""假 ripgrep：steps 逐条执行，见 libs/core/tests/test_rg_streaming.py。"""

import json
import os
import sys
import time

with open(os.environ["RG_SHIM_SPEC"], encoding="utf-8") as handle:
    spec = json.load(handle)

if spec.get("pid_file"):
    with open(spec["pid_file"], "w", encoding="utf-8") as handle:
        handle.write(str(os.getpid()))

for step in spec["steps"]:
    op = step["op"]
    if op == "stdout_lines":
        for index in range(step["count"]):
            sys.stdout.write(step["template"].format(i=index) + "\\n")
        sys.stdout.flush()
    elif op == "stdout":
        sys.stdout.write(step["text"])
        sys.stdout.flush()
    elif op == "stderr":
        sys.stderr.write(step["text"])
        sys.stderr.flush()
    elif op == "sleep":
        time.sleep(step["seconds"])
    elif op == "write_file":
        with open(step["path"], "w", encoding="utf-8") as handle:
            handle.write(step.get("text", ""))
    elif op == "exit":
        sys.exit(step["code"])
    else:
        raise SystemExit(f"unknown shim op: {op}")
'''


def _install_fake_rg(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    *steps: dict[str, Any],
    pid_file: bool = False,
) -> Path:
    """把假 ``rg`` 装到 PATH 最前面；返回它写自己 pid 的文件（`pid_file=True` 时）。"""
    bin_dir = tmp_path / "fake-bin"
    bin_dir.mkdir(exist_ok=True)
    shim = bin_dir / "rg"
    shim.write_text(SHIM_SOURCE.replace("__PYTHON__", sys.executable), encoding="utf-8")
    shim.chmod(0o755)

    pid_path = tmp_path / "rg.pid"
    spec: dict[str, Any] = {"steps": list(steps)}
    if pid_file:
        spec["pid_file"] = str(pid_path)
    spec_path = tmp_path / "rg-shim.json"
    spec_path.write_text(json.dumps(spec), encoding="utf-8")

    monkeypatch.setenv("RG_SHIM_SPEC", str(spec_path))
    monkeypatch.setenv("PATH", f"{bin_dir}:{os.environ['PATH']}")
    return pid_path


def _read_pid(pid_path: Path) -> int:
    """读假 rg 写下的 pid（它一起手就写，所以几乎不需要等）。"""
    text = pid_path.read_text(encoding="utf-8").strip() if pid_path.exists() else ""
    if not text:
        raise AssertionError(f"假 rg 没写出 pid 文件 {pid_path}")
    return int(text)


async def _wait_pid(pid_path: Path, timeout: float = 5.0) -> int:
    """等假 rg 写出 pid（**异步**等：同步 sleep 会把要观察的事件循环自己堵住）。"""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if pid_path.exists() and pid_path.read_text(encoding="utf-8").strip():
            return _read_pid(pid_path)
        await asyncio.sleep(0.01)
    raise AssertionError(f"假 rg 没在 {timeout}s 内写出 pid 文件 {pid_path}")


def _assert_dead(pid: int) -> None:
    """进程已被杀掉并收尸（僵尸已被 ``process.wait()`` 回收）。"""
    with pytest.raises(ProcessLookupError):
        os.kill(pid, 0)


@pytest.mark.asyncio
async def test_missing_rg_reports_install_hint(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """PATH 上没有 rg：报同一句安装提示（而不是裸 ``FileNotFoundError``）。"""
    empty_bin = tmp_path / "empty-bin"
    empty_bin.mkdir()
    monkeypatch.setenv("PATH", str(empty_bin))

    with pytest.raises(ToolError, match="ripgrep \\(rg\\) not found"):
        await grep_files("x", str(tmp_path))


@pytest.mark.asyncio
async def test_grep_does_not_block_event_loop(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """grep 进行中事件循环照常转（阻塞版 ticker 恒为 0 次）。"""
    _install_fake_rg(
        tmp_path,
        monkeypatch,
        {"op": "sleep", "seconds": 0.2},
        {"op": "stdout_lines", "count": 3, "template": "file{i}.txt"},
    )
    ticks = 0

    async def ticker() -> None:
        nonlocal ticks
        while True:
            await asyncio.sleep(0.005)
            ticks += 1

    task = asyncio.create_task(ticker())
    try:
        result = await grep_files("anything", str(tmp_path))
    finally:
        task.cancel()
        with contextlib.suppress(asyncio.CancelledError):
            await task

    assert result.splitlines() == ["file0.txt", "file1.txt", "file2.txt"]
    assert ticks >= 1, "grep 期间事件循环一次都没让出来"


@pytest.mark.asyncio
async def test_head_limit_stops_rg_and_leaves_no_orphan(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """读满 ``head_limit`` 就杀进程：只回 100 行 + 标记，rg 不再往下跑。"""
    marker = tmp_path / "shim-finished"
    pid_path = _install_fake_rg(
        tmp_path,
        monkeypatch,
        {"op": "stdout_lines", "count": 1000, "template": "file{i}.txt"},
        {"op": "sleep", "seconds": 5},
        {"op": "write_file", "path": str(marker), "text": "done"},
        pid_file=True,
    )

    result = await grep_files("x", str(tmp_path), head_limit=100)

    lines = result.splitlines()
    assert lines[:100] == [f"file{i}.txt" for i in range(100)]
    assert lines[-1] == "[... truncated at 100 results]"
    assert len(lines) == 101
    _assert_dead(_read_pid(pid_path))
    assert not marker.exists(), "ripgrep 跑完了整份输出（没有在 head_limit 处停手）"


@pytest.mark.asyncio
async def test_exactly_head_limit_lines_is_not_truncated(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """正好 N 行不算截断——与改造前 ``len(lines) > head_limit`` 的判据等价。"""
    _install_fake_rg(
        tmp_path,
        monkeypatch,
        {"op": "stdout_lines", "count": 3, "template": "file{i}.txt"},
    )

    result = await grep_files("x", str(tmp_path), head_limit=3)

    assert result.splitlines() == ["file0.txt", "file1.txt", "file2.txt"]


@pytest.mark.asyncio
async def test_head_limit_zero_reports_truncation(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """``head_limit <= 0``：有命中就只回截断标记（不是 ``no matches found``）。"""
    (tmp_path / "one.txt").write_text("x\n", encoding="utf-8")
    _install_fake_rg(
        tmp_path,
        monkeypatch,
        {"op": "stdout_lines", "count": 3, "template": "file{i}.txt"},
    )

    assert await grep_files("x", str(tmp_path), head_limit=0) == (
        "\n[... truncated at 0 results]"
    )
    # 单文件 + count 模式同样不因为 0 行就走进「取第一行」的分支。
    assert await grep_files(
        "x", str(tmp_path / "one.txt"), output_mode="count", head_limit=0
    ) == ("\n[... truncated at 0 results]")


@pytest.mark.asyncio
async def test_overlong_line_is_reported_and_kills_rg(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """单行超过 ``LINE_LIMIT``：报错而不是交回错位输出，且不留孤儿进程。

    （实际参数下到不了这里：content 模式有 ``--max-columns=200`` 兜底。这条守的
    是「任何逃出读循环的异常都要先收干净进程组」——不清理，rg 会一直占着管道。）
    """
    pid_path = _install_fake_rg(
        tmp_path,
        monkeypatch,
        {"op": "stdout", "text": "x" * (rg_module.LINE_LIMIT + 1)},
        {"op": "sleep", "seconds": 30},
        pid_file=True,
    )

    with pytest.raises(ToolError, match="output line exceeded"):
        await grep_files("x", str(tmp_path))

    _assert_dead(_read_pid(pid_path))


@pytest.mark.asyncio
async def test_blank_output_lines_are_skipped(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """空行不进 ``lines``（它会在 count 模式的 ``rsplit(":", 1)`` 上炸掉）。"""
    _install_fake_rg(
        tmp_path,
        monkeypatch,
        {"op": "stdout", "text": "file0.txt\n\nfile1.txt\n"},
    )

    result = await grep_files("x", str(tmp_path))

    assert result.splitlines() == ["file0.txt", "file1.txt"]


@pytest.mark.asyncio
async def test_glob_falls_back_to_unsorted_when_stat_fails(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """mtime 排序失败（stat 不了 / 条目消失）→ 退回原始顺序，不把 Glob 打崩。"""
    _install_fake_rg(
        tmp_path,
        monkeypatch,
        {"op": "stdout", "text": "a.txt\nb.txt\n"},
    )

    def boom(files: list[str], base: Path) -> list[str]:
        raise OSError("stat failed")

    monkeypatch.setattr(glob_module, "_newest_first", boom)

    result = await glob_files("**/*.txt", str(tmp_path))

    assert result.splitlines() == ["a.txt", "b.txt"]


@pytest.mark.asyncio
async def test_timeout_kills_rg(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """``RG_TIMEOUT`` 到点：报超时，且子进程被杀掉（不留孤儿）。"""
    monkeypatch.setattr(rg_module, "RG_TIMEOUT", 0.8)
    pid_path = _install_fake_rg(
        tmp_path,
        monkeypatch,
        {"op": "sleep", "seconds": 30},
        pid_file=True,
    )

    with pytest.raises(ToolError, match="ripgrep command timed out"):
        await grep_files("x", str(tmp_path))

    _assert_dead(_read_pid(pid_path))


@pytest.mark.asyncio
async def test_cancel_kills_rg(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    """Esc 取消：``CancelledError`` 透传，且子进程被回收。"""
    pid_path = _install_fake_rg(
        tmp_path,
        monkeypatch,
        {"op": "sleep", "seconds": 30},
        pid_file=True,
    )

    task = asyncio.create_task(grep_files("x", str(tmp_path)))
    pid = await _wait_pid(pid_path)
    task.cancel()

    with pytest.raises(asyncio.CancelledError):
        await task

    _assert_dead(pid)


@pytest.mark.asyncio
async def test_long_line_is_read(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """200 KB 的单行照读（钉住 ``LINE_LIMIT``：StreamReader 默认 64 KiB 会抛）。"""
    long_line = "x" * 200_000
    _install_fake_rg(tmp_path, monkeypatch, {"op": "stdout", "text": long_line + "\n"})

    result = await grep_files("x", str(tmp_path), head_limit=10)

    assert result == long_line


@pytest.mark.asyncio
async def test_stderr_is_tail_bounded(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """200 KB stderr 只留尾部（钉住 ``STDERR_LIMIT``）：尾标记还在、文案有界。"""
    _install_fake_rg(
        tmp_path,
        monkeypatch,
        {"op": "stdout_lines", "count": 1, "template": "file{i}.txt"},
        {
            "op": "stderr",
            "text": "e" * 200_000 + "\nTAIL-MARKER Permission denied (os error 13)\n",
        },
        {"op": "exit", "code": 2},
    )

    with pytest.raises(ToolError) as exc_info:
        await grep_files("x", str(tmp_path))

    message = str(exc_info.value)
    assert "TAIL-MARKER Permission denied" in message
    assert len(message) <= rg_module.STDERR_LIMIT + 64


@pytest.mark.asyncio
async def test_error_before_truncation_is_reported(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """截断之前 rg 已经报过错 → 仍然报 ``grep: error: …``（与改造前一致）。"""
    _install_fake_rg(
        tmp_path,
        monkeypatch,
        {"op": "stderr", "text": "rg: ./locked: Permission denied (os error 13)\n"},
        {"op": "stdout_lines", "count": 1000, "template": "file{i}.txt"},
        {"op": "sleep", "seconds": 5},
    )

    with pytest.raises(
        ToolError, match=r"grep: error: rg: \./locked: Permission denied"
    ):
        await grep_files("x", str(tmp_path), head_limit=100)


@pytest.mark.asyncio
async def test_truncation_before_error_returns_results(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """截断先发生、stderr 一直是空的 → 返回截断结果（写死的取舍，见 PR）。"""
    _install_fake_rg(
        tmp_path,
        monkeypatch,
        {"op": "stdout_lines", "count": 1000, "template": "file{i}.txt"},
        {"op": "sleep", "seconds": 2},
        {"op": "stderr", "text": "rg: ./late: Permission denied (os error 13)\n"},
        {"op": "exit", "code": 2},
    )

    result = await grep_files("x", str(tmp_path), head_limit=100)

    lines = result.splitlines()
    assert lines[:100] == [f"file{i}.txt" for i in range(100)]
    assert lines[-1] == "[... truncated at 100 results]"


@pytest.mark.asyncio
async def test_content_mode_omits_overlong_lines(tmp_path: Path) -> None:
    """真 rg：``--max-columns=200`` 把超长匹配行换成占位串（钉住行长兜底）。"""
    (tmp_path / "long.txt").write_text(
        "needle " + "y" * 100_000 + "\n", encoding="utf-8"
    )

    result = await grep_files("needle", str(tmp_path), output_mode="content")

    assert "[Omitted long matching line]" in result
    assert max(len(line) for line in result.splitlines()) < 1000
