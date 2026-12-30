"""`.agents/skills` 与审查标准的形态门禁。

三条一致性问题：

1. `SKILL.md` 的 frontmatter：`name` 必须等于所在目录名（目录名是发现单位，
   `name` 是展示 / 去重键——两者脱钩后同一个 skill 会在不同入口显示成两个名字），
   `description` 必须非空（它是 skill 被检索 / 选择时唯一的摘要）。
2. 七条架构审查清单**只有一份**，住在 `wing-review`；`wing-scheduler` 派发 review
   时链接过去，不复制第二份——单一事实来源，改清单只改一处。
3. `AGENTS.md` 与 `.github/workflows/wing-review.yml` 的评审提示词必须共享同一份
   退役行为与产品边界判据，并与版本与兼容红线要求保持一致，任一处漂移即失败。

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

_AGENTS_REVIEW_HEADING = "## 审查标准"
_WORKFLOW_REVIEW_HEADING = "## 退役行为与产品边界（强约束）"
_WORKFLOW_COMPAT_HEADING = "## 版本与兼容红线（强约束）"
_REQUIRED_CRITERION = (
    "Wing 0.x 要求自有组件同步升级。",
    "新增仅为已退役行为服务的识别、别名、双形态、启动或恢复提醒、重复推送、UI 或测试契约，按 `[B]` 指出具体调用链。",
    "本节 `[B]` 是对 wing-review 一般分级表的特别约定：即使只增加维护或交互成本，仅供退役行为的提醒或契约仍按 `[B]`。",
    "审查先问，在当前配套版本、全新数据、现有外部协议和正常宿主上下线状态下，这段代码还有谁需要。",
    "若唯一理由是告知用户某旧能力已消失，把说明放进一次性升级文档。",
    "禁止把保全原文件解释为复活旧功能。",
    "若当前运行也触发，分开审查是否需要保存状态、是否需要逐次播报、删除后是否会扩大权限或隐藏实际失败。",
    "真实写入器存量读回、数据无损保全、故障恢复及仍在用的外部协议要分别举证。",
    "不要因 `legacy` 等词是否出现就下结论。",
    "评审同时核对产品边界。",
    "MCP 默认信任和跨 Session 主动选择 ACP 宿主工具是本轮已拍板的产品边界（见团队任务书决定）。",
    "在当前产品边界与 0.x 配套版本内，缺少 Wing 二次授权、未为 T3 建状态管理、普通恢复不做全史碰撞审计均不构成缺陷。",
    "要求额外机制时仍须给出正常写入器、真实数据或公开协议可达的具体例子和测量成本；正常安全缺陷或可达攻击路径仍按 `[B]` 上报。",
    "不得仅凭理论可能性把这些机制加回实现或测试。",
)
_REQUIRED_COMPAT_AGENTS = (
    "0.x.x 阶段自有组件须同步升级，不留 legacy 兼容分支：不为不一致版本做兼容。",
    "升级须保全用户 YAML、已验证的存量文件和安装路径。",
    "旧网关停写后由当前 Go 网关接管，禁止新旧运行时并行写入。",
)
_REQUIRED_COMPAT_WORKFLOW = (
    "阶段：用户必须始终把 gateway、CLI、app 同步更新；我们不承诺任何跨版本不一致的兼容。",
    "绝对不能出现 legacy 兼容代码",
    "存量用户数据、配置及安装路径的保全属于升级要求。",
    "核对读取、继续使用、写回和备份恢复，勿将它们判为组件版本混用。",
    "这些关键词只是线索，须按下方收紧判据核对调用链，不要只凭词面下结论",
    "发现 `legacy` / 旧网关 / 双形态等兼容残留必须在最终报告中明确指出（`文件:行` + 为什么是兼容债），并按 🔴 `[B]` 或 🟡 `[S]` 分级",
    "不得以“兼容旧版本”为理由建议保留分支。",
)


def normalized_plain_text(text: str) -> str:
    """去掉引用前缀、Markdown 强调 / 代码记号与排版空白。"""
    text = re.sub(r"(?m)^\s*>\s?", "", text)
    return re.sub(r"[\s`*]+", "", text)


def assert_required_clauses(text: str, clauses: tuple[str, ...], source: str) -> None:
    haystack = normalized_plain_text(text)
    for clause in clauses:
        needle = normalized_plain_text(clause)
        assert needle in haystack, f"{source} 缺少必需条款：{clause}"


def normalized_review_section(text: str, heading: str, source: str) -> str:
    """按二级标题截取整节，去掉 Markdown 引用前缀与排版空白。"""
    lines = text.splitlines()
    heading_index = next(
        (index for index, line in enumerate(lines) if line.strip() == heading), None
    )
    assert heading_index is not None, f"{source} 缺少审查判据章节：{heading}"
    end = next(
        (
            index
            for index in range(heading_index + 1, len(lines))
            if lines[index].strip().startswith("## ")
        ),
        len(lines),
    )
    body = re.sub(r"(?m)^\s*>\s?", "", "\n".join(lines[heading_index + 1 : end]))
    return re.sub(r"\s+", "", body)


def review_workflow_prompt() -> str:
    workflow = yaml.safe_load(
        (REPO_ROOT / ".github/workflows/wing-review.yml").read_text(encoding="utf-8")
    )
    steps = workflow["jobs"]["wing-review"]["steps"]
    prompts = [
        step["with"]["append_system_prompt"]
        for step in steps
        if isinstance(step.get("with"), dict) and "append_system_prompt" in step["with"]
    ]
    assert len(prompts) == 1, "wing-review 工作流应只有一个评审提示词"
    return prompts[0]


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


def test_review_criterion_matches_between_agents_and_workflow() -> None:
    agents = (REPO_ROOT / "AGENTS.md").read_text(encoding="utf-8")
    prompt = review_workflow_prompt()
    agents_section = normalized_review_section(
        agents, _AGENTS_REVIEW_HEADING, "AGENTS.md"
    )
    prompt_section = normalized_review_section(
        prompt,
        _WORKFLOW_REVIEW_HEADING,
        ".github/workflows/wing-review.yml",
    )
    assert agents_section == prompt_section, (
        "AGENTS.md 与 wing-review.yml 的退役行为/产品边界审查判据不一致："
        "两处必须保持同一份判据"
    )
    assert_required_clauses(agents_section, _REQUIRED_CRITERION, "AGENTS.md 审查判据")
    assert_required_clauses(
        prompt_section, _REQUIRED_CRITERION, "wing-review.yml 审查判据"
    )


def test_version_compat_redline_requirements_are_locked() -> None:
    agents = (REPO_ROOT / "AGENTS.md").read_text(encoding="utf-8")
    prompt = review_workflow_prompt()
    workflow_compat = normalized_review_section(
        prompt, _WORKFLOW_COMPAT_HEADING, ".github/workflows/wing-review.yml"
    )
    assert_required_clauses(agents, _REQUIRED_COMPAT_AGENTS, "AGENTS.md")
    assert_required_clauses(
        workflow_compat,
        _REQUIRED_COMPAT_WORKFLOW,
        ".github/workflows/wing-review.yml 版本与兼容红线",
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
