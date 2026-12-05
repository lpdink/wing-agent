"""代码里指向**已删文档路径**的悬空指针门禁。

最小文本状态会把这几套文档整体移走：`docs/dev` / `docs/zh` / `docs/en` /
`docs/integrations` / `.agents/skills` / `.agents/commands` / `scripts/*/README.md`。
注释、docstring、workflow 注释、脚本文案里任何写成这些路径的句子都是死指针——读者按它找不到
任何东西，而它看起来像个可信的出处。删指针、留信息：不变量与 why 照写，只是不再挂在已删文件上。

条件中立（validate-if-present）：**只有该路径整个不存在**时才判红。这些文档还在的文本状态
（例如只精简了根 AGENTS.md、`.agents/*` 已移走的那一版）里这条规则什么都不说，因此同一份
enforcement 代码在所有文本状态下都通过。

覆盖范围只到「带路径前缀的字面量」：裸文件名（`见 architecture.md`）与章节号（`契约 §7`）
不在判据内——它们没有目录前缀可判存在性，混进来会把门禁变成猜谜。当前仓库里这两类残留已清空，
新写的同类指针靠 review 兜，不靠这条门禁。

`:data:`GATE_INPUTS` 是「这些路径字符串是门禁的**被校验输入**」而不是指路的文件清单（文档形态
检查器要写出被检查的路径才能检查它；本文件自己也在清单里，因为它必须逐字登记被禁的路径）。
`~/.agents/skills/*/SKILL.md` 是用户 home 的配置值，不是仓库路径，不算悬空。
"""

from __future__ import annotations

import sys
from pathlib import Path

import pytest
from _support import ABSENT_TREE_ROOTS, REPO_ROOT, git_ls_files

#: 会被整体移走的文档路径（目录带尾斜杠；单篇文档写全名）。报告按文件分组、每文件每条路径一行。
REMOVED = (
    "docs/dev/",
    "docs/zh/",
    "docs/en/",
    "docs/integrations/",
    ".agents/skills/",
    ".agents/commands/",
    "scripts/capacity/README.md",
    "scripts/demo/README.md",
    "scripts/demo/workspace/README.md",
    "scripts/perf/README.md",
)

#: 这些路径字符串是门禁的输入，不是指路：它们必须逐字写出被检查 / 被禁止的路径。
GATE_INPUTS = frozenset(
    {
        "crates/wing/tests/doc_command_table.rs",
        "libs/core/tests/test_agent_skills.py",
        "libs/core/tests/test_dangling_doc_refs.py",
        "libs/core/tests/test_docs_index.py",
        "libs/core/tests/test_docs_links.py",
        "libs/core/tests/test_docs_locale_parity.py",
    }
)

#: 只在 home 目录下成立的同名路径（配置值），不是仓库路径。
_HOME_PREFIX = b"~/"


def _tree_absent(target: str) -> bool:
    """该路径是否整个不在（= 这一套文本被整体移走）。"""
    return not (REPO_ROOT / target.rstrip("/")).exists()


def dangling_hits(files: list[tuple[str, bytes]]) -> list[str]:
    """`(仓库相对名, 内容)` → 悬空指针报告行（只报**确实不存在**的路径）。"""
    absent = [target for target in REMOVED if _tree_absent(target)]
    hits: list[str] = []
    for name, data in files:
        if name in GATE_INPUTS:
            continue
        for target in absent:
            needle = target.encode()
            start = 0
            while (index := data.find(needle, start)) != -1:
                start = index + 1
                if data[:index].endswith(_HOME_PREFIX):
                    continue
                hits.append(f"{name}: {target}")
                break
    return hits


def tracked_files() -> list[tuple[str, bytes]]:
    """git 跟踪、非 markdown、且仍在磁盘上的文件内容（二进制按内容探测跳过）。"""
    names = git_ls_files()
    if names is None:
        pytest.skip("not a git checkout: cannot enumerate tracked files")
    files: list[tuple[str, bytes]] = []
    for name in names:
        if not name or name.endswith(".md"):
            continue
        path = REPO_ROOT / name
        if not path.is_file():
            continue
        data = path.read_bytes()
        if b"\0" in data[:8192]:  # 二进制（图片 / 字体 / 归档）：不是文本，不扫
            continue
        files.append((name, data))
    return files


def test_no_dangling_reference_to_removed_documents() -> None:
    hits = dangling_hits(tracked_files())
    assert not hits, "还有指向已删文档的悬空指针（删指针、留信息）：\n" + "\n".join(
        hits
    )


def test_whitelist_names_still_exist() -> None:
    """白名单是「这些文件存在且把路径当输入」——文件没了就该把它从名单里删掉。"""
    missing = sorted(name for name in GATE_INPUTS if not (REPO_ROOT / name).is_file())
    assert not missing, "白名单里的文件不存在了：\n" + "\n".join(missing)


def test_document_trees_match_the_shared_absent_roots() -> None:
    """文档树清单的根与 ``_support.ABSENT_TREE_ROOTS`` 是同一份知识，别各改一边。"""
    trees = [target for target in REMOVED if target.startswith(("docs/", ".agents/"))]
    assert trees
    stray = sorted(
        target for target in trees if target.split("/")[0] not in ABSENT_TREE_ROOTS
    )
    assert not stray, "这些文档树不在共用的「可整体缺席」根里：\n" + "\n".join(stray)


def test_this_gate_lists_itself_as_an_input() -> None:
    """本文件必须逐字写出被禁的路径，所以它必须在 ``GATE_INPUTS`` 里——漏了它自己就会红。"""
    assert "libs/core/tests/test_dangling_doc_refs.py" in GATE_INPUTS


def test_scan_flags_missing_tree_and_ignores_home_config(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """路径整个不在 ⇒ 真命中的文件红；带 `~/` 的 home 配置值与门禁输入文件不算。"""
    monkeypatch.setattr(sys.modules[__name__], "REPO_ROOT", tmp_path)
    files = [
        ("libs/core/wing/x.py", b"# why: see docs/dev/wake.md\n"),
        ("libs/core/tests/test_config_emit.py", b'"~/.agents/skills/*/SKILL.md"\n'),
        ("libs/core/tests/test_docs_links.py", b'"docs/dev/usage.md"\n'),
    ]
    assert dangling_hits(files) == ["libs/core/wing/x.py: docs/dev/"]


def test_scan_is_quiet_while_the_tree_exists(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """文档树还在 ⇒ 同一个指针不是悬空引用，门禁什么都不说。"""
    (tmp_path / "docs" / "dev").mkdir(parents=True)
    (tmp_path / "scripts" / "demo").mkdir(parents=True)
    (tmp_path / "scripts" / "demo" / "README.md").write_text(
        "# demo\n", encoding="utf-8"
    )
    monkeypatch.setattr(sys.modules[__name__], "REPO_ROOT", tmp_path)
    files = [
        ("libs/core/wing/x.py", b"# why: see docs/dev/wake.md\n"),
        ("scripts/demo/record.py", b"# see scripts/demo/README.md\n"),
    ]
    assert dangling_hits(files) == []


def test_scan_reports_each_file_once_per_tree(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """同一棵树在一个文件里出现多次只报一次（报告是「哪个文件还在指」，不是计数）。"""
    monkeypatch.setattr(sys.modules[__name__], "REPO_ROOT", tmp_path)
    files = [
        (
            "a.py",
            b"# docs/dev/a.md\n# docs/dev/b.md\n# docs/zh/c.md\n",
        )
    ]
    assert dangling_hits(files) == ["a.py: docs/dev/", "a.py: docs/zh/"]
