"""`.agents/skills` 的形态门禁。

两条一致性问题：

1. `SKILL.md` 的 frontmatter：`name` 必须等于所在目录名（目录名是发现单位，
   `name` 是展示 / 去重键——两者脱钩后同一个 skill 会在不同入口显示成两个名字），
   `description` 必须非空（它是 skill 被检索 / 选择时唯一的摘要）。
2. `wing-review` 与 `wing-scheduler` 两份 skill 里各有一份七条架构审查清单：一边是
   review 的视角定义，另一边是 scheduler 派发 review 时的契约。skill 没有 include
   机制，所以同一份清单只能各写一遍、由这里逐字比对——取舍是「改清单要改两处」，
   换来的是「两条派发路径的判据不会各说各话」。

条件中立：`.agents/skills` 缺席（最小文本状态）即跳过；两个 skill 只有一个时只查
frontmatter，不比对清单。frontmatter 用产品同款的 `python-frontmatter` 解析，读到的就是
加载器读到的东西。
"""

from __future__ import annotations

import re
from pathlib import Path

import frontmatter as frontmatter_module
import pytest
from _support import REPO_ROOT

SKILLS_DIR = REPO_ROOT / ".agents" / "skills"

_CHECKLIST_FIRST = re.compile(r"^\s*1\. 分层与归属")
_CHECKLIST_ITEM = re.compile(r"^\s*(\d+)\.\s+(.*)$")
_CHECKLIST_LENGTH = 7


def skill_files() -> list[Path]:
    if not SKILLS_DIR.is_dir():
        return []
    return sorted(SKILLS_DIR.glob("*/SKILL.md"))


def metadata(path: Path) -> dict[str, object]:
    """`SKILL.md` 的 frontmatter 元数据（与 `wing/context/resources.py` 同一个解析器）。"""
    return frontmatter_module.load(str(path)).metadata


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
        fields = metadata(path)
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


def test_metadata_round_trips_a_skill_header(tmp_path: Path) -> None:
    """扫描面自证：真 frontmatter（含多行 description 块）能被读到。"""
    path = tmp_path / "SKILL.md"
    path.write_text(
        "---\nname: demo\ndescription: >\n  一句话\n  折成两行\n---\n\n# 标题\n",
        encoding="utf-8",
    )
    assert metadata(path)["name"] == "demo"
    assert "一句话" in str(metadata(path)["description"])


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
