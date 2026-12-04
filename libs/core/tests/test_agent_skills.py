"""`.agents/skills` 的形态门禁。

两条一致性问题，都是「删散文之前先把事实钉住」：

1. `SKILL.md` 的 frontmatter：`name` 必须等于所在目录名（加载器按目录名发现 skill，
   name 写错就是静默不生效），`description` 必须非空（它是 skill 被检索/选择时唯一的摘要）。
2. `wing-review` 与 `wing-scheduler` 两份 skill 里各有一份**同一份**七条架构审查清单
   （review 的视角定义 × scheduler 派发 review 时的契约）。两份逐字相同才说明「同一个契约」，
   否则 critic 的判据会随派发路径漂移。

条件中立：`.agents/skills` 缺席（消融条件的极简文本状态）即跳过；两个 skill 只有一个时
只查 frontmatter，不比对清单。
"""

from __future__ import annotations

import re
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[3]
SKILLS_DIR = REPO_ROOT / ".agents" / "skills"

_CHECKLIST_FIRST = re.compile(r"^\s*1\. 分层与归属")
_CHECKLIST_ITEM = re.compile(r"^\s*(\d+)\.\s+(.*)$")
_CHECKLIST_LENGTH = 7


def skill_files() -> list[Path]:
    if not SKILLS_DIR.is_dir():
        return []
    return sorted(SKILLS_DIR.glob("*/SKILL.md"))


def frontmatter(text: str) -> dict[str, str]:
    """`---` 包围的 frontmatter 的顶层 `key: value`（不做嵌套 / 多行解析）。"""
    lines = text.splitlines()
    if not lines or lines[0].strip() != "---":
        return {}
    fields: dict[str, str] = {}
    for line in lines[1:]:
        if line.strip() == "---":
            return fields
        key, separator, value = line.partition(":")
        if separator and not line.startswith((" ", "\t")):
            fields[key.strip()] = value.strip()
    return {}


def numbered_checklist(text: str) -> list[str] | None:
    """第一处 `1. 分层与归属` 起的连续编号列表（长度不足或断号时返回 None）。"""
    lines = text.splitlines()
    start = next(
        (i for i, line in enumerate(lines) if _CHECKLIST_FIRST.match(line)), None
    )
    if start is None:
        return None
    items: list[str] = []
    for expected, line in enumerate(lines[start:], 1):
        match = _CHECKLIST_ITEM.match(line)
        if match is None or int(match.group(1)) != expected:
            break
        items.append(match.group(2).strip())
    return items if len(items) == _CHECKLIST_LENGTH else None


def test_skill_frontmatter_matches_directory() -> None:
    skills = skill_files()
    if not skills:
        pytest.skip(".agents/skills absent")
    problems: list[str] = []
    for path in skills:
        fields = frontmatter(path.read_text(encoding="utf-8"))
        expected = path.parent.name
        if fields.get("name") != expected:
            problems.append(
                f"{path}: name={fields.get('name')!r} ≠ 目录名 {expected!r}"
            )
        if not fields.get("description"):
            problems.append(f"{path}: description 为空")
    assert not problems, "SKILL.md frontmatter 不合约定：\n" + "\n".join(problems)


def test_architecture_checklist_is_shared_verbatim() -> None:
    review = SKILLS_DIR / "wing-review" / "SKILL.md"
    scheduler = SKILLS_DIR / "wing-scheduler" / "SKILL.md"
    if not (review.is_file() and scheduler.is_file()):
        pytest.skip("both review skills must exist to compare their checklists")
    review_items = numbered_checklist(review.read_text(encoding="utf-8"))
    scheduler_items = numbered_checklist(scheduler.read_text(encoding="utf-8"))
    assert review_items is not None, "wing-review 的七条架构审查清单不见了"
    assert scheduler_items is not None, "wing-scheduler 的七条架构审查清单不见了"
    assert review_items == scheduler_items, (
        "两份 skill 的架构审查清单不一致（同一份契约只声明一次）：\n"
        + "\n".join(
            f"  {index + 1}. review: {left!r}\n     scheduler: {right!r}"
            for index, (left, right) in enumerate(zip(review_items, scheduler_items))
            if left != right
        )
    )


def test_frontmatter_parser_reads_top_level_keys() -> None:
    text = "---\nname: demo\ndescription: 一句话\ntags: [a, b]\n---\n\n# 标题\n"
    assert frontmatter(text) == {
        "name": "demo",
        "description": "一句话",
        "tags": "[a, b]",
    }
    assert frontmatter("# 没有 frontmatter\n") == {}


def test_checklist_parser_needs_a_full_seven_item_run() -> None:
    text = "前言\n  1. 分层与归属：x\n" + "\n".join(
        f"  {i}. 条目 {i}" for i in range(2, 8)
    )
    assert numbered_checklist(text) == [
        "分层与归属：x",
        *(f"条目 {i}" for i in range(2, 8)),
    ]
    truncated = "\n".join(f"{i}. 条目 {i}" for i in range(1, 7))
    assert numbered_checklist("1. 分层与归属？\n" + truncated) is None
    # 编号断号（第二行又是 1.）时不算列表
    assert numbered_checklist("1. 分层与归属\n1. 别的\n") is None
