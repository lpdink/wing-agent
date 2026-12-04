"""`docs/en` ↔ `docs/zh` 的结构对齐门禁。

同名文档是同篇内容的两版语言：**结构**（标题层级序列、代码块数量）必须一致——两版内容
可以各自措辞，但章节增删与示例数量必须同步，否则读者在一边找不到另一边的东西，翻译就成了
两篇各自漂移的文档。

只查两边都存在的文件；`docs/` 缺席（消融条件的极简文本状态）即跳过。标题与围栏都只在
**代码块外**计数（示例里写的 `# 注释` 不是标题）。
"""

from __future__ import annotations

from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[3]
LOCALES = {"en": REPO_ROOT / "docs" / "en", "zh": REPO_ROOT / "docs" / "zh"}
_FENCE_MARKERS = ("```", "~~~")


def structure(text: str) -> tuple[list[int], int]:
    """(代码块外的标题层级序列, 围栏代码块数量)。"""
    levels: list[int] = []
    fences = 0
    inside = False
    for line in text.splitlines():
        stripped = line.strip()
        if stripped.startswith(_FENCE_MARKERS):
            inside = not inside
            if inside:
                fences += 1
            continue
        if not inside and stripped.startswith("#"):
            levels.append(len(stripped) - len(stripped.lstrip("#")))
    return levels, fences


def paired_documents() -> list[tuple[Path, Path]]:
    """两边都存在同名文档的配对（按文件名排序）。"""
    english, chinese = LOCALES["en"], LOCALES["zh"]
    if not (english.is_dir() and chinese.is_dir()):
        return []
    return [
        (path, chinese / path.name)
        for path in sorted(english.glob("*.md"))
        if (chinese / path.name).is_file()
    ]


def test_locale_documents_share_their_structure() -> None:
    pairs = paired_documents()
    if not pairs:
        pytest.skip("docs/en ↔ docs/zh pairs absent")
    problems: list[str] = []
    for source, translated in pairs:
        source_levels, source_fences = structure(source.read_text(encoding="utf-8"))
        translated_levels, translated_fences = structure(
            translated.read_text(encoding="utf-8")
        )
        if source_levels != translated_levels:
            problems.append(
                f"{source.relative_to(REPO_ROOT)} vs {translated.relative_to(REPO_ROOT)}:"
                f" 标题层级序列不同 {source_levels} != {translated_levels}"
            )
        if source_fences != translated_fences:
            problems.append(
                f"{source.relative_to(REPO_ROOT)} vs {translated.relative_to(REPO_ROOT)}:"
                f" 代码块数量不同 {source_fences} != {translated_fences}"
            )
    assert not problems, "两种语言的同名文档结构不一致：\n" + "\n".join(problems)


def test_structure_ignores_headings_inside_code_blocks() -> None:
    text = "# 标题\n\n```bash\n# 这是注释，不是标题\n```\n\n## 二级\n"
    assert structure(text) == ([1, 2], 1)
