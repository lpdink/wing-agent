"""`.githooks/commit-msg` 的行为契约，以及它与 PR 标题门禁的一致性。

钩子是仓库里唯一自动执行的提交信息规则：英文 + 首行 `type(scope): description`
≤72 字符（约定见 AGENTS.md「开发」，长度与字符集由钩子钉死）。这里用 subprocess 真跑它
——钩子是独立脚本，只测它的 `problems()` 函数会漏掉「参数怎么读、退出码怎么给」这半边契约。

同一个契约还有第二个入口：`.github/workflows/pr-title.yml` 校验 PR 标题。两处各写一份
实现就必然分叉，所以这里**真跑** workflow 那段内联脚本（`PR_TITLE` 传入、看退出码），用同一批
样本——含长度边界与每个 CJK 区各一个字符——逐个与钩子对账（git 自己生成的提交前缀除外：
`fixup! …` 是提交不是标题）。

条件中立：钩子或 workflow 文件缺席即跳过。
"""

from __future__ import annotations

import importlib.machinery
import importlib.util
import os
import re
import subprocess
import sys
import textwrap
import types
from pathlib import Path

import pytest
from _support import REPO_ROOT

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


def workflow_script() -> str:
    """`pr-title.yml` 里那段内联 Python（heredoc 之间的正文，已去掉 YAML 缩进）。"""
    workflow = PR_TITLE_WORKFLOW.read_text(encoding="utf-8")
    block = re.search(r"python3 - <<'PY'\n(.*?)\n\s*PY\b", workflow, re.DOTALL)
    assert block is not None, "pr-title.yml 的内联脚本找不到了"
    return textwrap.dedent(block.group(1))


def workflow_accepts(script: str, title: str) -> bool:
    """真跑 workflow 那段脚本：退出码 0 = 标题通过。"""
    result = subprocess.run(
        [sys.executable, "-c", script],
        capture_output=True,
        text=True,
        env={**os.environ, "PR_TITLE": title},
        check=False,
    )
    return result.returncode == 0


def test_hook_and_pr_title_workflow_agree(hook: types.ModuleType) -> None:
    """同一份契约的两个入口（提交信息 / PR 标题）判据一致。

    不是比对两个正则的文本，而是**真跑** workflow 里的内联脚本（PR 标题经 `PR_TITLE`
    环境变量传入，与 GitHub Actions 一致），拿它的退出码与钩子的判定逐条对账——
    workflow 里新增/去掉某条判据会当场变红。
    """
    if not PR_TITLE_WORKFLOW.is_file():
        pytest.skip(".github/workflows/pr-title.yml absent")
    script = workflow_script()

    accepted = [
        *ACCEPTED,
        f"  {ACCEPTED[0]}  ",  # 首尾空白不算内容（两侧都 strip）
        length_boundary(hook.SUBJECT_MAX),  # 恰好到上限
    ]
    rejected = [
        *REJECTED,
        *[f"{_PREFIX}{char}" for char in CJK_SAMPLES],
        length_boundary(hook.SUBJECT_MAX + 1),  # 超一个字符
    ]

    for subject in accepted:
        assert workflow_accepts(script, subject) is True, (
            f"PR 标题门禁拒了合规标题：{subject!r}"
        )
        assert hook.problems(f"{subject}\n") == [], subject
    for subject in rejected:
        assert workflow_accepts(script, subject) is False, (
            f"PR 标题门禁放行了不合规标题：{subject!r}"
        )
        assert hook.problems(f"{subject}\n"), subject
