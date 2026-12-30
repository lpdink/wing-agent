"""恢复链上的「记录 → 运行态」：记录失效时的降级与切换模板后的会话级保留。

- 显式工具记录只恢复仍能解析的权限，全失效或名称冲突时禁用工具；
- 记录的**模型**三元组解析不出 provider 时：恢复回落到模板默认，但**记录保留**
  （配置修好后还能恢复）；冷列表（未加载）走同一条判定链给出同样的答案；
- **追加系统提示词是会话级内容**：切换模板（重建 agent）之后仍在请求前缀里；
- resume 的覆盖只应用 ``model_id`` / ``effort`` / ``tools`` 子集：创建期字段
  （system_prompt / append_system_prompt / yolo / max_turns）被忽略——可观测的两面是
  **请求前缀不变**与**开关不变**（``max_turns`` 不在任何响应面上，只能由忽略日志侧证）。
"""

from __future__ import annotations

import json

import pytest
import yaml

from _session_helpers import evict

from wing_probe import Driver, DriverHttpError, Probe, ToolCall, ToolHost, Turn

MODEL = "probe/resume-records"
#: 模板默认模型（种子会话没有模型记录 → 恢复后落在它上面）。
DEFAULT_MODEL = "probe/default"
APPEND_MARKER = "SESSION-APPEND-MARKER"
SWITCHED_MODEL = "probe/resume-records-switched"

pytestmark = [
    pytest.mark.asyncio,
    pytest.mark.probe_env(models=[MODEL, SWITCHED_MODEL]),
]

SEEDED_MODEL = "seeded-unrecordable-model"


def _seed(
    probe: Probe,
    session_id: str,
    *,
    metadata_extra: dict | None = None,
    user_text: str = "hello",
) -> None:
    directory = probe.env.session_dir(session_id)
    directory.mkdir(parents=True, exist_ok=True)
    metadata = {"session_name": session_id, "tags": ["seeded"]}
    metadata.update(metadata_extra or {})
    (directory / "metadata.json").write_text(json.dumps(metadata), encoding="utf-8")
    (directory / "history.jsonl").write_text(
        json.dumps({"role": "user", "content": user_text, "uuid": "u1"}) + "\n",
        encoding="utf-8",
    )


@pytest.mark.parametrize("lookup_id", ["Cold-Lookup", "cold-lookup"])
async def test_cold_resume_preserves_on_disk_session_identity(
    probe: Probe, lookup_id: str
) -> None:
    _seed(probe, "other", user_text="an unrelated session")
    canonical_id = "Cold-Lookup"
    expected_text = "canonical history"
    _seed(probe, canonical_id, user_text=expected_text)
    if not probe.env.session_dir(lookup_id).is_dir():
        canonical_id = lookup_id
        expected_text = "separate history on a case-sensitive filesystem"
        _seed(probe, canonical_id, user_text=expected_text)

    driver = probe.driver_required
    resumed = await driver.http.resume_session(lookup_id)
    assert resumed["session_id"] == canonical_id, resumed
    handle = await driver.attach(canonical_id)
    sync = await handle.watch.expect("sync_session", within=10)
    assert [message["content"] for message in sync.data["messages"]] == [expected_text]


@pytest.mark.parametrize(
    ("recorded", "expected", "collision"),
    [
        (["archive.lookup"], [], False),
        (["Read", "archive.lookup"], ["Read"], False),
        ([], [], False),
        (["Read", "archive.lookup"], ["Read"], True),
    ],
    ids=["missing", "partial", "empty", "collision"],
)
async def test_recorded_tools_that_no_longer_resolve_are_skipped(
    probe: Probe, recorded: list[str], expected: list[str], collision: bool
) -> None:
    """真实会话重启后不扩大权限。用户可以重新授权，下一次冷恢复仍生效。"""

    def host_with_name(name: str) -> ToolHost:
        host = ToolHost("archive", probe.env.gateway_url)
        host.add_tool("lookup", lambda: "record", llm_name=name)
        return host

    original = host_with_name("Lookup")
    try:
        await original.start()
        session = await probe.session(model=MODEL, tools=recorded, yolo=True)
        sid = session.session_id
        metadata = session.session_dir / "metadata.json"
        assert json.loads(metadata.read_bytes())["tools"] == recorded
    finally:
        await original.close()
    await probe.restart_gateway()

    replacement = host_with_name("Read") if collision else None
    try:
        if replacement:
            await replacement.start()
        restored = await probe.resume(sid)
        sync = await restored.watch.expect("sync_session")
        assert sync.data["agent"]["tools"] == expected
        restored.watch.assert_never("notice")
        assert (await restored.info())["yolo"] is True
        assert (await restored.get())["agent"]["tools"] == expected
        with pytest.raises(DriverHttpError) as rejected:
            await restored.set_tools(["Write", "MissingTool"])
        assert rejected.value.status == 400

        write = ToolCall("Write", {"path": "output", "content": "authorized"})
        probe.register(
            MODEL,
            Turn.of(
                tool_calls=[write, ToolCall("Bash", {"command": "touch forbidden"})]
            ),
            Turn.of(text="denied"),
            Turn.of(tool_calls=[write]),
            Turn.of(text="allowed"),
        )
        assert (await restored.chat("try both tools")).data["result"] == "denied"
        declared = sorted(
            "Lookup" if ref == "archive.lookup" else ref for ref in recorded
        )
        assert probe.context(MODEL, 0).tool_names == declared
        results = restored.watch.events("tool_call_result")
        assert {e.data["tool_name"] for e in results} == {"Bash", "Write"}
        for event in results:
            assert event.data["tool_success"] is False
            assert "unknown tool" in event.data["tool_result"]
        restored.watch.assert_never(["ask", "notice"])
        probe.files.assert_missing("output")
        probe.files.assert_missing("forbidden")
        assert json.loads(metadata.read_bytes())["tools"] == recorded
        await restored.set_tools(["Write"])
        assert (await restored.get())["agent"]["tools"] == ["Write"]
    finally:
        if replacement:
            await replacement.close()

    await probe.restart_gateway()
    rebound = await probe.resume(sid)
    assert (await rebound.chat("write now")).data["result"] == "allowed"
    assert probe.context(MODEL, 2).tool_names == declared
    assert "Added: Write" in str(probe.context(MODEL, 2).texts("user"))
    assert json.loads(metadata.read_bytes())["tools"] == ["Write"]
    probe.files.assert_content("output", equals="authorized")
    rebound.watch.assert_never("notice")
    rebound.history.assert_tool_pairing()


@pytest.mark.timeout(120)
async def test_unrecordable_model_falls_back_but_keeps_the_record(probe: Probe) -> None:
    """记录的 provider 已不在配置里：恢复回落模板默认，记录原样保留；列表同一答案。"""
    probe.register(DEFAULT_MODEL, Turn.of(text="reply"))
    _seed(
        probe,
        SEEDED_MODEL,
        metadata_extra={
            "model_id": "model-id-that-is-gone",
            "model_name": "ghost-model",
            "provider_name": "ghost-provider",
        },
    )
    http = probe.driver_required.http

    # 冷列表（未加载）先看一眼：与恢复后必须同答案（同一判定链）。
    listing = await http.list_sessions()
    row = next(entry for entry in listing["sessions"] if entry["id"] == SEEDED_MODEL)
    assert row["model_name"] == DEFAULT_MODEL, row
    assert row["model_id"] == DEFAULT_MODEL, row

    resumed = await probe.driver_required.resume(SEEDED_MODEL)
    info = await http.get_session_info(SEEDED_MODEL)
    assert info["model"] == DEFAULT_MODEL, info
    assert info["model_id"] == DEFAULT_MODEL, info
    # 记录不丢：配置修好后还能按它恢复（未被"修好"覆盖成模板默认）。
    metadata = json.loads(
        (probe.env.session_dir(SEEDED_MODEL) / "metadata.json").read_text(
            encoding="utf-8"
        )
    )
    assert metadata["model_name"] == "ghost-model", metadata
    assert metadata["provider_name"] == "ghost-provider", metadata
    assert (await resumed.chat("still works")).data["result"] == "reply"


@pytest.mark.timeout(120)
async def test_append_system_prompt_survives_a_template_switch(probe: Probe) -> None:
    """追加系统提示词是会话级内容：切换模板（重建 agent）之后仍在前缀里。"""
    probe.register(MODEL, Turn.of(text="before"))
    # 切换到的模板用它自己的默认模型（同一 provider 的另一条剧本）。
    probe.register(DEFAULT_MODEL, Turn.of(text="after"))
    session = await probe.session(model=MODEL, append_system_prompt=APPEND_MARKER)
    await session.chat("before")
    before = probe.request(MODEL, index=0).context().system
    assert before is not None
    assert APPEND_MARKER in before

    # 声明第二个模板（同一模型、不同系统提示词），热重载后切过去。
    config_path = probe.env.config_path
    document = yaml.safe_load(config_path.read_text(encoding="utf-8"))
    alternative = dict(document["agents"][0])
    alternative.update({"name": "alt", "default": False, "system_prompt": "ALT PROMPT"})
    document["agents"].append(alternative)
    config_path.write_text(yaml.safe_dump(document, sort_keys=False), encoding="utf-8")
    reloaded = await probe.driver_required.http.reload()
    assert reloaded["ok"] is True, reloaded
    switched = await probe.driver_required.http.request(
        "POST",
        "/api/session/update",
        body={"session_id": session.session_id, "agent": "alt"},
    )
    assert switched["ok"] is True, switched

    assert (await session.chat("after")).data["result"] == "after"
    system = probe.request(DEFAULT_MODEL, index=0).context().system
    assert system is not None
    assert "ALT PROMPT" in system, system
    # 会话级追加文本跨模板切换保留（否则前缀身份被切碎）。
    assert APPEND_MARKER in system, system


@pytest.mark.timeout(120)
async def test_evicted_resume_override_ignores_create_time_fields(probe: Probe) -> None:
    """**逐出后**的 resume 同样只应用 model_id / effort / tools：前缀与开关都不变。"""
    probe.register(MODEL, Turn.of(text="first"), Turn.of(text="second"))
    session = await probe.session(model=MODEL)
    await session.chat("first")
    original_system = probe.request(MODEL, index=0).context().system
    driver = probe.driver_required
    await evict(probe, session.session_id)

    resumed = await driver.http.request(
        "POST",
        "/api/session/resume",
        body={
            "session_id": session.session_id,
            "agent": {
                "system_prompt": "REPLACED PROMPT",
                "append_system_prompt": "REPLACED APPEND",
                "max_turns": 1,
                "yolo": True,
            },
        },
    )
    assert resumed["session_id"] == session.session_id, resumed
    await driver.http.subscribe(session.session_id, driver.client_id)
    assert (await session.chat("second")).data["result"] == "second"

    context = probe.request(MODEL, index=1).context()
    assert context.system == original_system, context.system
    info = await driver.http.get_session_info(session.session_id)
    assert info["yolo"] is False, info


@pytest.mark.timeout(120)
async def test_sync_replay_carries_persisted_reasoning(probe: Probe) -> None:
    """中途加入的订阅者拿到完整重放：带思维块的 assistant 记录包含 reasoning。"""
    probe.register(MODEL, Turn.of(text="answer", thinking="thinking it through"))
    session = await probe.session(model=MODEL, agent={"thinking": True})
    await session.chat("explain")

    second = await Driver.connect(probe.env)
    try:
        replayed = await second.attach(session.session_id)
        sync = await replayed.watch.expect("sync_session", within=10)
        messages = sync.data["messages"]
        assistant = next(m for m in messages if m["role"] == "assistant")
        assert assistant["content"] == "answer", assistant
        assert assistant["reasoning_content"] == "thinking it through", assistant
        # 落盘口径同一份（思维块在 content_blocks 里，投影时才派生 reasoning）。
        assert session.history.messages()[-1]["content_blocks"][0]["type"] == "thinking"
    finally:
        await second.close()


async def test_ref_only_collision_rejects_calls_until_repaired(probe: Probe) -> None:
    sid = "ref-only-collision"
    refs = ["Read", "desk.lookup", "Write"]
    _seed(
        probe,
        sid,
        metadata_extra={
            "model_id": MODEL,
            "workspace": str(probe.workspace),
            "tools": refs,
        },
    )
    host = ToolHost("desk", probe.env.gateway_url)
    host.add_tool("lookup", lambda: "unexpected", llm_name="Read")
    await host.start()
    try:
        session = await probe.resume(sid)
        info = await session.info()
        assert info["tools"] == [] and info["tool_refs"] == refs
        write = ToolCall(
            "Write", {"path": "repair-proof", "content": "authorized"}, id="blocked"
        )
        probe.register(
            MODEL,
            Turn.of(
                tool_calls=[ToolCall("Read", {"path": "note"}, id="conflict"), write]
            ),
            Turn.of(text="denied"),
            Turn.of(
                tool_calls=[
                    ToolCall(
                        "Write",
                        {"path": "repair-proof", "content": "authorized"},
                        id="allowed",
                    )
                ]
            ),
            Turn.of(text="done"),
        )
        second = await Driver.connect(probe.env)
        try:
            observer = await second.attach(sid)
            assert (await session.chat("check")).data["result"] == "denied"
            await observer.watch.expect("turn_result", within=5)
            assert [len(s.watch.events("notice")) for s in (session, observer)] == [
                0,
                0,
            ]
        finally:
            await second.close()
        assert not host.calls_named("lookup")
        assert probe.context(MODEL, 0).tool_names == []
        assert probe.context(MODEL, 1).texts("user") == ["hello", "check"]
        results = session.watch.events(type="tool_call_result")
        assert {e.data["tool_call_id"] for e in results} == {"conflict", "blocked"}
        for event in results:
            assert not event.data["tool_success"]
            assert "Read and desk.lookup" in event.data["tool_result"]
        probe.files.assert_missing("repair-proof")
        with pytest.raises(DriverHttpError, match="Read and desk.lookup") as rejected:
            await session.set_tools(refs)
        assert rejected.value.status == 400
        unchanged = await session.info()
        assert unchanged["tools"] == [] and unchanged["tool_refs"] == refs
        await probe.driver_required.http.update_session(
            sid, tools_remove=["desk.lookup"]
        )
        await evict(probe, sid)
        await probe.driver_required.http.subscribe(sid, probe.driver_required.client_id)
        assert (await session.info())["tools"] == ["Read", "Write"]
        await session.chat("try again")
        session.watch.assert_never("notice")
        probe.files.assert_content("repair-proof", equals="authorized")
        assert probe.context(MODEL, 2).tool_names == []
        assert (
            sum("Added: Read" in m for m in probe.context(MODEL, 2).texts("user")) == 1
        )
        session.history.assert_tool_pairing()
    finally:
        await host.close()
