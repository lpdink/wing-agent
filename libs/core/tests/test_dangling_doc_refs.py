"""代码里指向**已删文档路径**的悬空指针门禁。

这几套文档可能整体不在（它们的知识已经搬进代码）：`docs/dev` / `docs/zh` / `docs/en` /
`docs/integrations` / `.agents/skills` / `.agents/commands` / `scripts/*/README.md`。
注释、docstring、workflow 注释、脚本文案里任何写成这些路径的句子都是死指针——读者按它找不到
任何东西，而它看起来像个可信的出处。删指针、留信息：不变量与 why 照写，只是不再挂在已删文件上。

判据是 validate-if-present：**只有该路径整个不存在**时才判红。文档还在时（例如 `docs/`
完整、只有 `.agents/` 缺席）这条规则什么都不说，因此文档在不在都通过。

覆盖范围只到「带目录分隔符的路径」（尾斜杠可有可无）。裸文件名（`见 xxx.md`）与章节号
（`契约 §7`）没有目录前缀，判不了存在性，因此不在判据内——它们靠 review 兜，不靠这条门禁。

`:data:`GATE_INPUTS` 是「这些路径字符串是门禁的**被校验输入**」而不是指路的文件清单（文档形态
检查器要写出被检查的路径才能检查它；本文件自己也在清单里，因为它必须逐字登记被禁的路径）。
`~/.agents/skills/*/SKILL.md` 是用户 home 的配置值，不是仓库路径，不算悬空。
"""

from __future__ import annotations

from pathlib import Path

import pytest
from _support import ABSENT_TREE_ROOTS, REPO_ROOT, git_ls_files

#: 会被整体移走的文档路径（目录带尾斜杠；单篇文档写全名）。只列代码里可能被引用的那些——
#: 只被人读的 README 不进判据（读者不会顺着代码注释去找它们）。
#: 报告按文件分组、每文件每条路径一行。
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
        "libs/core/tests/test_agent_skills.py",
        "libs/core/tests/test_dangling_doc_refs.py",
        "libs/core/tests/test_docs_index.py",
        "libs/core/tests/test_docs_links.py",
        "libs/core/tests/test_docs_locale_parity.py",
    }
)

#: 只在 home 目录下成立的同名路径（配置值），不是仓库路径。
_HOME_PREFIX = b"~/"

#: 紧邻路径的这些字节说明命中的不是路径本身（例如 `docs/development`、`xdocs/dev`）。
_CONTINUES = b"_"
_PRECEDES = b"_-."


def _path_absent(target: str, root: Path) -> bool:
    """该路径是否整个不在（= 这一套文本被整体移走）。"""
    return not (root / target.rstrip("/")).exists()


def _mentions(data: bytes, target: str) -> bool:
    """正文里是否有一个**落地**的 `target`（尾斜杠可有可无，`~/` 前缀的配置值不算）。

    两侧都要是边界：`xdocs/dev`、`docs/development` 不是这条路径。
    """
    needle = target.rstrip("/").encode()
    start = 0
    while (index := data.find(needle, start)) != -1:
        start = index + 1
        before = data[max(index - 1, 0) : index]
        after = data[index + len(needle) : index + len(needle) + 1]
        if after and (after.isalnum() or after in _CONTINUES):
            continue
        if before and (before.isalnum() or before in _PRECEDES):
            continue
        if data[max(index - len(_HOME_PREFIX), 0) : index] == _HOME_PREFIX:
            continue
        return True
    return False


def dangling_hits(files: list[tuple[str, bytes]], root: Path = REPO_ROOT) -> list[str]:
    """`(仓库相对名, 内容)` → 悬空指针报告行（只报**确实不存在**的路径）。"""
    absent = [target for target in REMOVED if _path_absent(target, root)]
    hits: list[str] = []
    for name, data in files:
        if name in GATE_INPUTS:
            continue
        hits.extend(f"{name}: {target}" for target in absent if _mentions(data, target))
    return hits


def tracked_files(root: Path = REPO_ROOT) -> list[tuple[str, bytes]]:
    """git 跟踪、非 markdown、且仍在磁盘上的文件内容（二进制按内容探测跳过）。"""
    names = git_ls_files(root=root)
    if names is None:
        pytest.skip("not a git checkout: cannot enumerate tracked files")
    files: list[tuple[str, bytes]] = []
    for name in names:
        if not name or name.endswith(".md"):
            continue
        path = root / name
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


def test_this_gate_lists_itself_as_an_input() -> None:
    """本文件必须逐字写出被禁的路径，所以它必须在 ``GATE_INPUTS`` 里——漏了它自己就会红。"""
    me = Path(__file__).resolve().relative_to(REPO_ROOT).as_posix()
    assert me in GATE_INPUTS


def test_document_trees_match_the_shared_absent_roots() -> None:
    """文档树清单与 ``_support.ABSENT_TREE_ROOTS`` 是同一份知识，两个方向都要对得上。"""
    roots = {target.split("/")[0] for target in REMOVED if target.endswith("/")}
    assert roots <= ABSENT_TREE_ROOTS, (
        "这些树不在共用清单里（链接门禁不认为它们可以整体缺席）：\n"
        + "\n".join(sorted(roots - ABSENT_TREE_ROOTS))
    )
    assert ABSENT_TREE_ROOTS <= roots, (
        "共用清单里的这些树，本门禁没有对应的路径条目：\n"
        + "\n".join(sorted(ABSENT_TREE_ROOTS - roots))
    )


def test_every_removed_path_is_caught(tmp_path: Path) -> None:
    """清单里每条路径都要真的能命中（判据不是空转），且两种写法都算（尾斜杠可有可无）。"""
    for target in REMOVED:
        bare = target.rstrip("/")
        for text in (f"见 {target}。\n", f"见 {bare} 下的内容。\n"):
            hits = dangling_hits([("x.py", text.encode())], root=tmp_path)
            assert hits == [f"x.py: {target}"], (target, text, hits)


def test_left_boundary_keeps_longer_paths_out(tmp_path: Path) -> None:
    """`xdocs/dev` / `mydocs/dev` 不是这条路径（右边界见 `docs/development`）。"""
    files = [
        ("a.py", b"see xdocs/dev/x.md\n"),
        ("b.py", b"see docs/development notes\n"),
        ("c.py", b"see docs/dev\n"),
    ]
    assert dangling_hits(files, root=tmp_path) == ["c.py: docs/dev/"]


def test_scan_flags_missing_tree_and_ignores_home_config(tmp_path: Path) -> None:
    """路径整个不在 ⇒ 真命中的文件红；带 `~/` 的 home 配置值与门禁输入文件不算。"""
    files = [
        ("libs/core/wing/x.py", b"# why: see docs/dev/wake.md\n"),
        ("libs/core/tests/test_config_emit.py", b'"~/.agents/skills/*/SKILL.md"\n'),
        ("libs/core/tests/test_docs_links.py", b'"docs/dev/usage.md"\n'),
    ]
    assert dangling_hits(files, root=tmp_path) == ["libs/core/wing/x.py: docs/dev/"]


def test_scan_is_quiet_while_the_tree_exists(tmp_path: Path) -> None:
    """文档树还在 ⇒ 同一个指针不是悬空引用，门禁什么都不说。"""
    (tmp_path / "docs" / "dev").mkdir(parents=True)
    (tmp_path / "scripts" / "demo").mkdir(parents=True)
    (tmp_path / "scripts" / "demo" / "README.md").write_text(
        "# demo\n", encoding="utf-8"
    )
    files = [
        ("libs/core/wing/x.py", b"# why: see docs/dev/wake.md\n"),
        ("scripts/demo/record.py", b"# see scripts/demo/README.md\n"),
    ]
    assert dangling_hits(files, root=tmp_path) == []


def test_scan_reports_each_file_once_per_tree(tmp_path: Path) -> None:
    """同一棵树在一个文件里出现多次只报一次（报告是「哪个文件还在指」，不是计数）。"""
    files = [("a.py", b"# docs/dev/a.md\n# docs/dev/b.md\n# docs/zh/c.md\n")]
    assert dangling_hits(files, root=tmp_path) == ["a.py: docs/dev/", "a.py: docs/zh/"]


def test_renamed_copy_of_this_gate_hits_exactly_the_removed_set(
    tmp_path: Path,
) -> None:
    """整文件豁免的前提：本文件里的路径字面量**恰好**就是清单本身。

    `root` 用空目录（= 清单里每条都缺席），所以这条断言与仓库当前有哪些文本无关。
    """
    data = Path(__file__).read_bytes()
    hits = dangling_hits([("renamed_copy.py", data)], root=tmp_path)
    assert sorted(hits) == sorted(f"renamed_copy.py: {target}" for target in REMOVED)


def test_git_ls_files_treats_a_missing_git_as_not_a_checkout(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """非仓库（git 返回非零）与没有 git 可执行文件，都走 skip 而不是 error。"""
    assert git_ls_files(root=tmp_path) is None

    def missing_git(*args: object, **kwargs: object) -> None:
        raise OSError("git not found")

    monkeypatch.setattr("_support.subprocess.run", missing_git)
    assert git_ls_files(root=tmp_path) is None


def test_gate_inputs_each_hold_a_listed_path(tmp_path: Path) -> None:
    """豁免不是免检：每个被豁免文件都真的在写清单里的路径，清单过期就要把它摘掉。"""
    for name in sorted(GATE_INPUTS):
        data = (REPO_ROOT / name).read_bytes()
        # 换个不在名单里的名字才扫得到（豁免是按文件名的）。
        hits = dangling_hits([(f"probe/{name}", data)], root=tmp_path)
        assert hits, f"{name} 没有写出任何被禁路径，应从 GATE_INPUTS 移除"
