"""索引类文档与实际文件树的一致性门禁。

三件事，被检查的文档或章节不在时一一跳过：

1. `docs/dev/README.md` 的索引覆盖 `docs/dev/` 下除自身外的全部 `*.md`；
2. AGENTS.md 的「深潜阅读」节：引用的 `docs/dev/*.md` 全部存在，且 `docs/dev/` 下的文档
   （README 除外）全部被引用；
3. AGENTS.md 的「项目结构」节：节内反引号里列出的路径必须存在（单向——只查列出的路径，
   不要求新模块被登记）。解析规则见 :func:`structure_violations`。

两条索引**都**强制完备，是刻意的：AGENTS.md 深潜节是面向 agent 的入口，`docs/dev/README.md`
是面向人的索引；代价是新增一篇文档要在两处登记（漏一处就红一次），换来的是两条入口都不会
漏页。

`structure_violations` 的基址是启发式（仓库根 + 本节里真实存在路径的祖先目录），所以它能
保证的是「列出的名字**在仓库里完全不存在**」与「改名成另一个不存在的名字」会红；把某个条目
挪到另一个已存在的同名目录下它看不出来。
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

import pytest
from _markdown import fence_flags, heading_level
from _repo_support import REPO_ROOT

AGENTS = REPO_ROOT / "AGENTS.md"
DEV_DOCS = REPO_ROOT / "docs" / "dev"
DEV_INDEX = DEV_DOCS / "README.md"

_DEEP_DIVE_HEADING = "深潜阅读"
_STRUCTURE_HEADING = "项目结构"
_DEV_REF = re.compile(r"docs/dev/([A-Za-z0-9_.\-]+\.md)")
_INLINE_CODE = re.compile(r"`([^`]+)`")
_BRACE_GROUP = re.compile(r"^(?P<pre>.*)\{(?P<group>[^{}]*)\}(?P<post>.*)$")
_GLOB_CHARS = frozenset("*?[")


def section(text: str, heading: str, *, level: int = 2) -> list[str] | None:
    """markdown 里 `level` 级标题 `heading` 的正文行（到下一个同级或更高级标题为止）。

    节的**边界**只在围栏代码块外认标题（块里的 `# 注释` 不是标题，否则会提前截断本节），
    返回的却是**原始行**：内容本身住在围栏里也要照原样交出去（AGENTS.md 的项目结构树就是
    一个整块的围栏）。
    """
    lines = text.splitlines()
    inside = fence_flags(text)
    start: int | None = None
    for index, line in enumerate(lines):
        if inside[index]:
            continue
        line_level = heading_level(line)
        if start is None:
            if line_level == level and heading in line:
                start = index + 1
            continue
        if line_level is not None and line_level <= level:
            return lines[start:index]
    return None if start is None else lines[start:]


def dev_doc_names() -> list[str]:
    """`docs/dev/` 下的文档名（README 是索引自身，不在被索引之列）。"""
    if not DEV_DOCS.is_dir():
        return []
    return sorted(p.name for p in DEV_DOCS.glob("*.md") if p.name != DEV_INDEX.name)


def _candidates(token: str) -> list[str]:
    """反引号 token → 待解析的路径候选（花括号组展开成多个）。"""
    match = _BRACE_GROUP.match(token)
    if match is None:
        return [token]
    return [
        f"{match.group('pre')}{part.strip()}{match.group('post')}"
        for part in match.group("group").split(",")
    ]


def _resolves(base: Path, candidate: str) -> bool:
    direct = base / candidate
    if direct.exists():
        return True
    if any(ch in _GLOB_CHARS for ch in candidate):
        return False
    # 花括号组给的是模块名（`common/{e2e,guard,pty}` = `common/*.rs`）：同名带后缀也算。
    return any(direct.parent.glob(direct.name + ".*"))


def _header_bases(lines: list[str]) -> list[str]:
    """小节标题里写明的模块基址（`### 后端：`gateway/internal/``）。"""
    return [
        match.group(1)
        for line in lines
        if line.startswith("### ")
        for match in _INLINE_CODE.finditer(line)
    ]


def _is_inside_repo(path: Path) -> bool:
    return path == REPO_ROOT or REPO_ROOT in path.parents


def _anchor_bases(lines: list[str]) -> set[Path]:
    """可作相对路径基址的目录集。

    仓库根 + 小节标题里的模块基址 + 「本节里真实存在的反引号路径」的仓内祖先目录
    （结构树会把 `crates/wing/tests/common/` 下的模块写成 `common/{e2e,guard,pty}`，
    而 `examples/export_logo.rs` 这类条目相对的是 `crates/wing/`）。
    """
    bases = {REPO_ROOT}
    bases.update(REPO_ROOT / name for name in _header_bases(lines))
    seeds: list[Path] = []
    for line in lines:
        for match in _INLINE_CODE.finditer(line):
            for candidate in _candidates(match.group(1)):
                seeds.extend(
                    base / candidate
                    for base in tuple(bases)
                    if (base / candidate).exists()
                )
    for seed in seeds:
        if seed.is_dir():
            bases.add(seed)
        bases.update(parent for parent in seed.parents if _is_inside_repo(parent))
    return bases


def structure_violations(text: str) -> list[str]:
    """「项目结构」节里列出却不存在的路径（空列 = 无漂移）。"""
    lines = section(text, _STRUCTURE_HEADING)
    if lines is None:
        return []
    bases = _anchor_bases(lines)
    missing: list[str] = []
    for line in lines:
        for match in _INLINE_CODE.finditer(line):
            token = match.group(1)
            if "/" not in token or token.startswith("/"):
                # `/ws/term`、`/ss` 是路由与命令，不是仓库内路径。
                continue
            if "*" in token:
                # glob 模式（如 `src/**`）不是字面路径。
                continue
            if not any(
                _resolves(base, candidate)
                for candidate in _candidates(token)
                for base in bases
            ):
                missing.append(token)
    return missing


def test_docs_dev_index_covers_every_doc() -> None:
    names = dev_doc_names()
    if not names or not DEV_INDEX.is_file():
        pytest.skip("docs/dev index absent: nothing to cross-check")
    text = DEV_INDEX.read_text(encoding="utf-8")
    unindexed = [name for name in names if f"]({name})" not in text]
    assert not unindexed, (
        "docs/dev/README.md 的索引漏了这些文档（每篇都要有一行 `| [name](name) | … |`）：\n"
        + "\n".join(unindexed)
    )


def test_agents_deep_dive_references_dev_docs() -> None:
    if not AGENTS.is_file():
        pytest.skip("AGENTS.md absent")
    lines = section(AGENTS.read_text(encoding="utf-8"), _DEEP_DIVE_HEADING)
    if lines is None:
        pytest.skip("AGENTS.md has no deep-dive section")
    referenced = {
        name for line in lines for name in _DEV_REF.findall(line) if name != "README.md"
    }
    assert referenced, "深潜节存在但没有任何 docs/dev/*.md 引用"
    missing = sorted(name for name in referenced if not (DEV_DOCS / name).is_file())
    assert not missing, "深潜节引用了不存在的文档：\n" + "\n".join(missing)
    unlisted = sorted(set(dev_doc_names()) - referenced)
    assert not unlisted, (
        "docs/dev 下这些文档没进 AGENTS.md 的深潜节（要么登记、要么删掉）：\n"
        + "\n".join(unlisted)
    )


def test_agents_structure_paths_exist() -> None:
    if not AGENTS.is_file():
        pytest.skip("AGENTS.md absent")
    text = AGENTS.read_text(encoding="utf-8")
    if section(text, _STRUCTURE_HEADING) is None:
        pytest.skip("AGENTS.md has no project-structure section")
    missing = structure_violations(text)
    assert not missing, "AGENTS.md 结构树列出的路径在仓库里不存在：\n" + "\n".join(
        missing
    )


def test_section_extraction_stops_at_same_level() -> None:
    text = "## a\nx\n### a1\ny\n## b\nz\n"
    assert section(text, "a") == ["x", "### a1", "y"]
    assert section(text, "b") == ["z"]
    assert section(text, "missing") is None


def _fake_repo(tmp_path: Path, files: list[str]) -> Path:
    for name in files:
        path = tmp_path / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("", encoding="utf-8")
    return tmp_path


def test_structure_violations_flags_renamed_entry(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """扫描面自证：相对基址不存在的条目被点名，存在的条目与路由路径安静通过。"""
    monkeypatch.setattr(
        sys.modules[__name__],
        "REPO_ROOT",
        _fake_repo(tmp_path, ["gateway/internal/session/session.go"]),
    )
    text = (
        "## 项目结构\n"
        "### 后端：`gateway/internal/`\n"
        "`session/session.go` 在；`session/renamed.go` 不在；`/ws/term` 是路由不是文件。\n"
        "`src/**` 是 glob 不是字面路径。\n"
        "## 下一节\n"
        "`nope/missing.py` 不在结构节里，不检查\n"
    )
    assert structure_violations(text) == ["session/renamed.go"]


def test_structure_tree_inside_a_fence_is_still_checked(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """结构树整个住在围栏里（AGENTS.md 就是这样）：围栏内的路径必须照样检查。

    节的边界只在围栏外认标题，正文（含围栏里的整棵树）按原始行交给扫描——按围栏剥正文
    会把这份结构索引整块漏掉。
    """
    monkeypatch.setattr(
        sys.modules[__name__],
        "REPO_ROOT",
        _fake_repo(tmp_path, ["gateway/internal/session/session.go"]),
    )
    text = (
        "## 项目结构\n"
        "### 后端：`gateway/internal/`\n"
        "```\n"
        "├── `session/session.go`    # 存在\n"
        "├── `session/renamed.go`    # 不存在\n"
        "```\n"
        "## 下一节\n"
    )
    assert structure_violations(text) == ["session/renamed.go"]


def test_headings_inside_a_fence_do_not_end_the_section() -> None:
    """围栏里的 `# 注释` 不是标题，不会把本节提前截断。"""
    text = "## 节\n```\n# 不是标题\n```\n仍在本节\n## 下一节\nx\n"
    assert section(text, "节") == ["```", "# 不是标题", "```", "仍在本节"]


def test_structure_violations_resolves_brace_groups_and_base_ancestors(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    repo = _fake_repo(
        tmp_path,
        [
            "crates/wing/tests/common/e2e.rs",
            "crates/wing/tests/common/guard.rs",
            "crates/wing/tests/common/pty.rs",
            "crates/wing/examples/export_logo.rs",
            "crates/wing/benches/stream_render.rs",
        ],
    )
    (repo / "crates" / "wing" / "tests" / "fixtures").mkdir(parents=True)
    monkeypatch.setattr(sys.modules[__name__], "REPO_ROOT", repo)
    text = (
        "## 项目结构\n"
        "| `crates/wing/tests/` | 支撑模块 `common/{e2e,guard,pty}` 与 `fixtures/` |\n"
        "| `crates/wing/benches/` | 例子 `examples/export_logo.rs` |\n"
    )
    assert structure_violations(text) == []
