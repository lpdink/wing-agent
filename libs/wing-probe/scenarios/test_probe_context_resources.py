"""skills / rules 资源加载与「装进系统提示」的整机证据。

资源层（`wing/context/resources.py`）没有自己的状态：它把 glob 命中的文件读成
提示词片段与展示信息，快照交给 `ContextManager`。所以这里的断言全部落在**公开面**上：

- **请求体**：system 段由 `system_prompt` + append + rules + skills 四段按序拼成
  （`ContextManager.system_prompt` 是唯一拼装处）——假 Provider 留档的请求体是
  这段字节的唯一外部证据；
- **`GET /api/session/info`**：`system_prompt` 是同一份拼装结果的投影（跨面一致性），
  `skills_info` 是 `/skills` 的展示面（pattern 清单 + 已加载清单 + 规则文件清单）；
- **`POST /api/settings/set`**：`agents[].skills` / `agents[].rules` 的生效路径。
  它们是 NEXT_SESSION 域（pattern 在 `ContextManager` 构造时固化），保存事务里的
  `skills & rules` 热重载只按**已固化的** pattern 重读文件——所以新 pattern 只对新
  会话生效，旧会话连"重读"都还是老 pattern（这正是下面第二条用例钉住的边界）。

覆盖的资源加载分支：

| 分支 | 触发方式 |
|---|---|
| 相对 glob 基于 workspace 解析 | pattern 是 `skills/**/SKILL.md`，文件在 `<workspace>/skills/` 下 |
| 绝对 glob 原样使用 | pattern 指向 `<env.root>/abs-rules/*.md` |
| `~` 展开（命中不到也算） | pattern 以 `~/` 开头 |
| 目录命中 pattern（`is_file` 为假） | pattern `skills/*` 命中 skill 目录 |
| 缺 frontmatter / frontmatter 解析失败 | 两份坏 SKILL.md |
| 同名 skill 冲突（排序后第一个胜出） | 两个目录写同一个 `name` |
| rules 读取失败（IsADirectoryError / PermissionError） | 目录伪装成 `*.md`、文件 chmod 0 |
| 展示面的三条空分支 | 第二段 pattern 集全部落空 |

为什么不用 `config_text` 直接写 pattern：那会绕过"配置真的能改到"这条公开路径，
而 settings 保存事务恰好是唯一一条**运行期**改 pattern 的入口（也是 `skills &
rules` 热重载的触发点）。
"""

from __future__ import annotations

import os
from pathlib import Path
from typing import Any

import pytest

from wing_probe import Probe, Session, Turn

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
RESOURCES_MODEL = "probe/context-resources"

#: `build_skills_prompt` 的固定首行（skill 块之前的说明段，属提示词字节契约）。
SKILLS_INSTRUCTION_PREFIX = "# Agent Skills"

#: 缺省 agent 模板名（`GET /api/settings/get` 的稀疏文档里那一条）。
DEFAULT_AGENT = "default"


# ── 文件装配（skill / rules 素材）─────────────────────────────────


def _write(path: Path, text: str) -> str:
    """写一份资源文件，返回绝对路径（断言里用同一份字符串对账）。"""
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")
    return str(path)


def is_root() -> bool:
    """是否以 root 运行（chmod 挡不住 root，权限类断言要跳过）。"""
    return hasattr(os, "geteuid") and os.geteuid() == 0


def _skill_md(name: str, description: str) -> str:
    """一份合法 SKILL.md（frontmatter 必须有 name + description）。"""
    return (
        "---\n"
        f"name: {name}\n"
        f"description: {description}\n"
        "---\n"
        f"# {name}\n"
        "Body text is not part of the prompt block.\n"
    )


def _skill_block(name: str, description: str, directory: str) -> str:
    """单个 skill 在提示词里的那一段（`resources.skill_block` 模板镜像）。

    模板是字节契约（一个空行都不能少），这里逐字镜像它——skill 块的形状一旦漂移，
    「skills 段拼进 system」的断言会先红。
    """
    return f'## {name}\n{description}\nMore detail in: "{directory}/SKILL.md" '


def _rules_prompt(pairs: list[tuple[str, str]]) -> str:
    """rules 段的期望值：`路径 + 空行 + 内容` 逐文件拼接（`rules_prompt` 契约）。"""
    parts: list[str] = []
    for path, content in pairs:
        parts.extend([path, content])
    return "\n\n".join(parts)


def _plant_material(workspace: Path) -> dict[str, str]:
    """在 workspace 里摆好素材（合法的在前，坏的在后），返回断言用的路径表。"""
    paths: dict[str, str] = {}

    # ① 合法：单层目录 + 嵌套目录（`**` 递归），以及一条 rules 文件。
    paths["alpha"] = _write(
        workspace / "skills" / "alpha" / "SKILL.md",
        _skill_md("alpha", "first skill in the fixture"),
    )
    paths["nested"] = _write(
        workspace / "skills" / "group" / "nested" / "SKILL.md",
        _skill_md("nested", "recursive glob only"),
    )
    paths["team_rule"] = _write(
        workspace / "rules" / "team.md", "Always answer in lower case."
    )

    # ② 坏素材：同名冲突（目录序靠前的胜出）、缺 frontmatter、frontmatter 非法。
    paths["dup_first"] = _write(
        workspace / "skills" / "dup-a" / "SKILL.md",
        _skill_md("dup", "loaded from dup-a"),
    )
    paths["dup_second"] = _write(
        workspace / "skills" / "dup-b" / "SKILL.md",
        _skill_md("dup", "loaded from dup-b"),
    )
    paths["no_frontmatter"] = _write(
        workspace / "skills" / "plain" / "SKILL.md",
        "# no front matter here\n",
    )
    paths["bad_yaml"] = _write(
        workspace / "skills" / "broken" / "SKILL.md",
        "---\nname: [unclosed\n---\nbody\n",
    )

    # ③ rules 的读取失败面：目录伪装成 *.md（与权限无关），以及一份无读权限的文件
    #    （root 下 chmod 不生效，见调用点的跳过条件）。
    (workspace / "rules" / "directory.md").mkdir(parents=True, exist_ok=True)
    paths["unreadable_rule"] = _write(
        workspace / "rules" / "locked.md", "secret rules nobody can read"
    )
    if not is_root():
        os.chmod(paths["unreadable_rule"], 0o000)

    return paths


async def _set_agent_config(http: Any, *, skills: list[str], rules: list[str]) -> dict:
    """经 Setting API 改 `agents[default].skills / rules`（全文档替换）。

    返回保存回执——调用方对 `changed` / `reload.results` 做断言。稀疏文档里
    `agents` 是列表，定位靠 `name`（`default` 模板名来自 `render_config_yaml`）。
    """
    current = await http.request("GET", "/api/settings/get")
    document = current["values"]
    match = [
        entry for entry in document["agents"] if entry.get("name") == DEFAULT_AGENT
    ]
    assert len(match) == 1, document["agents"]
    agent = match[0]
    agent["skills"] = list(skills)
    agent["rules"] = list(rules)
    return await http.request(
        "POST",
        "/api/settings/set",
        body={"base": current["fingerprint"], "document": document},
    )


def _assert_reload_ok(receipt: dict, *, changed: set[str]) -> None:
    """保存回执：ok / 无问题 / changed 精确 / `skills & rules` 那一项真的跑了。"""
    assert receipt["ok"] is True, receipt
    assert receipt["problems"] == [], receipt
    assert set(receipt["changed"]) == changed, receipt["changed"]
    assert receipt["restart_required"] == [], receipt
    items = {item["name"]: item for item in receipt["reload"]["results"]}
    assert items["skills & rules"]["ok"] is True, receipt["reload"]["results"]


async def _assert_system_prompt_matches_info(
    probe: Probe, session: Session, *, index: int
) -> tuple[str, dict]:
    """对账「请求体的 system 段」与「`GET /api/session/info.system_prompt`」。

    两处是同一份拼装的两个投影：请求体是模型真正看到的字节，info 是展示 / 命令面的
    读口。返回 `(system 正文, info 响应)`，供调用方继续做顺序 / 内容断言。
    """
    view = probe.context(RESOURCES_MODEL, index=index)
    assert view.system is not None, view.describe()
    info = await session.info()
    assert info["system_prompt"] == view.system, (info["system_prompt"], view.system)
    return view.system, info


@pytest.mark.probe_env(models=[RESOURCES_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_patterns_load_rules_and_skills_into_the_system_prompt(
    probe: Probe,
) -> None:
    """改 pattern → 热重载 → 系统提示里有 rules 段与 skills 段（顺序固定）。

    WHEN `agents[0].skills = ["skills/**/SKILL.md", "skills/*"]`、
    `agents[0].rules = ["rules/*.md", "<abs>/*.md", "~/.wing-probe-nonexistent/rules/*.md"]`
    保存
    THEN 回执的 `skills & rules` 项 ok；**已存在**的会话下一轮请求的 system 段
    按 `system_prompt → rules → skills` 排列；`GET /api/session/info` 的
    `system_prompt` 与之逐字相同，`skills_info` 列出 pattern 清单、已加载 skill
    （同名冲突取目录序靠前者）与被读到的规则文件（含绝对路径那一份）。

    素材里同时埋着坏文件（缺 frontmatter / frontmatter 非法 / 目录伪装成 .md /
    无读权限），它们必须**只被跳过**：整轮照常收尾、不出现 error 事件。
    """
    probe.register(RESOURCES_MODEL, Turn.of(text="noted"), Turn.of(text="noted again"))
    # 先建一个会话：pattern 在 CM 构造时固化，所以它**不该**被后续保存改到。
    stale = await probe.session(model=RESOURCES_MODEL)
    paths = _plant_material(probe.workspace)

    # 绝对路径那一份 rules：pattern 不走 workspace（_resolve_patterns 的 isabs 分支）。
    absolute_dir = probe.env.root / "abs-rules"
    absolute_rule = _write(absolute_dir / "absolute.md", "Absolute rules apply too.")

    http = probe.driver_required.http
    receipt = await _set_agent_config(
        http,
        skills=["skills/**/SKILL.md", "skills/*"],
        rules=[
            "rules/*.md",
            str(absolute_dir / "*.md"),
            "~/.wing-probe-nonexistent/rules/*.md",
        ],
    )
    _assert_reload_ok(
        receipt,
        changed={
            "agents[0].skills[0]",
            "agents[0].skills[1]",
            "agents[0].rules[0]",
            "agents[0].rules[1]",
            "agents[0].rules[2]",
        },
    )

    # `agents[].skills / rules` 是 NEXT_SESSION apply 域：新会话才拿到新 pattern，
    # 旧会话的 pattern 快照（构造期固化）不受保存影响——这是刻意分离的两件事。
    session = await probe.session(model=RESOURCES_MODEL)
    result = await session.chat("follow the rules")
    assert result.data["subtype"] == "success", result.data
    session.watch.assert_never("error")

    # ① 请求体：rules 段在前、skills 段在后，base system 在最前。
    system, info = await _assert_system_prompt_matches_info(probe, session, index=0)
    assert system.startswith(probe.env.system_prompt), system

    rules_text = _rules_prompt(
        [
            (paths["team_rule"], "Always answer in lower case."),
            (absolute_rule, "Absolute rules apply too."),
        ]
    )
    alpha_block = _skill_block(
        "alpha", "first skill in the fixture", str(probe.workspace / "skills" / "alpha")
    )
    nested_block = _skill_block(
        "nested",
        "recursive glob only",
        str(probe.workspace / "skills" / "group" / "nested"),
    )
    dup_block = _skill_block(
        "dup", "loaded from dup-a", str(probe.workspace / "skills" / "dup-a")
    )
    second_dup_block = _skill_block(
        "dup", "loaded from dup-b", str(probe.workspace / "skills" / "dup-b")
    )

    assert rules_text in system, system
    assert SKILLS_INSTRUCTION_PREFIX in system, system
    for block in (alpha_block, nested_block, dup_block):
        assert block in system, system
    assert second_dup_block not in system, system
    assert system.index(rules_text) < system.index(SKILLS_INSTRUCTION_PREFIX), system

    # 坏素材的内容一个字都不进提示词。
    for path in ("no_frontmatter", "bad_yaml"):
        assert paths[path] not in system, (path, system)
    # 无读权限那份只在 chmod 真的挡得住时才算素材（root 下它会被正常读进来）。
    if not is_root():
        assert paths["unreadable_rule"] not in system, system
        assert "secret rules nobody can read" not in system, system
    assert "loaded from dup-b" not in system, system

    # ② 展示面：pattern 清单 + 已加载清单 + 规则文件清单（`render_skills_info`）。
    skills_info = info["skills_info"]
    assert "📚 Skills patterns:" in skills_info, skills_info
    assert "  - skills/**/SKILL.md" in skills_info, skills_info
    assert "已加载的 Skills:" in skills_info, skills_info
    assert "  alpha: first skill in the fixture" in skills_info, skills_info
    assert "  nested: recursive glob only" in skills_info, skills_info
    assert "  dup: loaded from dup-a" in skills_info, skills_info
    assert "Rules patterns:" in skills_info, skills_info
    assert "已加载的 Rules 文件:" in skills_info, skills_info
    assert f"  {paths['team_rule']}" in skills_info, skills_info
    assert f"  {absolute_rule}" in skills_info, skills_info

    # ③ 链上事实不受影响（资源是提示词，不是会话状态）。
    history = probe.history(session)
    assert [message["role"] for message in history.messages()] == ["user", "assistant"]
    history.assert_chain_invariants()

    # ④ 保存前就存在的会话：pattern 仍为空，提示词只有 base system（apply 域边界）。
    stale_result = await stale.chat("legacy session")
    assert stale_result.data["subtype"] == "success", stale_result.data
    stale_system = probe.context(RESOURCES_MODEL, index=1).system
    assert stale_system == probe.env.system_prompt, stale_system
    stale_info = await stale.info()
    assert stale_info["system_prompt"] == probe.env.system_prompt, stale_info
    assert "已加载的 Skills:" not in stale_info["skills_info"], stale_info[
        "skills_info"
    ]
    assert "📚 Skills patterns:" not in stale_info["skills_info"], stale_info[
        "skills_info"
    ]


@pytest.mark.probe_env(models=[RESOURCES_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_pattern_switch_to_broken_targets_drops_every_resource(
    probe: Probe,
) -> None:
    """pattern 改到「全落空」的集合 → 两段提示词都消失，展示面走空分支。

    WHEN 先装好一份可用资源（skills + rules），随后把 pattern 改成只命中坏素材
    （缺 frontmatter 的 SKILL.md / 目录伪装成 .md）而 rules 只留无读权限的那份
    THEN 下一轮请求的 system 段回到只有 base system prompt；`skills_info` 落到
    「暂无已加载的 Skills」与「暂无已加载的 Rules 文件」两条空分支；会话照常收尾。

    这条是**收窄**方向的策略转换：资源消失后前缀回到原样（`skills & rules` 热重载
    必须真的把缓存快照一起换掉，否则展示面与提示词会各说一套）。
    """
    probe.register(RESOURCES_MODEL, Turn.of(text="first"), Turn.of(text="second"))
    _plant_material(probe.workspace)
    http = probe.driver_required.http

    await _set_agent_config(
        http, skills=["skills/**/SKILL.md"], rules=["rules/team.md"]
    )
    session = await probe.session(model=RESOURCES_MODEL)
    first = await session.chat("with resources")
    assert first.data["subtype"] == "success", first.data
    with_resources = probe.context(RESOURCES_MODEL, index=0).system
    assert with_resources is not None
    assert SKILLS_INSTRUCTION_PREFIX in with_resources, with_resources

    receipt = await _set_agent_config(
        http, skills=["skills/plain/SKILL.md"], rules=["rules/directory.md"]
    )
    _assert_reload_ok(receipt, changed={"agents[0].skills[0]", "agents[0].rules[0]"})

    stripped_session = await probe.session(model=RESOURCES_MODEL)
    second = await stripped_session.chat("without resources")
    assert second.data["subtype"] == "success", second.data
    stripped, info = await _assert_system_prompt_matches_info(
        probe, stripped_session, index=1
    )
    assert stripped == probe.env.system_prompt, stripped

    skills_info = info["skills_info"]
    assert "暂无已加载的 Skills" in skills_info, skills_info
    assert "暂无已加载的 Rules 文件" in skills_info, skills_info
    assert "  - skills/plain/SKILL.md" in skills_info, skills_info
    stripped_session.watch.assert_never("error")

    # 收窄只对新会话生效：旧会话的 pattern 快照还在，提示词与展示面都不动
    # （`skills & rules` 热重载只重算文件，不重读配置）。
    kept = await session.info()
    assert kept["system_prompt"] == with_resources, kept["system_prompt"]
    assert "已加载的 Skills:" in kept["skills_info"], kept["skills_info"]


@pytest.mark.probe_env(models=[RESOURCES_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_new_session_resolves_the_same_patterns_independently(
    probe: Probe,
) -> None:
    """`skills & rules` 热重载让**已存在**的会话看见新文件（pattern 不变）。

    WHEN 会话按 `skills/**/SKILL.md` 跑过一轮后，新增一个 skill 目录并
    `POST /api/system/reload`
    THEN 该会话的 `skills_info` 与下一轮请求的 system 段里都有新 skill；同 pattern 下
    新建的第二个会话拿到逐字相同的 system 段（内容由文件决定，不是进程级缓存）。
    """
    probe.register(
        RESOURCES_MODEL,
        Turn.of(text="shared one"),
        Turn.of(text="shared two"),
        Turn.of(text="shared three"),
    )
    _write(
        probe.workspace / "skills" / "alpha" / "SKILL.md",
        _skill_md("alpha", "before reload"),
    )
    http = probe.driver_required.http
    await _set_agent_config(
        http, skills=["skills/**/SKILL.md"], rules=["rules/none.md"]
    )
    session = await probe.session(model=RESOURCES_MODEL)

    first = await session.chat("before the new skill")
    assert first.data["subtype"] == "success", first.data
    before = probe.context(RESOURCES_MODEL, index=0).system
    assert before is not None
    assert "before reload" in before, before

    # 新增 skill（不改 pattern）→ reload 让已存在的会话重算快照。
    added = _write(
        probe.workspace / "skills" / "added" / "SKILL.md",
        _skill_md("added", "appeared after a reload"),
    )
    reload_receipt = await http.request("POST", "/api/system/reload", body={})
    item = {entry["name"]: entry for entry in reload_receipt["results"]}[
        "skills & rules"
    ]
    assert item["ok"] is True, reload_receipt

    other = await probe.session(model=RESOURCES_MODEL)
    second = await session.chat("after the new skill")
    assert second.data["subtype"] == "success", second.data
    after = probe.context(RESOURCES_MODEL, index=1).system
    assert after is not None
    assert "appeared after a reload" in after, after
    listed = await _skills_info(probe, session)
    assert "  added: appeared after a reload" in listed, listed
    assert "  alpha: before reload" in listed, listed
    assert listed.count("Skills patterns:") == 1, listed
    assert str(added) in after, after

    # 新会话按同一份 pattern 得到同一段提示词（资源内容由文件决定）。
    third = await other.chat("from the second session")
    assert third.data["subtype"] == "success", third.data
    other_system = probe.context(RESOURCES_MODEL, index=2).system
    assert other_system == after, (other_system, after)
    assert [message["role"] for message in probe.history(session).messages()] == [
        "user",
        "assistant",
        "user",
        "assistant",
    ]


async def _skills_info(probe: Probe, session: Session) -> str:
    """`GET /api/session/info` 的 `skills_info`（展示面唯一读口）。"""
    return (await session.info())["skills_info"]
