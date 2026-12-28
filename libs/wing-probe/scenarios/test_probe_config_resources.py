"""Prompt-command discovery against a live gateway."""

from __future__ import annotations

from pathlib import Path

import pytest

from collections.abc import Callable
from typing import Any

from wing_probe import DriverHttp, Probe, Turn

CMD_MODEL = "probe/config-commands"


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


@pytest.mark.probe_env(models=[CMD_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_prompt_command_conflicts_match_directory_and_model_input(
    probe: Probe,
) -> None:
    commands = _commands_dir(probe)
    paths = []
    for name, description, aliases in (
        ("review", "STALE", "old"),
        ("review", "READ", "rv, check, shared"),
        ("ship", "SEND", "review, shared, go"),
        ("check", "TEST", "ck"),
    ):
        path = commands / f"{description}.md"
        _write(
            path,
            f"---\nname: {name}\ndescription: {description}\naliases: [{aliases}]\n---\n{description}\n",
        )
        paths.append(str(path))

    http = probe.driver_required.http
    receipt = await _set_value(http, lambda doc: doc["commands"].update(paths=paths))
    assert receipt["ok"] is True, receipt
    assert ("prompt commands", True) in {
        (item["name"], item["ok"]) for item in receipt["reload"]["results"]
    }, receipt["reload"]

    listed = await http.request("GET", "/api/commands")
    assert sorted(
        (entry["name"], entry["description"], entry["aliases"])
        for entry in listed["commands"]
    ) == [
        ("check", "TEST", ["ck"]),
        ("review", "READ", ["rv"]),
        ("ship", "SEND", ["shared", "go"]),
    ]

    expected = {
        "/review": "READ",
        "/rv": "READ",
        "/ship": "SEND",
        "/shared": "SEND",
        "/go": "SEND",
        "/check": "TEST",
        "/ck": "TEST",
        "/old": "/old",
    }
    probe.register(CMD_MODEL, *(Turn.of(text=f"handled {key}") for key in expected))
    session = await probe.session(model=CMD_MODEL)
    for index, (key, body) in enumerate(expected.items()):
        await session.chat(key)
        assert probe.context(CMD_MODEL, index).messages[-1].content == body, key
