"""配置预览与真实会话 info 对账，并观测工作集、存储和 hook。"""

from pathlib import Path

import pytest
import yaml
from _metrics_helpers import scrape_metrics

from wing_probe import DriverHttpError, Probe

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


def _disk_snapshot(root: Path) -> dict[Path, tuple[int, int]]:
    snapshot = {}
    for path in root.rglob("*"):
        stat = path.stat()
        snapshot[path.relative_to(root)] = (stat.st_size, stat.st_mtime_ns)
    return snapshot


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
    disk_before = _disk_snapshot(probe.env.root)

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
    }
    assert (
        await http.request(
            "POST", RESOLVE, body={"template": None, "agent": None, "thinking": None}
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

    after = await scrape_metrics(http)
    for status in ("idle", "working", "waiting"):
        assert after.value("wing_sessions_live", status=status) == 0
    assert not any(name == "wing_provider_inflight" for name, _ in after.samples)
    assert (await http.list_sessions())["sessions"] == []
    assert probe.requests.count() == 0
    assert _disk_snapshot(probe.env.root) == disk_before

    for body, expected in (
        ({}, default),
        ({"thinking": True}, enabled),
        ({"agent": override, "thinking": False}, resolved),
    ):
        created = await http.request("POST", "/api/session/create", body=body)
        info = await http.get_session_info(created["session_id"])
        assert {field: info[field] for field in expected} == expected


@pytest.mark.probe_env(hooks=["hooks/*.py"])
@pytest.mark.asyncio
async def test_resolve_renders_resources_without_invoking_create_hook(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    root = probe.env.root
    (root / "hooks").mkdir()
    (root / "hooks" / "marker.py").write_text(
        "from pathlib import Path\n"
        "from wing.hooks import hooks\n\n"
        '@hooks.on("before_session_start")\n'
        "def record_create(session, **context):\n"
        '    Path("create-hook-ran").write_text(session.session_id)\n',
        encoding="utf-8",
    )
    (root / "rules.md").write_text("Rule body", encoding="utf-8")
    (root / "SKILL.md").write_text(
        "---\nname: preview-skill\ndescription: A skill for previews\n---\nSkill body\n",
        encoding="utf-8",
    )
    (root / "invalid-skill.md").write_text("Missing front matter", encoding="utf-8")
    config_path = probe.env.gateway_config_path()
    config = yaml.safe_load(config_path.read_text(encoding="utf-8"))
    config["providers"][0].update(
        protocol="anthropic",
        extra_body={"thinking": {"type": "enabled", "budget_tokens": 4096}},
    )
    config["agents"].append(
        {
            "name": "with-resources",
            "model": DEFAULT_MODEL,
            "system_prompt": "Template prompt",
            "rules": ["rules.md"],
            "skills": ["SKILL.md", "invalid-skill.md"],
            "tools": ["Bash"],
        }
    )
    config["agents"].append(
        {"name": "collision", "model": DEFAULT_MODEL, "tools": ["Read", "Read"]}
    )
    config_path.write_text(yaml.safe_dump(config), encoding="utf-8")
    assert (await http.reload())["ok"] is True

    before = _disk_snapshot(root)
    body = {
        "template": "with-resources",
        "agent": {"system_prompt": "", "append_system_prompt": " Extra ", "tools": []},
    }
    resolved = await http.request("POST", RESOLVE, body=body)
    assert resolved["template_name"] == "with-resources"
    assert resolved["thinking"] is True
    assert resolved["tools"] == []
    assert resolved["system_prompt"].startswith("Extra\n\nrules.md\n\nRule body\n\n")
    assert "preview-skill" in resolved["system_prompt"]
    assert "preview-skill" in resolved["skills_info"]
    assert "rules.md" in resolved["skills_info"]
    assert _disk_snapshot(root) == before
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
    assert not (root / "create-hook-ran").exists()
    metrics = await scrape_metrics(http)
    assert metrics.value("wing_sessions_live", status="idle") == 0

    created = await http.request(
        "POST",
        "/api/session/create",
        body={"template_name": body["template"], "agent": body["agent"]},
    )
    sid = created["session_id"]
    assert (root / "create-hook-ran").read_text(encoding="utf-8") == sid
    info = await http.get_session_info(sid)
    assert {field: info[field] for field in resolved} == resolved
