"""Agent preview over the in-process ASGI app and real runtime."""

import json
from collections.abc import Iterator
from pathlib import Path

import pytest
from fastapi.testclient import TestClient

from _support import gateway_server, openai_provider, sessions_root
from wing.config import AgentConfig, Config, ModelSpec, ProviderConfig
from wing.db import get_database
from wing.provider.pool import inflight, peek_provider
from wing.runtime import WingRuntime

RESOLVE = "/api/agent/resolve"


@pytest.fixture
def agent_gateway(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> Iterator[tuple[TestClient, WingRuntime]]:
    monkeypatch.chdir(tmp_path)
    config = Config(
        providers=[
            ProviderConfig(
                name="primary",
                base_url="https://primary.example.test/v1/",
                api_key="test",
                extra_body={"enable_thinking": False},
                reasoning_effort="low",
                models=[ModelSpec(id="primary-id", name="primary-model")],
            ),
            ProviderConfig(
                name="alternate",
                base_url="https://alternate.example.test/v1",
                api_key="test",
                extra_body={"enable_thinking": True},
                reasoning_effort="medium",
                models=[
                    ModelSpec(
                        id="alternate-id",
                        name="alternate-model",
                        display_name="Alternate model",
                        context_window_tokens=90_000,
                        keep_recent_tokens=12_000,
                    )
                ],
            ),
        ],
        agents=[
            AgentConfig(
                name="draft",
                model="primary-id",
                system_prompt="Template prompt",
                tools=["Read"],
                rules=["rules.md"],
                skills=["SKILL.md"],
            ),
            AgentConfig(name="broken", model="primary-id", tools=["Read", "Read"]),
        ],
    )
    monkeypatch.setattr("wing.config.loader._config", config)
    with (
        gateway_server(tmp_path, monkeypatch) as server,
        TestClient(server._app) as client,
    ):
        yield client, server.runtime


def _assert_no_sessions(runtime: WingRuntime) -> None:
    assert runtime.sm.iter_sessions() == []
    assert not list(sessions_root().glob("*"))
    assert get_database().query("SELECT session_id FROM session_catalog") == []


def test_resolve_workspace_and_overrides_match_created_session(
    agent_gateway: tuple[TestClient, WingRuntime], tmp_path: Path
) -> None:
    client, runtime = agent_gateway
    (tmp_path / "rules.md").write_text("Gateway rules", encoding="utf-8")
    workspace = tmp_path / "project"
    workspace.mkdir()
    rule = workspace / "rules.md"
    rule.write_text("Project rules", encoding="utf-8")
    (workspace / "SKILL.md").write_text(
        '---\nname: "project:skill"\ndescription: Project description\n---\n',
        encoding="utf-8",
    )

    overrides = {
        "model_id": "alternate-id",
        "effort": "xhigh",
        "tools": ["Bash"],
        "system_prompt": "Replacement prompt",
        "append_system_prompt": "  Extra direction  ",
        "yolo": True,
    }
    request = {"workspace": workspace.name, "agent": overrides, "thinking": False}
    response = client.post(RESOLVE, json={"template": "draft", **request})
    assert response.status_code == 200, response.text
    preview = response.json()
    assert len(preview) == 16
    expected = {
        "template_name": "draft",
        "model": "alternate-model",
        "model_id": "alternate-id",
        "model_display_name": "Alternate model",
        "provider_name": "alternate",
        "api_url": "https://alternate.example.test/v1",
        "context_window_tokens": 90_000,
        "keep_recent_tokens": 12_000,
        "thinking": False,
        "reasoning_effort": "xhigh",
        "tools": ["Bash"],
        "yolo": True,
        "skills": ["project:skill"],
        "rules": [str(rule.resolve())],
    }
    assert {key: preview[key] for key in expected} == expected
    assert preview["system_prompt"].startswith(
        f"Replacement prompt\n\nExtra direction\n\n{rule.resolve()}\n\nProject rules\n\n"
    )
    assert "Gateway rules" not in preview["system_prompt"]
    assert "project:skill" in preview["system_prompt"]
    assert "Project description" in preview["skills_info"]
    assert inflight() == {}
    _assert_no_sessions(runtime)

    created = client.post(
        "/api/session/create", json={"template_name": "draft", **request}
    )
    assert created.status_code == 200, created.text
    info = client.get(
        "/api/session/info", params={"session_id": created.json()["session_id"]}
    )
    assert info.status_code == 200, info.text
    active = info.json()
    assert {key: active[key] for key in preview} == preview


def test_resolve_reads_provider_defaults_without_populating_the_pool(
    agent_gateway: tuple[TestClient, WingRuntime], install_provider
) -> None:
    client, runtime = agent_gateway
    cold = client.post(RESOLVE, json={})
    assert cold.status_code == 200, cold.text
    default = cold.json()
    assert default["template_name"] == "draft"
    assert default["model_id"] == "primary-id"
    assert default["model"] == "primary-model"
    assert default["api_url"] == "https://primary.example.test/v1"
    assert default["system_prompt"] == "Template prompt"
    assert default["tools"] == ["Read"]
    assert default["thinking"] is False
    assert default["reasoning_effort"] == "low"
    assert inflight() == {}

    active_provider = install_provider(
        openai_provider(
            "primary",
            base_url="https://active.example.test/v1",
            reasoning_effort="medium",
            extra_body={"enable_thinking": True},
        )
    )
    warm = client.post(RESOLVE, json={})
    assert warm.status_code == 200, warm.text
    expected = default | {
        "api_url": "https://active.example.test/v1",
        "thinking": True,
        "reasoning_effort": "medium",
    }
    assert warm.json() == expected

    overridden = client.post(
        RESOLVE, json={"thinking": False, "agent": {"effort": "high"}}
    )
    assert overridden.status_code == 200, overridden.text
    assert overridden.json() == expected | {
        "thinking": False,
        "reasoning_effort": "high",
    }
    assert peek_provider("primary") is active_provider
    assert inflight() == {"primary": 0}
    _assert_no_sessions(runtime)


@pytest.mark.parametrize("exposes_url", [False, True], ids=["missing", "empty"])
def test_resolve_uses_active_config_when_provider_has_no_usable_url(
    agent_gateway: tuple[TestClient, WingRuntime],
    install_provider,
    monkeypatch: pytest.MonkeyPatch,
    exposes_url: bool,
) -> None:
    client, runtime = agent_gateway
    provider = openai_provider("primary", base_url="https://active.example.test/v1/")
    if exposes_url:
        monkeypatch.setattr(provider, "base_url", "")
    else:
        monkeypatch.delattr(provider, "base_url")
    install_provider(provider)

    response = client.post(RESOLVE, json={})
    assert response.status_code == 200, response.text
    assert response.json()["api_url"] == "https://active.example.test/v1"
    assert peek_provider("primary") is provider
    _assert_no_sessions(runtime)


@pytest.mark.parametrize(
    ("body", "detail"),
    [
        ({"template": "missing"}, "missing"),
        ({"template": "\ud800"}, "template must be UTF-8 encodable"),
        ({"workspace": "\ud800"}, "workspace must be UTF-8 encodable"),
        ({"agent": {"append_system_prompt": "\ud800"}}, "append_system_prompt"),
        ({"agent": {"effort": "turbo"}}, "invalid effort 'turbo'"),
        ({"agent": {"model_id": "unlisted"}}, "unknown model id 'unlisted'"),
        ({"agent": {"tools": ["Missing"]}}, "cannot resolve tool reference: 'Missing'"),
        ({"agent": {"tools": ["Read", "Read"]}}, "LLM name collision: 'Read'"),
        ({"template": "broken", "agent": {"tools": []}}, "LLM name collision: 'Read'"),
    ],
)
def test_resolve_rejects_invalid_configuration_without_creating_a_session(
    agent_gateway: tuple[TestClient, WingRuntime], body: dict, detail: str
) -> None:
    client, runtime = agent_gateway
    # JSON escaping makes a lone surrogate reach the gateway's UTF-8 validation.
    response = client.post(
        RESOLVE, content=json.dumps(body), headers={"Content-Type": "application/json"}
    )
    assert response.status_code == 400, response.text
    error = response.json()
    assert error["error"] == "bad_request"
    assert detail in error["detail"]
    if "model_id" in body.get("agent", {}):
        assert "available ids:" in error["detail"]
        assert "primary-id" in error["detail"] and "alternate-id" in error["detail"]
    assert inflight() == {}
    _assert_no_sessions(runtime)
