"""Cross-backend coverage for typed settings, YAML preservation and agent previews."""

import json
from pathlib import Path

import pytest
import yaml

from wing_probe import DriverHttp, DriverHttpError, Probe


async def _document(http: DriverHttp) -> tuple[dict, str]:
    reply = await http.request("GET", "/api/settings/get")
    return reply["values"], reply["fingerprint"]


async def _save(http: DriverHttp, values: dict, fingerprint: str) -> dict:
    return await http.request(
        "POST", "/api/settings/set", body={"document": values, "base": fingerprint}
    )


@pytest.mark.asyncio
async def test_memory_and_fleet_typed_settings(probe: Probe) -> None:
    http = probe.driver_required.http
    path = probe.env.config_path
    alias = 'dev."one]\u2028\\u2029'
    secret = "fake-fleet-key-1234"
    host_path = f"fleet.hosts[{json.dumps(alias, ensure_ascii=False)}]"
    long_alias = "x" * 1025
    original = yaml.safe_load(path.read_bytes())
    original["fleet"] = {
        "enabled": False,
        "hosts": {
            alias: {"port": 4821, "api_key": secret, "future": {"enabled": True}},
            "stage": {"user": "builder"},
            long_alias: {"future": ["END..."]},
        },
    }
    path.write_text(yaml.safe_dump(original, sort_keys=False), encoding="utf-8")
    original_bytes = path.read_bytes()

    reply = await http.request("GET", "/api/settings/get")
    assert secret not in str(reply)
    assert reply["secrets"][f"{host_path}.api_key"] == {"state": "set", "hint": "1234"}
    assert reply["secrets"]["fleet.hosts.stage.api_key"] == {
        "state": "absent",
        "hint": None,
    }
    values, fingerprint = reply["values"], reply["fingerprint"]
    hosts = values["fleet"]["hosts"]
    assert hosts[alias] == {"port": 4821, "api_key": None}
    assert hosts[long_alias] == {}
    assert "memory" not in values
    hosts[alias]["port"] = 0
    values["memory"] = {"dream_idle_seconds": 0, "index_history": "true"}
    invalid = await _save(http, values, fingerprint)
    assert not invalid["ok"] and invalid["reload"] is None
    assert {p["path"] for p in invalid["problems"]} == {
        f"{host_path}.port",
        "memory.dream_idle_seconds",
        "memory.index_history",
    }
    assert path.read_bytes() == original_bytes
    assert not path.with_name("config.yaml.bak").exists()

    hosts[alias]["port"] = 4822
    hosts["new-host"] = {"api_key": None}
    values["memory"] = {"dream_idle_seconds": 270, "index_history": True}
    values.setdefault("images", {})["max_edge"] = 4096
    receipt = await _save(http, values, fingerprint)
    assert receipt["ok"] and receipt["reload"]["ok"], receipt
    assert set(receipt["changed"]) == {
        f"{host_path}.port",
        "memory.dream_idle_seconds",
        "memory.index_history",
        "images.max_edge",
    }
    assert receipt["restart_required"] == [
        "memory.dream_idle_seconds",
        "memory.index_history",
    ]
    assert secret not in str(receipt)
    assert path.with_name("config.yaml.bak").read_bytes() == original_bytes
    saved = yaml.safe_load(path.read_bytes())
    assert saved["fleet"]["hosts"] == original["fleet"]["hosts"] | {
        alias: {"port": 4822, "api_key": secret, "future": {"enabled": True}},
        "new-host": {},
    }
    assert saved["memory"] == {"dream_idle_seconds": 270, "index_history": True}
    assert saved["images"]["max_edge"] == 4096
    reread, current = await _document(http)
    assert reread["fleet"]["hosts"][alias] == {"port": 4822, "api_key": None}
    repeated = await _save(http, reread, current)
    assert repeated["ok"] and repeated["changed"] == []
    assert repeated["fingerprint"] == current


@pytest.mark.asyncio
async def test_preserves_yaml_graph_and_unicode_values(probe: Probe) -> None:
    http = probe.driver_required.http
    path = probe.env.config_path
    path.write_text(
        path.read_text(encoding="utf-8")
        + "\nfuture: &same [{modes: !!set {fast: null}}, *same]\n"
        + "other: {source: &items [1, 2], copy: *items}\n"
        + "second: {source: &another [3], copy: *another}\n",
        encoding="utf-8",
    )
    values, fingerprint = await _document(http)
    payload = ["a\x85b", "a\u2028b", "a\u2029b", "xy...", "null", -0.0, 12.0]
    values["providers"][0]["extra_body"] = {"fixture": payload}
    values["agents"][0]["system_prompt"] = "[" * 600 + "0" + "]" * 600
    receipt = await _save(http, values, fingerprint)
    assert receipt["ok"] and receipt["reload"]["ok"], receipt
    saved = yaml.safe_load(path.read_bytes())
    assert saved["future"][0] == {"modes": {"fast"}}
    assert saved["future"][1] is saved["future"]
    for key, expected in (("other", [1, 2]), ("second", [3])):
        assert saved[key]["copy"] is saved[key]["source"]
        assert saved[key]["source"] == expected
    written_payload = saved["providers"][0]["extra_body"]["fixture"]
    assert [(type(v), repr(v)) for v in written_payload] == [
        (type(v), repr(v)) for v in payload
    ]
    assert saved["agents"][0]["system_prompt"] == values["agents"][0]["system_prompt"]
    values, fingerprint = await _document(http)
    second = await _save(http, values, fingerprint)
    assert second["ok"] and second["fingerprint"] == fingerprint


@pytest.mark.parametrize("tag", ["omap", "pairs"])
@pytest.mark.asyncio
async def test_yaml_tuple_pairs_are_reported_without_writes(
    probe: Probe, tag: str
) -> None:
    http = probe.driver_required.http
    path = probe.env.config_path
    path.write_bytes(
        path.read_bytes()
        + f"\nfuture: !!{tag} [{{fixture: secret-unknown-value}}]\n".encode()
    )
    before = path.read_bytes()
    backup = path.with_name("config.yaml.bak")
    backup.write_bytes(b"existing backup")
    values, fingerprint = await _document(http)
    values["images"] = {"max_bytes": 2_000_000}
    receipt = await _save(http, values, fingerprint)
    assert not receipt["ok"] and receipt["reload"] is None
    assert receipt["fingerprint"] == fingerprint and receipt["changed"] == []
    assert len(receipt["problems"]) == 1
    problem = receipt["problems"][0]
    assert problem["path"] is None and problem["kind"] == "invalid_value"
    assert f"!!{tag}" in problem["hint"]
    assert "secret-unknown-value" not in str(receipt)
    assert path.read_bytes() == before and backup.read_bytes() == b"existing backup"


def _snapshot(root: Path) -> dict:
    return {
        path.relative_to(root): (path.stat().st_mtime_ns, path.stat().st_size)
        for path in root.rglob("*")
    }


@pytest.mark.probe_env(
    tools=["Bash", "Read"],
    extra_providers=[
        {
            "name": "alt",
            "models": [{"id": "alt-id", "name": "alt-wire", "display_name": "Alt"}],
        }
    ],
)
@pytest.mark.asyncio
async def test_resolve_is_read_only_and_uses_workspace_resources(probe: Probe) -> None:
    http = probe.driver_required.http
    workspace = probe.env.root / "preview"
    workspace.mkdir()
    (workspace / "rule.md").write_text("Rule body\n", encoding="utf-8")
    (workspace / "SKILL.md").write_text(
        "---\nname: example\ndescription: Example skill\n---\nBody\n", encoding="utf-8"
    )
    values, fingerprint = await _document(http)
    values["agents"][0].update(rules=["rule.md"], skills=["SKILL.md"])
    values["agents"].append(
        {"name": "collision", "model": "probe/default", "tools": ["Read", "Read"]}
    )
    assert (await _save(http, values, fingerprint))["reload"]["ok"]

    before = _snapshot(probe.env.root)
    route = "/api/agent/resolve"
    default = await http.request("POST", route, body={})
    assert default["tools"] == ["Bash", "Read"] and default["skills"] == []
    body = {
        "workspace": workspace.name,
        "agent": {
            "model_id": "alt-id",
            "effort": "xhigh",
            "tools": [],
            "yolo": True,
            "system_prompt": "Base",
            "append_system_prompt": "  Appended  ",
        },
        "thinking": False,
    }
    resolved = await http.request("POST", route, body=body)
    assert resolved == await http.request(
        "POST", route, body=body | {"workspace": str(workspace)}
    )
    assert resolved["model"] == "alt-wire" and resolved["model_id"] == "alt-id"
    assert (
        resolved["provider_name"] == "alt" and resolved["model_display_name"] == "Alt"
    )
    assert resolved["reasoning_effort"] == "xhigh" and resolved["tools"] == []
    assert resolved["yolo"] and not resolved["thinking"]
    assert resolved["system_prompt"].startswith(
        f"Base\n\nAppended\n\n{workspace / 'rule.md'}\n\nRule body"
    )
    assert resolved["skills"] == ["example"] and resolved["rules"] == [
        str(workspace / "rule.md")
    ]
    assert (
        resolved["context_window_tokens"] == 256_000
        and resolved["keep_recent_tokens"] == 50_000
    )
    for invalid, detail in (
        ({"template": "missing"}, "missing"),
        ({"agent": {"model_id": "unlisted"}}, "unknown model id 'unlisted'"),
        ({"agent": {"effort": ""}}, "invalid effort ''"),
        ({"agent": {"tools": ["Missing"]}}, "cannot resolve tool reference"),
        ({"template": "collision", "agent": {"tools": []}}, "LLM name collision"),
    ):
        with pytest.raises(DriverHttpError) as caught:
            await http.request("POST", route, body=invalid)
        assert caught.value.status == 400
        assert detail in caught.value.call.response["detail"]
    with pytest.raises(DriverHttpError) as invalid_workspace:
        await http.request(
            "POST",
            route,
            content=rb'{"workspace":"\ud800"}',
            headers={"Content-Type": "application/json"},
        )
    assert invalid_workspace.value.status == 400
    assert "workspace" in invalid_workspace.value.call.response["detail"]
    assert _snapshot(probe.env.root) == before
    assert (await http.list_sessions())["sessions"] == []
    assert probe.requests.count() == 0
