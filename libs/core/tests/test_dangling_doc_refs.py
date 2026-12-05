"""代码里指向**已删文档**的悬空指针门禁。

最小文本状态（消融条件 C）下 `docs/dev` / `docs/zh` / `docs/en` / `docs/integrations` /
`.agents/skills` / `.agents/commands` / `scripts/*/README.md` 整体不存在；注释、docstring、
workflow 注释、脚本文案里任何指向它们的路径都是死指针——读者按它找不到任何东西，而它看起来
像个可信的出处。删指针、留信息：不变量与 why 照写，只是不再挂在已删文件上。

条件中立（validate-if-present）：**只有那一棵树整棵不在**时才判红。树在（条件 A / B 的文本
子树）时这条规则什么都不说，因此同一份 enforcement 代码在三种文本状态都绿。

白名单 = 把那些路径当**被校验输入**（fixture / 索引名 / 被检查对象的路径）而不是指路用的门禁
文件；`:data:`ALLOWED` 是全部清单。`~/.agents/skills/*/SKILL.md` 是用户 home 的配置值，不是
仓库路径，不算悬空。
"""

from __future__ import annotations

import subprocess
import sys
from pathlib import Path

import pytest
from _support import REPO_ROOT

#: 已整体改写的文档（树以 `/` 结尾；单篇文档写全名）。顺序无关，报告按它分组。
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

#: 这些路径字符串是门禁的**输入**，不是指路：文档形态检查器要写被检查的路径才能检查它。
ALLOWED = frozenset(
    {
        "crates/wing/tests/doc_command_table.rs",
        "libs/core/tests/test_agent_skills.py",
        "libs/core/tests/test_docs_index.py",
        "libs/core/tests/test_docs_links.py",
        "libs/core/tests/test_docs_locale_parity.py",
    }
)

#: 只在 home 目录下成立的同名路径（配置值），不是仓库路径。
_HOME_PREFIX = b"~/"


def _tree_absent(target: str) -> bool:
    """该树 / 文档是否整棵不在（= 这一套文本被整体移走）。"""
    return not (REPO_ROOT / target.rstrip("/")).exists()


def dangling_hits(files: list[tuple[str, bytes]]) -> list[str]:
    """`(仓库相对名, 内容)` → 悬空指针报告行（只报**确实缺席**的树）。"""
    absent = [target for target in REMOVED if _tree_absent(target)]
    hits: list[str] = []
    for name, data in files:
        if name in ALLOWED:
            continue
        for target in absent:
            needle = target.encode()
            start = 0
            while (index := data.find(needle, start)) != -1:
                start = index + 1
                prefix = data[:index]
                if prefix.endswith(_HOME_PREFIX):
                    continue
                hits.append(f"{name}: {target}")
                break
    return hits


def tracked_files() -> list[tuple[str, bytes]]:
    """git 跟踪、非 markdown、且仍在磁盘上的文件内容（二进制按内容探测跳过）。"""
    result = subprocess.run(
        ["git", "ls-files", "-z"],
        cwd=REPO_ROOT,
        capture_output=True,
        check=False,
    )
    if result.returncode != 0:
        pytest.skip("not a git checkout: cannot enumerate tracked files")
    files: list[tuple[str, bytes]] = []
    for name in result.stdout.decode().split("\0"):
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
    missing = sorted(name for name in ALLOWED if not (REPO_ROOT / name).is_file())
    assert not missing, "白名单里的文件不存在了：\n" + "\n".join(missing)


def test_scan_flags_missing_tree_and_ignores_home_config(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """树整棵不在 ⇒ 真命中的文件红；带 `~/` 的 home 配置值与白名单文件不算。"""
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
    """树还在（条件 A / B）⇒ 同一个指针不是悬空引用，门禁什么都不说。"""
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
