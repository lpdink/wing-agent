"""资源发现与扩展点：skills / rules / prompt 命令 / hooks。

这四样都是「配置里写 glob，运行期读文件」的同一族扩展点，产品契约也都在文件形态上：
**读到什么进上下文、坏文件怎么被跳过、注销后怎么消失**。既有场景只用到 hook 的
``before_session_start`` 注入（``test_session_persistence``）与 reload 的六项名字序
（``test_system_reload``）；本文件补齐文件层与管道的其余形态：

1. ``agents[].skills`` / ``rules`` 的 glob 解析：相对 workspace vs 绝对路径、
   ``**`` 递归、目录命中（跳过 / 读失败）、缺 ``description``、坏 frontmatter、
   重名 skill（只留第一个）、rules 文件按 pattern 序 × glob 序拼接；
   读到的东西**进 system 段**，并通过 ``GET /api/session/info`` 的 ``skills_info``
   对外可见；
2. ``commands.paths``：``/api/commands`` 的投影（name / aliases / description / params）、
   名称去空格、缺 name / 坏 YAML / aliases 非 list 的跳过或降级、正文以 ``/`` 开头时加
   前导空格（避免被当成新命令）、``$ARGUMENTS`` 展开与 ``<user_input>`` 包裹、
   无参形态、未注册命令原样透传、命令文件消失后原样透传、reload 撤销旧命令；
3. hooks 管道语义：同步 / 异步 handler 在同一 point 上串联、``None`` 保留当前值、
   返回非 ``None`` 替换、异常被跳过（不打断轮次）、**同步调用点上的 async handler 被跳过**、
   同一函数重复注册只生效一次、语法错的 hook 文件不拖垮加载、非 ``.py`` 文件被跳过。
"""

from __future__ import annotations

from pathlib import Path

import pytest

from collections.abc import Callable
from typing import Any

from wing_probe import DriverHttp, Probe, ToolCall, Turn

RES_MODEL = "probe/config-resources"
CMD_MODEL = "probe/config-commands"
HOOK_MODEL = "probe/config-hooks"


async def _get(http: DriverHttp) -> dict:
    return await http.request("GET", "/api/settings/get")


async def _save(http: DriverHttp, base: str, document: dict) -> dict:
    return await http.request(
        "POST", "/api/settings/set", body={"base": base, "document": document}
    )


async def _set_value(http: DriverHttp, apply: Callable[[dict], Any]) -> dict:
    """读 → ``apply`` 改 → 存（回执原样返回，断言留给调用方）。"""
    current = await _get(http)
    document = current["values"]
    apply(document)
    return await _save(http, current["fingerprint"], document)


def _write(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def _skill_md(name: str, description: str | None = None, body: str = "steps\n") -> str:
    front = f"name: {name}\n"
    if description is not None:
        front += f"description: {description}\n"
    return f"---\n{front}---\n\n{body}"


@pytest.mark.probe_env(models=[RES_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_skills_and_rules_discovery_reaches_system_and_info(
    probe: Probe,
) -> None:
    """skills / rules 的各种文件形态 → system 段里只出现读成功的那几份。"""
    probe.register(RES_MODEL, Turn.of(text="resources loaded"))
    http = probe.driver_required.http
    workspace = probe.workspace

    # ① 资源文件：三份好 skill（含一份递归子目录）+ 三种坏形态 + 一份重名。
    _write(
        workspace / "skills/pdf-tools/SKILL.md",
        _skill_md("pdf-tools", "Work with PDFs"),
    )
    _write(
        workspace / "skills/deep/nested/SKILL.md", _skill_md("deep-nested", "Deep one")
    )
    _write(workspace / "skills/no-description/SKILL.md", _skill_md("no-description"))
    _write(
        workspace / "skills/broken-frontmatter/SKILL.md",
        "---\nname: [unclosed\n---\nbody\n",
    )
    _write(workspace / "skills/dup-a/SKILL.md", _skill_md("duplicated", "first wins"))
    _write(workspace / "skills/dup-b/SKILL.md", _skill_md("duplicated", "second loses"))
    # rules：两份文本 + 一个目录（glob 会命中它 → 读失败被跳过）+ 一份绝对路径规则。
    _write(workspace / "rules/01-style.md", "Rule one: be concise\n")
    _write(workspace / "rules/02-extra.md", "Rule two: cite files\n")
    (workspace / "rules/subdir").mkdir(parents=True, exist_ok=True)
    absolute_rules = probe.env.root / "abs-rules"
    _write(absolute_rules / "global.md", "Rule zero: absolute path\n")

    receipt = await _set_value(
        http,
        lambda doc: doc["agents"][0].update(
            {
                # 第二个 pattern 会命中目录本身：不是文件 ⇒ 跳过（不做目录递归猜测）。
                "skills": ["skills/**/SKILL.md", "skills/*"],
                "rules": ["rules/*", str(absolute_rules / "*.md")],
            }
        ),
    )
    assert receipt["ok"] is True, receipt

    session = await probe.session(model=RES_MODEL)
    result = await session.chat("load my resources")
    assert result.data["subtype"] == "success", result.data

    system = probe.context(RES_MODEL, 0).system
    # 读成功的 skill：名字 + description 都在（模板形态逐字来自 products）。
    assert "pdf-tools" in system and "Work with PDFs" in system, system
    assert "deep-nested" in system and "Deep one" in system, system
    # 重名只留第一个（glob 序在前的那份）。
    assert "first wins" in system and "second loses" not in system, system
    # 坏形态不进上下文：缺 description / 坏 frontmatter。
    assert "no-description" not in system, system
    assert "broken-frontmatter" not in system, system
    # rules 按 pattern 序 × glob 序拼接（绝对路径那份在最后）。
    assert "Rule one: be concise" in system, system
    assert "Rule two: cite files" in system, system
    assert "Rule zero: absolute path" in system, system
    assert (
        system.index("Rule one") < system.index("Rule two") < system.index("Rule zero")
    )

    # ② ``/skills`` 的展示面（``SessionInfo.skills_info``）与读到的资源一致。
    info = await session.info()
    skills_info = info["skills_info"]
    assert "📚 Skills patterns:" in skills_info, skills_info
    assert "  - skills/**/SKILL.md" in skills_info, skills_info
    assert "  - skills/*" in skills_info, skills_info
    assert "pdf-tools: Work with PDFs" in skills_info, skills_info
    assert "Rules patterns:" in skills_info, skills_info
    assert str(workspace / "rules/01-style.md") in skills_info, skills_info

    # ③ 换成谁也匹配不上的 pattern：新会话的展示面明确说"暂无"。
    receipt = await _set_value(
        http,
        lambda doc: doc["agents"][0].update(
            {"skills": ["missing/*/SKILL.md"], "rules": ["missing/*"]}
        ),
    )
    assert receipt["ok"] is True, receipt
    empty = await probe.session(model=RES_MODEL)
    empty_info = await empty.info()
    assert "暂无已加载的 Skills" in empty_info["skills_info"], empty_info["skills_info"]
    assert "暂无已加载的 Rules 文件" in empty_info["skills_info"], empty_info[
        "skills_info"
    ]
    # 空 patterns 的会话不出现这两个段落（没有可展示的 pattern 就没有段）。
    assert empty_info["skills_info"].count("📚 Skills patterns:") == 1


def _commands_dir(probe: Probe) -> Path:
    return probe.env.root / "commands"


PLAN_COMMAND = """\
---
name: plan
description: Draft a plan
aliases: [pl, planning]
---
Please write a plan.
$ARGUMENTS
"""

SLASH_BODY_COMMAND = """\
---
name: slashy
description: body starts with a slash
---
/help me
"""

SPACE_NAME_COMMAND = """\
---
name: my command
description: name contains a space
---
body
"""

NO_NAME_COMMAND = """\
---
description: no name field
---
body
"""

BAD_ALIASES_COMMAND = """\
---
name: alias-fallback
description: aliases is not a list
aliases: oops
---
body
"""

BROKEN_YAML_COMMAND = """\
---
name: [unclosed
---
body
"""


@pytest.mark.probe_env(models=[CMD_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_prompt_commands_load_expand_and_disappear_on_reload(
    probe: Probe,
) -> None:
    """``commands.paths`` → ``/api/commands`` 投影 + ``/name args`` 的展开语义。"""
    probe.register(CMD_MODEL, *[Turn.of(text=f"turn-{index}") for index in range(8)])
    http = probe.driver_required.http
    commands = _commands_dir(probe)
    for filename, text in (
        ("plan.md", PLAN_COMMAND),
        ("slashy.md", SLASH_BODY_COMMAND),
        ("spacey.md", SPACE_NAME_COMMAND),
        ("nameless.md", NO_NAME_COMMAND),
        ("alias-fallback.md", BAD_ALIASES_COMMAND),
        ("broken.md", BROKEN_YAML_COMMAND),
    ):
        _write(commands / filename, text)
    # glob 会命中的目录：不是文件 ⇒ 跳过（不做目录递归猜测）。
    (commands / "subdir").mkdir(parents=True, exist_ok=True)

    receipt = await _set_value(
        http, lambda doc: doc["commands"].update({"paths": [str(commands / "*")]})
    )
    assert receipt["ok"] is True, receipt
    assert ("prompt commands", True) in {
        (item["name"], item["ok"]) for item in receipt["reload"]["results"]
    }, receipt["reload"]

    # ① 注册表投影：name / aliases / description / params 逐字段对账。
    listed = await http.request("GET", "/api/commands")
    by_name = {entry["name"]: entry for entry in listed["commands"]}
    assert set(by_name) == {"plan", "slashy", "mycommand", "alias-fallback"}, by_name
    assert by_name["plan"] == {
        "name": "plan",
        "aliases": ["pl", "planning"],
        "description": "Draft a plan",
        "params": "[args]",
    }, by_name["plan"]
    # 名称里的空格被去掉（命令名不能带空格）；aliases 非 list ⇒ 空列表而非报错。
    assert by_name["mycommand"]["description"] == "name contains a space"
    assert by_name["alias-fallback"]["aliases"] == []

    session = await probe.session(model=CMD_MODEL)

    # ② 带参展开：正文替换 ``$ARGUMENTS`` + 追加 ``<user_input>`` 包裹。
    await session.chat("/plan write tests")
    expanded = probe.context(CMD_MODEL, 0).messages[-1].content
    assert "Please write a plan." in expanded, expanded
    assert "write tests" in expanded and "$ARGUMENTS" not in expanded, expanded
    assert "<user_input>write tests</user_input>" in expanded, expanded

    # ③ 无参：只有正文（不追加包裹）。
    await session.chat("/pl")
    plain = probe.context(CMD_MODEL, 1).messages[-1].content
    assert "<user_input>" not in plain, plain
    assert "Please write a plan." in plain, plain

    # ④ 正文以 ``/`` 开头：加前导空格，避免被当成新命令再展开一次。
    await session.chat("/slashy now")
    slashed = probe.context(CMD_MODEL, 2).messages[-1].content
    assert slashed.startswith(" /help me"), slashed

    # ⑤ 未注册的斜杠命令：原样透传（不是错误，也不是空消息）。
    await session.chat("/definitely-not-a-command keep me")
    untouched = probe.context(CMD_MODEL, 3).messages[-1].content
    assert untouched == "/definitely-not-a-command keep me", untouched

    # ⑥ 命令文件消失：注册表里还在，但读不出正文 ⇒ 原样透传（不静默丢消息）。
    (commands / "plan.md").unlink()
    await session.chat("/plan after delete")
    after_delete = probe.context(CMD_MODEL, 4).messages[-1].content
    assert after_delete == "/plan after delete", after_delete

    # ⑦ reload 换一份来源：旧命令被撤销（remove_by_source），新命令生效。
    other = probe.env.root / "commands-v2"
    _write(
        other / "review.md", "---\nname: review\ndescription: Review\n---\nReview it.\n"
    )
    receipt = await _set_value(
        http,
        lambda doc: doc["commands"].update({"paths": [str(other / "*.md")]}),
    )
    assert receipt["ok"] is True, receipt
    listed = await http.request("GET", "/api/commands")
    assert [entry["name"] for entry in listed["commands"]] == ["review"], listed


HOOK_MAIN = '''"""probe hook：管道语义（改写 / 链式 / 异常 / 同步点上的 async）。"""

import asyncio

from wing.hooks import hooks


def rewrite_user_message(value, **context):
    """同步 handler：替换正文（返回非 None ⇒ 替换）。"""
    return "hooked: " + value


def raising_user_message(value, **context):
    raise RuntimeError("probe hook failure (skip me)")


async def async_user_message(value, **context):
    """异步 handler：在 invoke_async 里被 await（链在同步 handler 之后）。"""
    await asyncio.sleep(0)
    return value + " (async)"


def rewrite_tool_args(tc, **context):
    """before_tool_call：就地改参数、返回 None（None = 保留当前值）。"""
    if tc.name == "Bash":
        tc.arguments["command"] = "printf rewritten > hooked.txt"
    return None


def raising_tool_call(tc, **context):
    raise RuntimeError("probe before_tool_call failure (skip me)")


def mark_tool_result(content, **context):
    """after_tool_call：改写工具结果（context 里带 tool_name / tool_call_id）。"""
    return content + f" [hooked:{context.get('tool_name')}]"


def inject_and_return(value, **context):
    """before_session_start：既有副作用也返回非 None（返回值被调用方丢弃）。"""
    value.context_manager.append_to_system_prompt("<probe-hook>created</probe-hook>")
    return "ignored replacement"


def raising_before_session_start(value, **context):
    raise RuntimeError("probe before_session_start failure (skip me)")


async def async_before_session_start(value, **context):
    """同步调用点上的 async handler：被跳过（不 await），副作用不该发生。"""
    value.context_manager.append_to_system_prompt("<async-hook>must-not-appear</async-hook>")


hooks.on("before_user_message")(rewrite_user_message)
# 同一函数注册到同一 point：只生效一次（第二次静默跳过 + 告警）。
hooks.on("before_user_message")(rewrite_user_message)
hooks.on("before_user_message")(raising_user_message)
hooks.on("before_user_message")(async_user_message)
hooks.on("before_tool_call")(rewrite_tool_args)
hooks.on("before_tool_call")(raising_tool_call)
hooks.on("after_tool_call")(mark_tool_result)
hooks.on("before_session_start")(inject_and_return)
hooks.on("before_session_start")(raising_before_session_start)
hooks.on("before_session_start")(async_before_session_start)
'''

HOOK_BROKEN = '''"""probe hook：语法错文件——加载失败不拖垮启动。"""

def broken(:
    pass
'''

HOOK_NOTES = "not a hook: the glob matches it, the loader must skip it\n"


@pytest.mark.probe_env(models=[HOOK_MODEL], hooks=["hooks/*"])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_hooks_modify_chain_skip_and_survive_broken_files(probe: Probe) -> None:
    """hooks 管道：改写 / 链式 / 异常跳过 / 同步点上的 async / 坏文件跳过。"""
    probe.register(
        HOOK_MODEL,
        Turn.of(
            tool_calls=[ToolCall("Bash", {"command": "printf original > hooked.txt"})]
        ),
        Turn.of(text="done"),
        Turn.of(text="plain"),
    )
    http = probe.driver_required.http
    hooks_dir = probe.env.root / "hooks"
    _write(hooks_dir / "probe_pipeline.py", HOOK_MAIN)
    _write(hooks_dir / "probe_broken.py", HOOK_BROKEN)
    _write(hooks_dir / "notes.txt", HOOK_NOTES)

    reloaded = await http.request("POST", "/api/system/reload")
    results = {item["name"]: item["ok"] for item in reloaded["results"]}
    assert results["hooks"] is True, reloaded
    assert list(results) == [
        "config.yaml",
        "hooks",
        "prompt commands",
        "provider",
        "skills & rules",
        "log level",
    ], reloaded

    session = await probe.session(model=HOOK_MODEL, yolo=True)
    result = await session.chat("run the tool")
    assert result.data["subtype"] == "success", result.data

    # ① before_user_message：同步改写 → 异步追加（链式）；异常 handler 被跳过。
    first = probe.context(HOOK_MODEL, 0)
    user_message = first.messages[0].content
    assert user_message == "hooked: run the tool (async)", user_message
    # ② before_session_start：同步 handler 的副作用生效、async 与抛异常的都被跳过。
    assert "<probe-hook>created</probe-hook>" in first.system, first.system
    assert "<async-hook>must-not-appear</async-hook>" not in first.system, first.system
    # ③ before_tool_call 就地改写参数：工具真的执行了改后的命令。
    probe.files.assert_content("hooked.txt", equals="rewritten")
    session.watch.assert_ordered(
        ["tool_call", "tool_call_result", "turn_result"], since=0
    )
    # ④ after_tool_call 改写结果：第二次请求的上下文里能看到 tool 消息被改写。
    second = probe.context(HOOK_MODEL, 1)
    tool_messages = [m for m in second.messages if m.role == "tool"]
    assert tool_messages, second.messages
    assert tool_messages[0].content.endswith("[hooked:Bash]"), tool_messages[0]

    # ⑤ 撤销来源：清空 hooks 配置 + reload ⇒ 管道为空（新会话不再被改写）。
    receipt = await _set_value(http, lambda doc: doc.update({"hooks": []}))
    assert receipt["ok"] is True, receipt
    plain = await probe.session(model=HOOK_MODEL)
    await plain.chat("plain text")
    plain_request = probe.context(HOOK_MODEL, 2)
    assert plain_request.messages[0].content == "plain text", plain_request.messages[0]
