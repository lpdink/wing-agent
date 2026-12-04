"""`.githooks/commit-msg` 的行为契约，以及它与 PR 标题门禁的一致性。

钩子是仓库里唯一自动执行的提交信息规则（AGENTS.md「提交信息」：英文 + 首行
`type(scope): description` ≤72 字符）。这里用 subprocess 真跑它——钩子是独立脚本，
只测它的 `problems()` 函数会漏掉「参数怎么读、退出码怎么给」这半边契约。

同一个契约还有第二个入口：`.github/workflows/pr-title.yml` 校验 PR 标题。两处各写一份
实现就必然分叉，所以这里把 workflow 里的正则与长度限制抽出来，用同一批样本对跑两个
实现（git 自己生成的提交前缀除外——`fixup! …` 是提交不是标题）。

条件中立：钩子或 workflow 文件缺席即跳过。
"""

from __future__ import annotations

import importlib.machinery
import importlib.util
import re
import subprocess
import sys
import types
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[3]
HOOK = REPO_ROOT / ".githooks" / "commit-msg"
PR_TITLE_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "pr-title.yml"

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
    "feat(gateway): " + "x" * 60,
]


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


def test_hook_and_pr_title_workflow_agree(hook: types.ModuleType) -> None:
    """同一份契约的两个入口（提交信息 / PR 标题）判据一致。"""
    if not PR_TITLE_WORKFLOW.is_file():
        pytest.skip(".github/workflows/pr-title.yml absent")
    workflow = PR_TITLE_WORKFLOW.read_text(encoding="utf-8")
    pattern = re.search(r'FORMAT_RE = re\.compile\(\s*\n\s*r"([^"]+)"', workflow)
    max_len = re.search(r"^\s*MAX_LEN = (\d+)$", workflow, re.MULTILINE)
    assert pattern is not None and max_len is not None, (
        "pr-title.yml 的 FORMAT_RE / MAX_LEN 找不到了——两个入口的一致性断言需要它们"
    )
    title_re = re.compile(pattern.group(1))
    title_max = int(max_len.group(1))
    assert title_max == hook.SUBJECT_MAX, (
        f"首行长度上限分叉：workflow {title_max} != 钩子 {hook.SUBJECT_MAX}"
    )

    def title_ok(subject: str) -> bool:
        return bool(title_re.match(subject)) and len(subject) <= title_max

    for subject in ACCEPTED:
        assert title_ok(subject) is True, f"PR 标题门禁拒了合规标题：{subject}"
        assert hook.subject_problem(subject) is None, subject
    for subject in REJECTED:
        assert title_ok(subject) is False, f"PR 标题门禁放行了不合规标题：{subject}"
        assert hook.subject_problem(subject) is not None, subject
