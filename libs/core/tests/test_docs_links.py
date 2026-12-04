"""文档相对链接的落点门禁。

`git ls-files '*.md'` 里每一处 markdown 的相对链接（`](path)` 与 `](path#anchor)` 的 path
部分）必须在仓库里落得到文件或目录。`http(s)` / `mailto` / 其它 scheme / 纯锚点 / 以 `/`
开头的站点绝对路径不在此列——它们不指向仓库内的文件。

代码围栏与行内代码里的 `](...)` **不是链接**（CommonMark 在代码 span 内不解析链接），
先剥掉再扫（见 `_markdown.strip_code`）。

缺席即跳过（两种形态）：文件被跟踪但不在磁盘上（删了没提交）→ 跳过那一个文件；链接落点
落在 :data:`ABSENT_TREE_ROOTS` 里的文档树、且那棵树**整棵不在**（例如 `docs/` 被整体移走）
→ 跳过那一条链接。整棵树还在、只是某一篇被删或改名时仍然是红——那才是要抓的漂移；树名写错
（`doc/dev/x.md`）或根级文件被删（`AGENTS.md`）也仍然是红，白名单只管这两棵会被整体移走的树。
"""

from __future__ import annotations

import re
import subprocess
import sys
from pathlib import Path
from urllib.parse import unquote

import pytest
from _markdown import fence_flags, strip_code
from _support import REPO_ROOT

#: 只看 git 跟踪的文件；这些目录即便被跟踪也不在交付面内（vendored / 构建产物）。
EXCLUDED_PARTS = frozenset({"node_modules", "target", "vendor", ".venv"})

#: 会被**整棵**改写的文档树：最小文本状态下它们整体缺席，此时指向它们的链接按「该文档集
#: 缺席」跳过。白名单故意只有这两棵树——别的路径（含树名打错一个字母）一律严格。
ABSENT_TREE_ROOTS = frozenset({"docs", ".agents"})

_LINK = re.compile(r"\]\(\s*([^)\s]+)")
_SCHEME = re.compile(r"^[a-zA-Z][a-zA-Z0-9+.\-]*:")


def relative_links(text: str) -> list[str]:
    """正文里的相对链接目标（已剥掉 `#anchor`，外部 scheme / 站点绝对路径 / 空目标不在内）。"""
    targets: list[str] = []
    for match in _LINK.finditer(strip_code(text)):
        raw = match.group(1)
        if not raw or raw.startswith("#") or raw.startswith("/") or _SCHEME.match(raw):
            continue
        path = unquote(raw.split("#", 1)[0])
        if path:
            targets.append(path)
    return targets


def _tree_absent(markdown: Path, target: str) -> bool:
    """落点落在白名单文档树里、而那棵树整棵不在（= 这一套文档被整体移走）。"""
    try:
        relative = (markdown.parent / target).resolve().relative_to(REPO_ROOT)
    except ValueError:  # 跑到仓库外：不是仓库内文档，交给普通存在性判定
        return False
    if not relative.parts or relative.parts[0] not in ABSENT_TREE_ROOTS:
        return False
    return not (REPO_ROOT / relative.parts[0]).exists()


def unresolvable_links(markdown: Path, text: str) -> list[str]:
    """该文档里落不到实际文件的链接目标（整棵文档树缺席的不算）。"""
    return [
        target
        for target in relative_links(text)
        if not (markdown.parent / target).exists()
        and not _tree_absent(markdown, target)
    ]


def tracked_markdown_paths(names: list[str]) -> list[Path]:
    """仓库相对名 → 要扫描的文档（排除 vendored 目录与磁盘上已经不存在的）。"""
    return [
        REPO_ROOT / name
        for name in names
        if name
        and not (set(Path(name).parts) & EXCLUDED_PARTS)
        and (REPO_ROOT / name).is_file()
    ]


def tracked_markdown() -> list[Path]:
    """git 跟踪、且仍在磁盘上的 markdown。"""
    result = subprocess.run(
        ["git", "ls-files", "-z", "*.md"],
        cwd=REPO_ROOT,
        capture_output=True,
        check=False,
    )
    if result.returncode != 0:
        pytest.skip("not a git checkout: cannot enumerate tracked markdown")
    return tracked_markdown_paths(result.stdout.decode().split("\0"))


def test_tracked_markdown_relative_links_resolve() -> None:
    broken: list[str] = []
    for markdown in tracked_markdown():
        text = markdown.read_text(encoding="utf-8", errors="replace")
        broken.extend(
            f"{markdown.relative_to(REPO_ROOT)}: {target}"
            for target in unresolvable_links(markdown, text)
        )
    assert not broken, "markdown 相对链接的目标不存在：\n" + "\n".join(broken)


def test_scan_finds_links_and_skips_code(tmp_path: Path) -> None:
    """扫描面自证：真链接被检出、代码里的 `](...)` 被剥掉、外部与锚点被跳过。"""
    (tmp_path / "docs" / "dev").mkdir(parents=True)
    (tmp_path / "docs" / "dev" / "architecture.md").write_text(
        "# a\n", encoding="utf-8"
    )
    markdown = tmp_path / "AGENTS.md"
    text = (
        "见 [架构](docs/dev/architecture.md) 与 [锚点](docs/dev/architecture.md#1-x)。\n"
        "外部 [站点](https://example.com/a.md)、[信](mailto:a@b.c)、[根](/docs/x.md)。\n"
        "行内代码 `![alt](missing-a.png)` 不是链接。\n"
        "```text\n![alt](missing-b.png)\n[label]: missing-c.md\n```\n"
        "围栏之后 [最后一个](missing-d.md)。\n"
    )
    markdown.write_text(text, encoding="utf-8")
    assert relative_links(text) == [
        "docs/dev/architecture.md",
        "docs/dev/architecture.md",
        "missing-d.md",
    ]
    assert unresolvable_links(markdown, text) == ["missing-d.md"]


def test_multi_backtick_span_is_skipped() -> None:
    text = "``![alt](inside-span.png)`` 与 [真链接](docs/dev/README.md)\n"
    assert relative_links(text) == ["docs/dev/README.md"]


def test_link_into_a_removed_document_tree_is_skipped(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """`docs/` 整棵不在 ⇒ 跳过；`docs/` 在而某一篇不在 ⇒ 仍然红。"""
    markdown = tmp_path / "README.md"
    markdown.write_text("见 [接龙](docs/dev/usage.md)。\n", encoding="utf-8")
    text = markdown.read_text(encoding="utf-8")
    monkeypatch.setattr(sys.modules[__name__], "REPO_ROOT", tmp_path)
    assert unresolvable_links(markdown, text) == []

    (tmp_path / "docs" / "dev").mkdir(parents=True)
    assert unresolvable_links(markdown, text) == ["docs/dev/usage.md"]


def test_absent_tree_whitelist_does_not_hide_typos_or_root_files(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """白名单只认整棵文档树：树名打错、或根级文件被删，都仍然是坏链。"""
    monkeypatch.setattr(sys.modules[__name__], "REPO_ROOT", tmp_path)
    markdown = tmp_path / "README.md"
    text = "见 [接龙](doc/dev/usage.md) 与 [根](AGENTS.md)。\n"
    markdown.write_text(text, encoding="utf-8")
    assert unresolvable_links(markdown, text) == ["doc/dev/usage.md", "AGENTS.md"]


def test_both_document_roots_may_be_absent(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """`docs/` 与 `.agents/` 都在白名单里（两棵都会被整体移走）。"""
    monkeypatch.setattr(sys.modules[__name__], "REPO_ROOT", tmp_path)
    markdown = tmp_path / "README.md"
    text = "见 [接龙](docs/dev/usage.md) 与 [技能](.agents/skills/x/SKILL.md)。\n"
    markdown.write_text(text, encoding="utf-8")
    assert unresolvable_links(markdown, text) == []


def test_tracked_markdown_closes_every_fence() -> None:
    """每篇文档的围栏代码块必须闭合。

    未闭合的围栏会把后半篇都算成代码，链接门禁因此看不见它——而且这样的文档在渲染时
    本来也是坏的（表格行会被多行 code span 拆断）。
    """
    unbalanced = [
        str(path.relative_to(REPO_ROOT))
        for path in tracked_markdown()
        if (flags := fence_flags(path.read_text(encoding="utf-8", errors="replace")))
        and flags[-1]
    ]
    assert not unbalanced, "这些文档有未闭合的围栏代码块：\n" + "\n".join(unbalanced)


def test_tracked_but_deleted_markdown_is_skipped(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """git 跟踪但磁盘已删的文件不参与扫描（否则 `FileNotFoundError` 而不是跳过）。"""
    (tmp_path / "docs" / "dev").mkdir(parents=True)
    (tmp_path / "docs" / "dev" / "usage.md").write_text("# x\n", encoding="utf-8")
    monkeypatch.setattr(sys.modules[__name__], "REPO_ROOT", tmp_path)
    assert tracked_markdown_paths(
        ["docs/dev/usage.md", "docs/dev/deleted.md", "node_modules/x.md", ""]
    ) == [tmp_path / "docs" / "dev" / "usage.md"]
