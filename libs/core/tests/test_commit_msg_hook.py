"""`.githooks/commit-msg` 的行为契约。

钩子是仓库里唯一自动执行的提交信息规则（AGENTS.md「提交信息」：英文 + 首行
`type(scope): description` ≤72 字符）。这里用 subprocess 真跑它——钩子是独立脚本，
只测它的 `problems()` 函数会漏掉「参数怎么读、退出码怎么给」这半边契约。

条件中立：钩子文件缺席（`core.hooksPath` 未启用的环境 / 消融条件）即跳过。
"""

from __future__ import annotations

import subprocess
import sys
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[3]
HOOK = REPO_ROOT / ".githooks" / "commit-msg"


def run_hook(tmp_path: Path, message: str) -> subprocess.CompletedProcess[str]:
    path = tmp_path / "COMMIT_EDITMSG"
    path.write_text(message, encoding="utf-8")
    return subprocess.run(
        [sys.executable, str(HOOK), str(path)],
        capture_output=True,
        text=True,
        check=False,
    )


@pytest.fixture(autouse=True)
def _require_hook() -> None:
    if not HOOK.is_file():
        pytest.skip(".githooks/commit-msg absent")


@pytest.mark.parametrize(
    "message",
    [
        "feat(gateway): add HTTP session fork endpoint\n",
        "fix(tui): keep the cursor visible while streaming\n\nBody can be long and multi-paragraph.\n",
        "docs(dev): explain the compaction cut\n",
        "chore(deps): bump pytest to 9.0\n",
        "refactor(core-2): drop the legacy reader\n",
        "feat(api)!: drop the v0 frames\n",
    ],
)
def test_accepts_conventional_subjects(tmp_path: Path, message: str) -> None:
    result = run_hook(tmp_path, message)
    assert result.returncode == 0, result.stderr


@pytest.mark.parametrize(
    "message",
    [
        "feature(gateway): unknown type\n",  # type 不在词表
        "feat: missing scope\n",  # 缺 scope
        "feat(Gateway): uppercase scope\n",  # scope 大写
        "feat(gateway):missing space\n",  # 缺冒号后的空格
        "feat(ga teway): spaces in scope\n",
        "just a sentence\n",  # 完全不合格式
        "feat(gateway): " + "x" * 60 + "\n",  # 首行超过 72
        "feat(gateway): 中文描述\n",  # CJK
    ],
)
def test_rejects_malformed_subjects(tmp_path: Path, message: str) -> None:
    result = run_hook(tmp_path, message)
    assert result.returncode == 1, result.stdout + result.stderr


@pytest.mark.parametrize(
    "message",
    [
        "Merge branch 'develop' into feature\n",
        'Revert "feat(gateway): add fork endpoint"\n',
        "fixup! feat(gateway): add fork endpoint\n",
        "squash! feat(gateway): add fork endpoint\n",
    ],
)
def test_generated_subjects_pass_the_format_gate(tmp_path: Path, message: str) -> None:
    result = run_hook(tmp_path, message)
    assert result.returncode == 0, result.stderr


def test_comments_and_scissors_are_not_checked(tmp_path: Path) -> None:
    message = (
        "feat(gateway): fine subject\n"
        "\n"
        "# 请为你的改动输入提交信息（注释行不检查，含中文也没关系）\n"
        "# ------------------------ >8 ------------------------\n"
        "diff --git a/x b/x\n"
        "+ 乱写的 中文 diff 预览\n"
    )
    result = run_hook(tmp_path, message)
    assert result.returncode == 0, result.stderr


def test_empty_message_is_left_to_git(tmp_path: Path) -> None:
    assert run_hook(tmp_path, "").returncode == 0
    assert run_hook(tmp_path, "\n\n# comment only\n").returncode == 0


def test_reports_both_problems_at_once(tmp_path: Path) -> None:
    result = run_hook(tmp_path, "bad subject 中文\n")
    assert result.returncode == 1
    assert "type(scope)" in result.stderr
    assert "CJK" in result.stderr
