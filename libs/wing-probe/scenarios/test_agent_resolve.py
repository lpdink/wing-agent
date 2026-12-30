"""配置预览与真实会话 info 对账，并观测工作集和存储。"""

import pytest
import yaml
from _metrics_helpers import scrape_metrics

from wing_probe import DriverHttpError, Probe, ToolHost
from wing_probe.disk_snapshot import snapshot_probe_state

RESOLVE = "/api/agent/resolve"
DEFAULT_MODEL = "probe/default"
ALT_ID = "resolve-alt"
ALT_MODEL = "upstream-resolve-alt"
ALT_SPEC = {
    "id": ALT_ID,
    "name": ALT_MODEL,
    "display_name": "Preview Model",
    "context_window_tokens": 90_000,
    "keep_recent_tokens": 12_000,
}


@pytest.mark.probe_env(
    tools=["Read", "Bash"],
    provider_extra={
        "extra_body": {"enable_thinking": False},
        "reasoning_effort": "low",
    },
    extra_providers=[{"name": "alt", "models": [ALT_SPEC]}],
)
@pytest.mark.asyncio
async def test_resolve_uses_configuration_without_opening_a_provider(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    models = (await http.request("GET", "/api/models"))["providers"]
    primary, alt = models
    spec = primary["models"][0]
    assert primary["provider"] == "probe"
    assert alt["provider"] == "alt"
    assert spec["id"] == DEFAULT_MODEL
    assert spec["keep_recent_tokens"] == 50_000
    assert await http.request("GET", "/api/agents") == {
        "agents": ["default"],
        "default_agent": "default",
    }
    before = await scrape_metrics(http)
    assert not any(name == "wing_provider_inflight" for name, _ in before.samples)
    disk_before = snapshot_probe_state(probe.env.root)

    default = await http.request("POST", RESOLVE, body={})
    assert default == {
        "template_name": "default",
        "model": DEFAULT_MODEL,
        "model_id": DEFAULT_MODEL,
        "provider_name": "probe",
        "model_display_name": None,
        "api_url": probe.provider.base_url,
        "thinking": False,
        "reasoning_effort": "low",
        "yolo": False,
        "tools": ["Bash", "Read"],
        "context_window_tokens": spec["context_window_tokens"],
        "keep_recent_tokens": spec["keep_recent_tokens"],
        "system_prompt": probe.env.system_prompt,
        "skills_info": "暂无已加载的 Skills",
        "skills": [],
        "rules": [],
    }
    assert (
        await http.request(
            "POST",
            RESOLVE,
            body={"template": None, "agent": None, "thinking": None, "workspace": None},
        )
        == default
    )

    override = {
        "model_id": ALT_ID,
        "effort": "xhigh",
        "tools": ["Bash"],
        "system_prompt": "Replacement",
        "append_system_prompt": "  Additional direction  \n",
        "max_turns": 2,
        "yolo": True,
    }
    resolved = await http.request(
        "POST", RESOLVE, body={"agent": override, "thinking": False}
    )
    assert resolved == default | {
        "model": ALT_MODEL,
        "model_id": ALT_ID,
        "provider_name": "alt",
        "model_display_name": "Preview Model",
        "api_url": f"{probe.provider.url}/alt/v1",
        "thinking": False,
        "reasoning_effort": "xhigh",
        "yolo": True,
        "tools": ["Bash"],
        "context_window_tokens": ALT_SPEC["context_window_tokens"],
        "keep_recent_tokens": ALT_SPEC["keep_recent_tokens"],
        "system_prompt": "Replacement\n\nAdditional direction",
    }
    switched = await http.request("POST", RESOLVE, body={"agent": {"model_id": ALT_ID}})
    assert switched["thinking"] is True
    assert switched["reasoning_effort"] is None
    enabled = await http.request("POST", RESOLVE, body={"thinking": True})
    assert enabled == default | {"thinking": True}
    assert await http.request("POST", RESOLVE, body={}) == default

    for body, detail in (
        ({"template": "missing"}, "missing"),
        ({"agent": {"model_id": "unlisted"}}, "unknown model id 'unlisted'"),
        ({"agent": {"effort": "turbo"}}, "invalid effort 'turbo'"),
        ({"agent": {"effort": ""}}, "invalid effort ''"),
        ({"agent": {"tools": ["Missing"]}}, "cannot resolve tool reference"),
        ({"agent": {"tools": ["Bash", "Bash"]}}, "LLM name collision"),
    ):
        with pytest.raises(DriverHttpError) as caught:
            await http.request("POST", RESOLVE, body=body)
        assert caught.value.status == 400
        error = caught.value.call.response
        assert error["error"] == "bad_request"
        assert detail in error["detail"]
        if "model_id" in body.get("agent", {}):
            assert DEFAULT_MODEL in error["detail"] and ALT_ID in error["detail"]

    with pytest.raises(DriverHttpError) as invalid_workspace:
        await http.request(
            "POST",
            RESOLVE,
            content=rb'{"workspace":"\ud800"}',
            headers={"Content-Type": "application/json"},
        )
    assert invalid_workspace.value.status == 400
    assert "workspace" in invalid_workspace.value.call.response["detail"]

    after = await scrape_metrics(http)
    for status in ("idle", "working", "waiting"):
        assert after.value("wing_sessions_live", status=status) == 0
    assert not any(name == "wing_provider_inflight" for name, _ in after.samples)
    assert (await http.list_sessions())["sessions"] == []
    assert probe.requests.count() == 0
    assert snapshot_probe_state(probe.env.root) == disk_before

    for body, expected in (
        ({}, default),
        ({"thinking": True}, enabled),
        ({"agent": override, "thinking": False}, resolved),
    ):
        created = await http.request("POST", "/api/session/create", body=body)
        info = await http.get_session_info(created["session_id"])
        assert {field: info[field] for field in expected} == expected


@pytest.mark.asyncio
async def test_resolve_matches_creation_resources_by_workspace(probe: Probe) -> None:
    http = probe.driver_required.http
    root = probe.env.root
    chosen = root / "selected"
    chosen.mkdir()
    for workspace, rule, skill in (
        (root, "Gateway rule body", "gateway-skill"),
        (chosen, "Selected rule body", "project:skill"),
    ):
        (workspace / "rules.md").write_text(rule, encoding="utf-8")
        (workspace / "SKILL.md").write_text(
            f'---\nname: "{skill}"\ndescription: |\n'
            "  A multi-line description\n    phantom: still the description\n"
            "---\nSkill body\n",
            encoding="utf-8",
        )
        (workspace / "invalid-skill.md").write_text(
            "Missing front matter", encoding="utf-8"
        )
    config_path = probe.env.gateway_config_path()
    config = yaml.safe_load(config_path.read_text(encoding="utf-8"))
    config["providers"][0].update(
        protocol="anthropic",
        extra_body={"thinking": {"type": "enabled", "budget_tokens": 4096}},
    )
    config["agents"].extend(
        [
            {
                "name": "with-resources",
                "model": DEFAULT_MODEL,
                "system_prompt": "Template prompt",
                "rules": ["rules.md"],
                "skills": ["SKILL.md", "invalid-skill.md"],
                "tools": ["Bash"],
            },
            {"name": "collision", "model": DEFAULT_MODEL, "tools": ["Read", "Read"]},
        ]
    )
    config_path.write_text(yaml.safe_dump(config), encoding="utf-8")
    assert (await http.reload())["ok"] is True

    body = {
        "template": "with-resources",
        "agent": {"system_prompt": "", "append_system_prompt": " Extra ", "tools": []},
    }
    absolute = str(chosen.resolve())
    before = snapshot_probe_state(root)
    default = await http.request("POST", RESOLVE, body=body)
    selected = await http.request("POST", RESOLVE, body=body | {"workspace": absolute})
    relative = await http.request(
        "POST", RESOLVE, body=body | {"workspace": chosen.name}
    )
    assert selected == relative
    assert {field for field in default if default[field] != selected[field]} == {
        "system_prompt",
        "skills_info",
        "skills",
        "rules",
    }
    for preview, rule_path, rule_body, skill in (
        (default, "rules.md", "Gateway rule body", "gateway-skill"),
        (
            selected,
            str(chosen.resolve() / "rules.md"),
            "Selected rule body",
            "project:skill",
        ),
    ):
        assert len(preview) == 16
        assert preview["template_name"] == "with-resources"
        assert preview["thinking"] is True
        assert preview["tools"] == []
        assert preview["system_prompt"].startswith(
            f"Extra\n\n{rule_path}\n\n{rule_body}\n\n"
        )
        assert skill in preview["system_prompt"]
        assert skill in preview["skills_info"]
        assert "phantom: still the description" in preview["skills_info"]
        assert rule_path in preview["skills_info"]
        assert preview["skills"] == [skill]
        assert preview["rules"] == [rule_path]
    assert snapshot_probe_state(root) == before
    assert (await http.list_sessions())["sessions"] == []
    metrics = await scrape_metrics(http)
    for status in ("idle", "working", "waiting"):
        assert metrics.value("wing_sessions_live", status=status) == 0
    assert probe.requests.count() == 0

    errors = []
    for endpoint, template_field in (
        (RESOLVE, "template"),
        ("/api/session/create", "template_name"),
    ):
        with pytest.raises(DriverHttpError) as caught:
            await http.request(
                "POST",
                endpoint,
                body={template_field: "collision", "agent": {"tools": []}},
            )
        assert caught.value.status == 400
        errors.append(caught.value.call.response)
    assert (
        errors[0]
        == errors[1]
        == {
            "error": "bad_request",
            "detail": "LLM name collision: 'Read' is claimed by both Read and Read",
        }
    )

    created_ids = []
    for workspace, preview in (
        (None, default),
        (absolute, selected),
        (chosen.name, relative),
    ):
        created = await http.request(
            "POST",
            "/api/session/create",
            body={
                "template_name": body["template"],
                "agent": body["agent"],
                "workspace": workspace,
            },
        )
        sid = created["session_id"]
        created_ids.append(sid)
        info = await http.get_session_info(sid)
        agent = (
            await http.request("GET", "/api/session/get", params={"session_id": sid})
        )["agent"]
        assert agent["skills"] == preview["skills"] == info["skills"]
        assert agent["rules"] == preview["rules"] == info["rules"]
        assert {field: info[field] for field in preview} == preview
    assert len(set(created_ids)) == 3
    assert (await scrape_metrics(http)).value("wing_sessions_live", status="idle") == 3


@pytest.mark.asyncio
@pytest.mark.parametrize("refs", [["Read", "default.Read"], ["default.Read", "Read"]])
async def test_preview_and_create_share_builtin_aliases(
    probe: Probe, refs: list[str]
) -> None:
    http = probe.driver_required.http
    preview = await http.request("POST", RESOLVE, body={"agent": {"tools": refs}})
    session = await probe.session(tools=refs)
    info = await session.info()
    assert preview["tools"] == info["tools"] == info["tool_refs"] == ["Read"]


@pytest.mark.asyncio
async def test_alias_normalization_keeps_remote_name_conflicts(probe: Probe) -> None:
    host = ToolHost("preview", probe.env.gateway_url, started_at=probe.env.started_at)
    host.add_tool("lookup", lambda: "unused", llm_name="Read")
    await host.start()
    try:
        agent = {"tools": ["default.Read", "Read", "preview.lookup"]}
        for endpoint in (RESOLVE, "/api/session/create"):
            with pytest.raises(DriverHttpError) as rejected:
                await probe.driver_required.http.request(
                    "POST", endpoint, body={"agent": agent}
                )
            assert rejected.value.status == 400
            assert (
                rejected.value.call.response["detail"]
                == "LLM name collision: 'Read' is claimed by both Read and preview.lookup"
            )
    finally:
        await host.close()
