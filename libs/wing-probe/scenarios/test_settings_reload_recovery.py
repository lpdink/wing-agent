"""Check resource visibility and settings recovery through the public gateway."""

import datetime
import math
from pathlib import Path

import pytest
import yaml

from wing_probe import DriverHttp, DriverHttpError, Probe, Turn

MODEL = "probe/resource-refresh"


async def _save(http: DriverHttp, view: dict) -> dict:
    return await http.request(
        "POST",
        "/api/settings/set",
        body={"base": view["fingerprint"], "document": view["values"]},
    )


def _skill(workspace: Path, group: str, description: str) -> None:
    path = workspace / group / "SKILL.md"
    path.parent.mkdir(exist_ok=True)
    path.write_text(
        f"---\nname: {group}\ndescription: {description}\n---\nBody\n", encoding="utf-8"
    )


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
async def test_failed_reload_keeps_commands_and_session_resources_until_repair(
    probe: Probe,
) -> None:
    probe.register(
        MODEL, Turn.of(text="before"), Turn.of(text="updated"), Turn.of(text="fresh")
    )
    http = probe.driver_required.http
    root = probe.env.user_home / "commands"
    team = root / "team"
    team.mkdir(parents=True)
    (root / "base.md").write_text(
        """{
"name": "review", "aliases": ["rv"]
}
Original command""",
        encoding="utf-8",
    )
    (team / "check.md").write_text(
        """---
name: check
shortcuts: &shortcuts [rv]
aliases: *shortcuts
---
Team command""",
        encoding="utf-8",
    )
    (team / "x-ignore.md").write_text(
        "---\nname: excluded\n---\nExcluded", encoding="utf-8"
    )
    (team / ".hidden.md").write_text(
        "---\nname: hidden\n---\nPrivate", encoding="utf-8"
    )
    (team / "broken.md").write_bytes(b"\xff")
    (team / "notes.md").write_text("Notes without frontmatter", encoding="utf-8")
    (team / "bad.md").write_text('{\n"name": "bad",\n}\nInvalid', encoding="utf-8")
    # Sorted last, a malformed local override must not claim the working alias.
    (team / "z-local.md").write_text(
        "---\nname: check\naliases: !custom [rv]\n---\nBroken override",
        encoding="utf-8",
    )
    # An optional hooks directory containing only notes should not block commands.
    hooks = probe.env.root / "hooks"
    hooks.mkdir(exist_ok=True)
    (hooks / "README.md").write_text("No hooks yet", encoding="utf-8")
    _skill(probe.workspace, "local", "original local skill")
    _skill(probe.workspace, "project", "project only skill")
    view = await http.request("GET", "/api/settings/get")
    values = view["values"]
    values["commands"]["paths"] = ["~/commands/base.md"]
    values["agents"][0]["skills"] = ["local/SKILL.md"]
    values["providers"][0]["extra_body"] = {"probe_revision": "original"}
    initial = await _save(http, view)
    assert initial["ok"] and initial["reload"]["ok"], initial
    active = await probe.session(model=MODEL)

    _skill(probe.workspace, "local", "revised local skill")
    path = probe.env.config_path
    draft = yaml.safe_load(path.read_bytes())
    draft["hooks"] = ["hooks/*", "hooks/local/*.py"]
    draft["commands"]["paths"] = ["~/commands/**/[!x]*.md"]
    draft["agents"][0]["skills"] = ["project/SKILL.md"]
    draft["providers"][0].update(
        extra_body={"probe_revision": "updated"}, max_connections=1.5
    )
    path.write_text(yaml.safe_dump(draft, sort_keys=False), encoding="utf-8")
    broken = path.read_bytes()
    failed = await http.reload()
    assert not failed["ok"] and [
        (item["name"], item["ok"]) for item in failed["results"]
    ] == [("config.yaml", False)]
    listed = await http.request("GET", "/api/commands")
    assert [cmd["name"] for cmd in listed["commands"]] == ["review"]
    await active.chat("/rv")
    before = probe.context(MODEL, 0)
    assert before.messages[-1].content == "Original command"
    assert probe.request(MODEL, 0).body["probe_revision"] == "original"
    assert before.system and "original local skill" in before.system
    assert (
        "revised local skill" not in before.system
        and "project only skill" not in before.system
    )

    view = await http.request("GET", "/api/settings/get")
    assert [(p["path"], p["kind"]) for p in view["problems"]] == [
        ("providers[0].max_connections", "invalid_value")
    ]
    view["values"]["providers"][0]["max_connections"] = "1_0.0"
    repaired = await _save(http, view)
    assert repaired["ok"] and repaired["reload"]["ok"], repaired
    assert {item["name"]: item["ok"] for item in repaired["reload"]["results"]}["hooks"]
    assert path.with_suffix(".yaml.bak").read_bytes() == broken
    listed = await http.request("GET", "/api/commands")
    assert {cmd["name"]: cmd["aliases"] for cmd in listed["commands"]} == {
        "review": [],
        "check": ["rv"],
    }
    await active.chat("/rv")
    after = probe.context(MODEL, 1)
    assert after.messages[-1].content == "Team command"
    assert probe.request(MODEL, 1).body["probe_revision"] == "updated"
    assert after.system and "revised local skill" in after.system
    assert (
        "original local skill" not in after.system
        and "project only skill" not in after.system
    )
    fresh = await probe.session(model=MODEL)
    await fresh.chat("/rv")
    current = probe.context(MODEL, 2)
    assert current.messages[-1].content == "Team command"
    assert (
        current.system
        and "project only skill" in current.system
        and "local skill" not in current.system
    )


@pytest.mark.asyncio
async def test_yaml_merges_and_typed_extensions_survive_editor_save(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    path = probe.env.config_path
    config = yaml.safe_load(path.read_bytes())
    routing = {"regions": ["west", "east"], "weights": [0.75, 0.25]}
    config["providers"][0]["extra_body"] = {"primary": routing, "fallback": routing}
    path.write_bytes(
        yaml.safe_dump(config, sort_keys=False).encode()
        + b"""
future:
  defaults: &common {timeout: 1:30, mode: shared}
  team: {<<: [*common, {rate: -1:02.5}], mode: local}
  local: {<<: *common, timeout: 42}
  created: 2026-1-2T3:04:05.12-4
  encoded: !!binary YWJj
  revision: 18446744073709551616
  labels: {true: enabled, false: disabled, 2.0: numeric}
  bounds: [.nan, .inf, -.inf, 1.0e+20]
  tags: !!set {}
  history: []
"""
    )
    original = path.read_bytes()
    view = await http.request("GET", "/api/settings/get")
    assert view["problems"] == [] and "future" not in view["values"]
    view["values"]["agents"][0]["system_prompt"] = "Edited template"
    result = await _save(http, view)
    assert result["ok"] and result["reload"]["ok"], result
    assert result["changed"] == ["agents[0].system_prompt"]
    assert path.with_suffix(".yaml.bak").read_bytes() == original
    written = yaml.safe_load(path.read_bytes())
    assert written["providers"][0]["extra_body"] == {
        "primary": routing,
        "fallback": routing,
    }
    future = written["future"]
    assert type(future["revision"]) is int and future["revision"] == 2**64
    assert {(type(k), k): v for k, v in future["labels"].items()} == {
        (bool, True): "enabled",
        (bool, False): "disabled",
        (float, 2.0): "numeric",
    }
    assert type(future["team"]["timeout"]) is int
    assert type(future["local"]["timeout"]) is int
    assert future["team"] == {"timeout": 90, "rate": -62.5, "mode": "local"}
    assert future["local"] == {"timeout": 42, "mode": "shared"}
    assert future["created"] == datetime.datetime.fromisoformat(
        "2026-01-02T03:04:05.120000-04:00"
    )
    assert future["encoded"] == b"abc"
    assert all(type(value) is float for value in future["bounds"])
    assert math.isnan(future["bounds"][0]) and future["bounds"][1:] == [
        math.inf,
        -math.inf,
        1e20,
    ]
    assert future["tags"] == set() and future["history"] == []
    again = await _save(http, await http.request("GET", "/api/settings/get"))
    assert (
        again["ok"]
        and again["changed"] == []
        and again["fingerprint"] == result["fingerprint"]
    )


@pytest.mark.asyncio
async def test_typed_retry_applies_coercions_without_rewriting_sparse_values(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    path = probe.env.config_path
    before = path.read_bytes()
    view = await http.request("GET", "/api/settings/get")
    values = view["values"]
    alias = "team\u2029a"
    host = {"port": 65536, "api_key": "invalid\nfixture"}
    values["fleet"] = {"enabled": False, "hosts": {alias: host}}
    provider = values["providers"][0]
    provider.update(
        timeout_total=[], max_connections=0, explicit_cache_mode="sometimes"
    )
    values["memory"] = {"dream_idle_seconds": "90"}
    failed = await _save(http, view)
    assert not failed["ok"] and failed["reload"] is None and failed["changed"] == []
    assert {(p["path"], p["kind"]) for p in failed["problems"]} == {
        (field, "invalid_value")
        for field in (
            "providers[0].timeout_total",
            "providers[0].max_connections",
            "providers[0].explicit_cache_mode",
            "memory.dream_idle_seconds",
            f'fleet.hosts["{alias}"].port',
            f'fleet.hosts["{alias}"].api_key',
        )
    }
    assert "fixture" not in str(failed)
    assert failed["fingerprint"] == view["fingerprint"] and path.read_bytes() == before
    host.update(port=65535, api_key="synthetic-token")
    provider.update(
        timeout_total="15.25", max_connections=12.0, explicit_cache_mode="off"
    )
    values["memory"]["dream_idle_seconds"] = 90
    values["agents"][0]["yolo"] = "yes"
    saved = await _save(http, view)
    assert saved["ok"] and saved["reload"]["ok"], saved
    assert saved["restart_required"] == ["memory.dream_idle_seconds"]
    resolved = await http.request("POST", "/api/agent/resolve", body={})
    assert resolved["yolo"] is True
    reread = await http.request("GET", "/api/settings/get")
    assert not reread["problems"] and "synthetic-token" not in str(reread)
    assert reread["secrets"][f'fleet.hosts["{alias}"].api_key']["state"] == "set"
    assert reread["values"]["agents"][0]["yolo"] == "yes"
    persisted = yaml.safe_load(path.read_bytes())["providers"][0]
    assert (
        persisted["timeout_total"] == "15.25"
        and persisted["explicit_cache_mode"] == "off"
    )
    assert (
        type(persisted["max_connections"]) is float
        and persisted["max_connections"] == 12.0
    )


@pytest.mark.asyncio
async def test_bad_yaml_cannot_reuse_stale_editor_or_silently_restore_secrets(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    path = probe.env.config_path
    view = await http.request("GET", "/api/settings/get")
    original = path.read_bytes()
    path.write_bytes(original + b"\n---\ncommands: {}\n")
    stale = await http.request("GET", "/api/settings/get")
    assert stale["values"] == {} and stale["secrets"] == {}
    assert [(p["path"], p["kind"]) for p in stale["problems"]] == [
        (None, "invalid_value")
    ]
    broken = original + b"\nfuture: {<<: [{valid: yes}, invalid]}\n"
    path.write_bytes(broken)
    status = await http.request("GET", "/api/settings/status")
    assert not status["valid"] and not status["setup_mode"]
    assert status["fingerprint"] != stale["fingerprint"]
    with pytest.raises(DriverHttpError) as failure:
        await _save(http, stale)
    assert failure.value.status == 409
    view["fingerprint"] = status["fingerprint"]
    rejected = await _save(http, view)
    assert not rejected["ok"] and rejected["reload"] is None
    assert ("providers[0].api_key", "missing_required") in {
        (p["path"], p["kind"]) for p in rejected["problems"]
    }
    assert rejected["warnings"] and path.read_bytes() == broken
    view["values"]["providers"][0]["api_key"] = "replacement-fixture"
    saved = await _save(http, view)
    assert saved["ok"] and saved["reload"]["ok"], saved
    assert path.with_suffix(".yaml.bak").read_bytes() == broken
    assert (
        yaml.safe_load(path.read_bytes())["providers"][0]["api_key"]
        == "replacement-fixture"
    )
    assert (await http.request("GET", "/api/settings/status"))["valid"]


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
async def test_imported_provider_options_can_be_repaired_as_json(probe: Probe) -> None:
    http = probe.driver_required.http
    path = probe.env.config_path
    imported = yaml.safe_load(path.read_bytes())
    imported["providers"][0]["extra_body"] = {
        "routes": {
            datetime.date(2026, 1, 2): b"legacy",
            True: "active",
            "expires": datetime.date(2026, 2, 1),
        },
        "labels": {"team"},
    }
    imported["agents"][0]["system_prompt"] = b"Imported instructions"
    imported["fleet"] = {"enabled": False, "probe_interval_seconds": "NaN"}
    path.write_text(yaml.safe_dump(imported, sort_keys=False), encoding="utf-8")
    original = path.read_bytes()
    view = await http.request("GET", "/api/settings/get")
    assert [(p["path"], p["kind"]) for p in view["problems"]] == [
        ("fleet.probe_interval_seconds", "invalid_value")
    ]
    provider = view["values"]["providers"][0]
    assert view["values"]["agents"][0]["system_prompt"] == "Imported instructions"
    options = provider["extra_body"]
    assert options == {
        "routes": {"2026-01-02": "legacy", "true": "active", "expires": "2026-02-01"},
        "labels": ["team"],
    }
    options["routes"] = {"default": "fallback"}
    options["labels"].append("review")
    view["values"]["fleet"]["probe_interval_seconds"] = 60
    result = await _save(http, view)
    assert result["ok"] and result["reload"]["ok"], result
    assert set(result["changed"]) == {
        "providers[0].extra_body",
        "agents[0].system_prompt",
        "fleet.probe_interval_seconds",
    }
    assert path.with_suffix(".yaml.bak").read_bytes() == original
    probe.register(MODEL, Turn.of(text="ready"))
    session = await probe.session(model=MODEL)
    await session.chat("check routes")
    assert probe.context(MODEL, 0).system == "Imported instructions"
    sent = probe.request(MODEL, 0).body
    assert sent["routes"] == {"default": "fallback"} and sent["labels"] == [
        "team",
        "review",
    ]
