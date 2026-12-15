"""门禁：`conftest` 的 session 根（`_TEST_SESSIONS_DIR`）必须在 session 结束时删掉。

为什么要有这条：这套行为全靠 pytest / xdist 的隐式语义撑着（worker 拿到的
`exitstatus` 是它自己分片的结果、controller 也照常执行该钩子），而钩子由 pytest
按名字调用、没有静态引用——失效形态是**静默攒目录**（正是本次要修的泄漏：一轮
全量跑漏 9 个，本机曾攒到 2,842 个）。所以像 `libs/wing-probe/tests/test_env_coverage.py`
那样用 `runpy` 直接跑 conftest、手工调钩子，而不是指望某次真会话来验。
"""

from __future__ import annotations

import os
import runpy
import shutil
from collections.abc import Generator
from contextlib import contextmanager
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

CONFTEST = Path(__file__).with_name("conftest.py")


@contextmanager
def _loaded_conftest() -> Generator[dict[str, Any]]:
    """执行 conftest（module 级会新建一枚 session 根并改写 `WING_SESSIONS_PATH`）。

    退出时还原环境变量并删掉这一枚——这条测试自己不制造泄漏。
    """
    before = os.environ.get("WING_SESSIONS_PATH")
    namespace = runpy.run_path(str(CONFTEST))
    root = Path(namespace["_TEST_SESSIONS_DIR"])
    try:
        yield namespace
    finally:
        if before is None:
            os.environ.pop("WING_SESSIONS_PATH", None)
        else:
            os.environ["WING_SESSIONS_PATH"] = before
        shutil.rmtree(root, ignore_errors=True)


def test_green_session_removes_its_root() -> None:
    """全绿：删掉本进程建的那一枚 session 根。"""
    with _loaded_conftest() as namespace:
        root = Path(namespace["_TEST_SESSIONS_DIR"])
        root.joinpath("history.jsonl").write_text("{}\n", encoding="utf-8")
        assert root.is_dir()

        namespace["pytest_sessionfinish"](SimpleNamespace(), pytest.ExitCode.OK)

        assert not root.exists(), "全绿时必须删掉本进程的 session 根"


def test_failed_session_keeps_its_root_and_reports_the_path(
    capsys: pytest.CaptureFixture[str],
) -> None:
    """非全绿：现场保留，并把路径打到 **stderr**（不然没人知道去哪看）。

    走到 stderr 而不是 stdout 是被 xdist 逼的：worker 的 fd 1 被 execnet 指向
    /dev/null，`print` 会静默消失——正是 `make test-python`（`-n 8`）的路径。
    """
    with _loaded_conftest() as namespace:
        root = Path(namespace["_TEST_SESSIONS_DIR"])
        evidence = root / "history.jsonl"
        evidence.write_text("{}\n", encoding="utf-8")

        namespace["pytest_sessionfinish"](
            SimpleNamespace(), pytest.ExitCode.TESTS_FAILED
        )

        assert evidence.is_file(), "非全绿时必须保留现场"
        captured = capsys.readouterr()
        assert str(root) in captured.err
        assert captured.out == ""


def test_failed_session_without_evidence_is_removed_too(
    capsys: pytest.CaptureFixture[str],
) -> None:
    """非全绿但目录是空的（xdist controller / 没跑上用例的分片）→ 也删，不报。

    空目录没有任何现场可看，留着只是多一枚 inode；不删的话 controller 那枚
    还会被打印出来，把真正有内容的失败分片淹掉。
    """
    with _loaded_conftest() as namespace:
        root = Path(namespace["_TEST_SESSIONS_DIR"])
        assert root.is_dir()

        namespace["pytest_sessionfinish"](
            SimpleNamespace(), pytest.ExitCode.TESTS_FAILED
        )

        assert not root.exists(), "空目录不该留"
        captured = capsys.readouterr()
        assert captured.out == ""
        assert captured.err == ""


def test_no_tests_collected_leaves_nothing_behind() -> None:
    """`-k` 全不匹配 / 空集（exit 5）不攒目录，与全绿同一条删除路径。"""
    with _loaded_conftest() as namespace:
        root = Path(namespace["_TEST_SESSIONS_DIR"])

        namespace["pytest_sessionfinish"](
            SimpleNamespace(), pytest.ExitCode.NO_TESTS_COLLECTED
        )

        assert not root.exists()
