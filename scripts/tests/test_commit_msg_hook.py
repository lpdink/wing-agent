"""`.githooks/commit-msg` 的行为契约。

钩子是仓库里唯一自动执行的提交信息规则：英文 + 首行 `type(scope): description` ≤72 字符。
这里用 subprocess 真跑它——钩子是独立脚本，只测它的 `problems()` 函数会漏掉「参数怎么写、
退出码怎么给」这半边契约。

PR 标题门禁（`.github/workflows/pr-title.yml`）不另写一份判据，而是把标题喂给同一个脚本；
本文件最后一条用例盯住这一点（别再长出第二份实现）。

钩子文件缺席即跳过。
"""

from __future__ import annotations

import importlib.machinery
import importlib.util
import subprocess
import sys
import types
from pathlib import Path

import pytest
from _repo_support import REPO_ROOT

HOOK = REPO_ROOT / ".githooks" / "commit-msg"
PR_TITLE_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "pr-title.yml"

pytestmark = pytest.mark.skipif(
    not HOOK.is_file(), reason=".githooks/commit-msg absent"
)

#: 两个入口都必须同意的样本（不含 git 生成前缀：那是提交形态，不是标题形态）。
ACCEPTED = [
    "feat(gateway): add HTTP session fork endpoint",
    "fix(tui): keep the cursor visible while streaming",
    "docs(dev): explain the compaction cut",
    "chore(deps): bump pytest to 9.0",
    "refactor(core-2): drop the legacy reader",
]
REJECTED = [
    "feature(gateway): unknown type",
    "feat: missing scope",
    "feat(Gateway): uppercase scope",
    "feat(gateway):missing space",
    "feat(ga teway): spaces in scope",
    "feat(api)!: drop the v0 frames",
    "just a sentence",
]

#: CJK 族各取一个字符：两个入口的 CJK 区表逐段对齐，任何一段被删都该在这一组样本上分叉。
CJK_SAMPLES = ["⺀", "あ", "㐀", "中", "가", "豈", "︰", "Ａ", "\U00020000"]

_PREFIX = "feat(gateway): "


def length_boundary(length: int) -> str:
    """恰好 `length` 字符的合规 subject（前缀占满后补 x）。"""
    return _PREFIX + "x" * (length - len(_PREFIX))


def run_hook(tmp_path: Path, message: str) -> subprocess.CompletedProcess[str]:
    path = tmp_path / "COMMIT_EDITMSG"
    path.write_text(message, encoding="utf-8")
    return subprocess.run(
        [sys.executable, str(HOOK), str(path)],
        capture_output=True,
        text=True,
        check=False,
    )


@pytest.fixture(scope="module")
def hook() -> types.ModuleType:
    """把钩子当模块加载（它有 `__main__` 守卫，导入无副作用）。"""
    loader = importlib.machinery.SourceFileLoader("wing_commit_msg_hook", str(HOOK))
    module = types.ModuleType(loader.name)
    loader.exec_module(module)
    return module


@pytest.mark.parametrize("message", [f"{subject}\n" for subject in ACCEPTED])
def test_accepts_conventional_subjects(tmp_path: Path, message: str) -> None:
    result = run_hook(tmp_path, message)
    assert result.returncode == 0, result.stderr


@pytest.mark.parametrize(
    "message",
    [
        *(f"{subject}\n" for subject in REJECTED),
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


@pytest.mark.parametrize(
    "message",
    [
        # git 的模板首字符就是换行：用户在第二行开始写 subject 时，首行是空行。
        "\n# Please enter the commit message for your changes.\n\nbad subject\n",
        # prepare-commit-msg / 模板把注释行放在最前面。
        "# a comment line first\nbad subject\n",
        "# comment\n\n# another comment\nbad subject\n",
    ],
)
def test_blank_and_comment_lines_do_not_disable_the_subject_gate(
    tmp_path: Path, message: str
) -> None:
    result = run_hook(tmp_path, message)
    assert result.returncode == 1, result.stdout + result.stderr
    assert "type(scope)" in result.stderr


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


@pytest.mark.parametrize("char", CJK_SAMPLES)
def test_every_cjk_range_is_rejected(tmp_path: Path, char: str) -> None:
    """CJK 区表逐段生效：任何一段被删，这一组样本里就有一条会漏过。"""
    assert run_hook(tmp_path, f"{_PREFIX}{char}\n").returncode == 1


def test_length_boundary_is_the_hook_limit(
    hook: types.ModuleType, tmp_path: Path
) -> None:
    """上限边界：恰好 72 通过、73 拒绝。"""
    assert run_hook(tmp_path, length_boundary(hook.SUBJECT_MAX) + "\n").returncode == 0
    over = length_boundary(hook.SUBJECT_MAX + 1)
    assert run_hook(tmp_path, over + "\n").returncode == 1


def test_pr_title_workflow_runs_this_hook_instead_of_reimplementing_it() -> None:
    """PR 标题门禁只有一份实现：workflow 把标题喂给 `.githooks/commit-msg`。

    复述判据（正则 / CJK 区表 / 长度常量）在 workflow 里再写一遍就必然与钩子分叉；
    这条用例盯住「没有第二份实现」这个结构事实。
    """
    if not PR_TITLE_WORKFLOW.is_file():
        pytest.skip(".github/workflows/pr-title.yml absent")
    workflow = PR_TITLE_WORKFLOW.read_text(encoding="utf-8")
    assert ".githooks/commit-msg" in workflow
    for duplicate in ("re.compile", "CJK_RANGES", "MAX_LEN", "-- ignore"):
        assert duplicate not in workflow, (
            f"pr-title.yml 里出现了第二份判据：{duplicate}"
        )
