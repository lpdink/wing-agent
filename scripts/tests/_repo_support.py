"""Repository checks share checkout discovery and isolated process helpers."""

import os
import subprocess
import time
from collections.abc import Callable
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]

#: 可能整体不在的文档树根（文档被移走时）：markdown 链接门禁拿它判落点，代码路径指针门禁
#: 拿它约束判据。改这一份等于同时改两处判据。
ABSENT_TREE_ROOTS = frozenset({"docs", ".agents"})


def git_ls_files(*patterns: str, root: Path = REPO_ROOT) -> list[str] | None:
    """`git ls-files` 的仓库相对名；不是 git checkout（没有 git / 不是仓库）时返回 None。"""
    try:
        result = subprocess.run(
            ["git", "ls-files", "-z", *patterns],
            cwd=root,
            capture_output=True,
            check=False,
        )
    except OSError:  # 没有 git 可执行文件
        return None
    if result.returncode != 0:
        return None
    return result.stdout.decode(errors="surrogateescape").split("\0")


def wait_until_sync(pred: Callable[[], bool], timeout: float = 3.0) -> bool:
    """轮询等待 `pred()` 为真；超时返回最后一次求值结果。"""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if pred():
            return True
        time.sleep(0.01)
    return pred()


#: 并行度旋钮：宿主机上 export 过的取值不该渗进「按核数算并行度」的断言。
#: 新增旋钮时加到这里（环境变量赢过 Makefile 的 `?=`，漏一个就是假红）。
PARALLELISM_KNOBS = (
    "MAKEFLAGS",
    "MFLAGS",
    "WING_TEST_SERIAL",
    "WING_TEST_BUDGET_PYTEST",
    "WING_TEST_BUDGET_RUST",
    "PYTEST_WORKERS",
    "PROBE_WORKERS",
    "GO_PROBE_ARGS",
    "GO_PROBE_STRICT",
)


def fake_getconf_env(tmp_path: Path, cores: int, **extra: str) -> dict[str, str]:
    """PATH 前置一个假 ``getconf``（只回答核数），用于测「按核数算并行度」的脚本与公式。

    返回可直接传给 ``subprocess.run(env=...)`` 的环境：:data:`PARALLELISM_KNOBS` 先清掉，
    再按 ``extra`` 覆盖。
    """
    shim = tmp_path / "fake-bin"
    shim.mkdir(exist_ok=True)
    getconf = shim / "getconf"
    getconf.write_text(f"#!/bin/sh\necho {cores}\n", encoding="utf-8")
    getconf.chmod(0o755)
    env = dict(os.environ)
    env["PATH"] = f"{shim}{os.pathsep}{env.get('PATH', '')}"
    for name in PARALLELISM_KNOBS:
        env.pop(name, None)
    env.update(extra)
    return env
