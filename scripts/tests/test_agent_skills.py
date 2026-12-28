"""`.agents/skills` 的形态门禁。

两条一致性问题：

1. `SKILL.md` 的 frontmatter：`name` 必须等于所在目录名（目录名是发现单位，
   `name` 是展示 / 去重键——两者脱钩后同一个 skill 会在不同入口显示成两个名字），
   `description` 必须非空（它是 skill 被检索 / 选择时唯一的摘要）。
2. 七条架构审查清单**只有一份**，住在 `wing-review`；`wing-scheduler` 派发 review
   时链接过去，不复制第二份——单一事实来源，改清单只改一处。

`.agents/skills` 不在时跳过；`wing-review` 缺席时清单检查跳过。
"""

from __future__ import annotations

import re
from pathlib import Path

import pytest
import yaml
from _repo_support import REPO_ROOT

SKILLS_DIR = REPO_ROOT / ".agents" / "skills"

_CHECKLIST_FIRST = re.compile(r"^\s*1\. 分层与归属")
_CHECKLIST_ITEM = re.compile(r"^\s*(\d+)\.\s+(.*)$")
_CHECKLIST_LENGTH = 7


def skill_files() -> list[Path]:
    if not SKILLS_DIR.is_dir():
        return []
    return sorted(SKILLS_DIR.glob("*/SKILL.md"))


def metadata(path: Path) -> dict[str, object]:
    lines = path.read_text(encoding="utf-8").splitlines()
    assert lines and lines[0] == "---", f"missing frontmatter in {path}"
    end = lines.index("---", 1)
    fields = yaml.safe_load("\n".join(lines[1:end]))
    assert isinstance(fields, dict), f"invalid frontmatter in {path}"
    return fields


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


def test_architecture_checklist_has_a_single_source() -> None:
    review = SKILLS_DIR / "wing-review" / "SKILL.md"
    scheduler = SKILLS_DIR / "wing-scheduler" / "SKILL.md"
    if not review.is_file():
        pytest.skip("wing-review absent: no checklist to guard")
    assert numbered_checklist(review.read_text(encoding="utf-8")) is not None, (
        "wing-review 的七条架构审查清单不见了"
    )
    if scheduler.is_file():
        text = scheduler.read_text(encoding="utf-8")
        assert numbered_checklist(text) is None, (
            "wing-scheduler 复制了第二份架构清单——清单只住 wing-review，链接过去"
        )
        assert "wing-review" in text, "wing-scheduler 必须链接 wing-review 的审查契约"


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
