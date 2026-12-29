"""工具注册表、配置和会话覆盖。

配置中的未知名称仍可从设置读取，运行时仅声明已注册的工具。
显式覆盖若指定未知名称，创建会话返回 400。
"""

from __future__ import annotations

import json

import pytest

from wing_probe import DriverHttpError, Probe, ToolCall, Turn
from wing_probe.env import DEFAULT_AGENT_TOOLS

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
TOLERANT_MODEL = "probe/registry-retired-names"
STRICT_MODEL = "probe/registry-unknown-override"

#: 配置里的"不可解析名字"：两个已退役的真实工具名（`Explorer` / `BetterEdit`）
#: + 一个从来不存在的名字。
RETIRED_NAMES = ("Explorer", "BetterEdit", "GhostTool")
CONFIG_TOOLS = (*DEFAULT_AGENT_TOOLS, *RETIRED_NAMES)

#: 工具真的跑过（"其余工具照常生效"）的 workspace 证据。
WRITTEN_FILE = "registry-surface.txt"


async def _registry_names(probe: Probe) -> set[str]:
    """`GET /api/tools` 的 LLM 可见名集合（注册表的实时真相）。"""
    payload = await probe.driver_required.http.list_tools()
    return {str(tool["llm_name"]) for tool in payload["tools"]}


@pytest.mark.probe_env(models=[TOLERANT_MODEL], tools=list(CONFIG_TOOLS))
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_config_retired_tool_names_are_tolerated(probe: Probe) -> None:
    """配置路径：不可解析的工具名静默忽略，其余工具照常生效（红线）。

    WHEN `agents[0].tools` 里混进 `Explorer` / `BetterEdit` / `GhostTool`
    THEN 建会话不 4xx/5xx、跑一轮正常收尾（`write` 真的写了文件）；请求体声明集
    **恰好等于**"配置名 ∩ 注册表名"（由 `GET /api/tools` 实时决定，两个方向都断言：
    可解析的一个不少、不可解析的一个不多）。
    """
    registry = await _registry_names(probe)
    assert registry == {
        "AskUserQuestion",
        "Bash",
        "Edit",
        "Glob",
        "Grep",
        "Read",
        "ReadImage",
        "Write",
        "MemoryQuery",
        "MemoryWrite",
    }
    original = probe.env.config_path.read_bytes()
    expected = sorted(name for name in CONFIG_TOOLS if name in registry)

    probe.register(
        TOLERANT_MODEL,
        Turn.of(
            tool_calls=[
                ToolCall("Write", {"path": WRITTEN_FILE, "content": "tolerated"})
            ]
        ),
        Turn.of(text="done"),
    )
    session = await probe.session(model=TOLERANT_MODEL)

    result = await session.chat("write the file")
    assert result.data["subtype"] == "success", result.data
    session.watch.assert_never("error")

    declared = probe.context(TOLERANT_MODEL, 0).tool_names
    assert declared == expected, (
        f"声明集必须与注册表实时对账（配置名 ∩ /api/tools）\n"
        f"config: {list(CONFIG_TOOLS)}\nregistry: {sorted(registry)}"
    )
    settings = await probe.driver_required.http.request("GET", "/api/settings/get")
    assert settings["values"]["agents"][0]["tools"] == list(CONFIG_TOOLS)
    assert probe.env.config_path.read_bytes() == original
    probe.files.assert_content(WRITTEN_FILE, equals="tolerated")

    # 会话自身可用（不可解析名没有把它留在"半初始化"状态）。
    info = await session.info()
    assert info["status"] == "idle", info
    probe.history(session).assert_tool_pairing()


@pytest.mark.probe_env(models=[STRICT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_explicit_override_with_unknown_name_is_rejected(probe: Probe) -> None:
    """对照：显式覆盖（`AgentOverride.tools`）是严格路径——400 且不留半成品会话。

    与配置路径的宽容相反：调用方点名要一个不存在的工具是**调用方的错误**，
    必须显式失败（静默吞掉会让前端/编排器拿到一个"少了一个工具"的会话却不自知）。
    """
    with pytest.raises(DriverHttpError) as failure:
        await probe.session(model=STRICT_MODEL, tools=["GhostTool"])

    assert failure.value.status == 400, failure.value.call.render()
    detail = json.dumps(failure.value.call.response, ensure_ascii=False)
    assert "cannot resolve tool reference" in detail, detail

    sessions = await probe.driver_required.http.list_sessions()
    assert sessions == {"sessions": []}, sessions


MEMORY_MODEL = "probe/registry-memory-opt-in"


@pytest.mark.probe_env(models=[MEMORY_MODEL])
@pytest.mark.asyncio
async def test_memory_tools_require_opt_in_and_report_invalid_input(
    probe: Probe,
) -> None:
    names = await _registry_names(probe)
    assert {name for name in names if name.startswith("Memory")} == {
        "MemoryWrite",
        "MemoryQuery",
    }
    probe.register(
        MEMORY_MODEL,
        Turn.of(tool_calls=[ToolCall("MemoryQuery", {"text": "archive"}, id="denied")]),
        Turn.of(text="handled"),
        Turn.of(
            tool_calls=[
                ToolCall("MemoryQuery", {"text": "archive", "id": None}, id="invalid"),
                ToolCall(
                    "Bash",
                    {
                        "command": 'printf \'%s\\n\' "$WING_SESSION_ID" "$WING_MODEL_NAME" "$WING_WORKSPACE" "$(pwd -P)" > origin.env',
                    },
                    id="origin",
                ),
            ]
        ),
        Turn.of(text="handled in opted-in session"),
    )
    default = await probe.session(model=MEMORY_MODEL)
    result = await default.chat("check permissions")
    assert result.data["subtype"] == "success"
    assert not {"MemoryWrite", "MemoryQuery"} & set(
        probe.context(MEMORY_MODEL, 0).tool_names
    )
    (denied,) = default.watch.events(
        type="tool_call_result", where={"tool_call_id": "denied"}
    )
    assert denied.data["tool_success"] is False
    assert "unknown tool: MemoryQuery" in denied.data["tool_result"]

    workspace = probe.workspace / "attributed workspace"
    opted = await probe.session(
        model=MEMORY_MODEL,
        tools=["MemoryQuery", "Bash"],
        workspace=workspace,
        yolo=True,
    )
    result = await opted.chat("check query validation and Bash attribution")
    assert result.data["subtype"] == "success"
    assert set(probe.context(MEMORY_MODEL, 2).tool_names) == {"MemoryQuery", "Bash"}
    (invalid,) = opted.watch.events(
        type="tool_call_result", where={"tool_call_id": "invalid"}
    )
    assert invalid.data["tool_success"] is False
    assert (
        "Use MemoryQuery(id=123) without any other arguments."
        in invalid.data["tool_result"]
    )
    (origin,) = opted.watch.events(
        type="tool_call_result", where={"tool_call_id": "origin"}
    )
    assert origin.data["tool_success"] is True
    assert (workspace / "origin.env").read_text().splitlines() == [
        opted.session_id,
        MEMORY_MODEL,
        str(workspace.resolve()),
        str(workspace.resolve()),
    ]
