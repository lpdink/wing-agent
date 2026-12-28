"""Anthropic model options across provider reloads and session overrides."""

from __future__ import annotations

import pytest
import yaml

from wing_probe import Probe, Turn, Usage

MODEL = "probe/anthropic-encoding"
BETA = "interleaved-thinking-2025-05-14"


def thinking_case(
    options: dict[str, object], enabled: bool, label: str
) -> pytest.ParameterSet:
    return pytest.param(
        options,
        enabled,
        id=label,
        marks=pytest.mark.probe_env(
            models=[MODEL],
            provider_extra={
                "protocol": "anthropic",
                "extra_body": {"thinking": options},
            },
        ),
    )


@pytest.mark.parametrize(
    ("options", "enabled"),
    [
        thinking_case(
            {
                "z": [1, None],
                "type": "enabled",
                "Type": "disabled",
                "budget_tokens": 2048,
            },
            True,
            "lower-first",
        ),
        thinking_case(
            {
                "z": [1, None],
                "Type": "disabled",
                "type": "enabled",
                "budget_tokens": 2048,
            },
            True,
            "lower-last",
        ),
        thinking_case(
            {"TYPE": "enabled", "type": None, "z": 7, "budget_tokens": 8192},
            False,
            "null-type",
        ),
        thinking_case({"z": 7, "Type": "enabled"}, False, "extension-only"),
    ],
)
@pytest.mark.asyncio
async def test_thinking_exact_key_survives_reload(
    probe: Probe, options: dict[str, object], enabled: bool
) -> None:
    http = probe.driver_required.http
    path = "/api/agent/resolve"
    before = await http.request("POST", path, body={})
    assert before["thinking"] is enabled
    assert (await http.reload())["ok"] is True
    after = await http.request("POST", path, body={})
    probe.register(MODEL, Turn.of(text="baseline"), Turn.of(text="override"))
    session = await probe.session(model=MODEL)
    info = await session.info()
    assert (await session.chat("one")).data["result"] == "baseline"
    first = probe.request(MODEL, 0)
    expected = options.copy()
    if not enabled:
        expected.pop("budget_tokens", None)
    assert list(first.body["thinking"].items()) == list(expected.items())
    assert first.headers.get("anthropic-beta") == (BETA if enabled else None)
    assert after["thinking"] is info["thinking"] is enabled

    override = not enabled
    preview = await http.request("POST", path, body={"thinking": override})
    await http.request(
        "POST",
        "/api/session/update",
        body={"session_id": session.session_id, "thinking": override},
    )
    assert (await session.info())["thinking"] is preview["thinking"] is override
    assert (await session.chat("two")).data["result"] == "override"
    second = probe.request(MODEL, 1)
    expected = options.copy()
    expected["type"] = "enabled" if override else "disabled"
    if override:
        expected.setdefault("budget_tokens", 4096)
    else:
        expected.pop("budget_tokens", None)
    assert list(second.body["thinking"].items()) == list(expected.items())
    assert second.headers.get("anthropic-beta") == (BETA if override else None)
    assert (await http.request("POST", path, body={}))["thinking"] is enabled


@pytest.mark.probe_env(models=[MODEL], provider_extra={"protocol": "anthropic"})
@pytest.mark.asyncio
async def test_version_reload_changes_cache_reference(probe: Probe) -> None:
    probe.register(
        MODEL,
        Turn.of(text="first", usage=Usage(prompt_tokens=1000, completion_tokens=1)),
        Turn.of(text="next", usage=Usage(prompt_tokens=1100, completion_tokens=1)),
    )
    session = await probe.session(model=MODEL)
    assert (await session.chat("one")).data["result"] == "first"
    path = probe.env.gateway_config_path()
    config = yaml.safe_load(path.read_text(encoding="utf-8"))
    config["providers"][0]["anthropic_version"] = "2023-01-01"
    path.write_text(yaml.safe_dump(config, sort_keys=False), encoding="utf-8")
    http = probe.driver_required.http
    assert (await http.reload())["ok"] is True
    assert (await session.chat("two")).data["result"] == "next"
    before, after = probe.requests_for(MODEL)
    assert before.headers["anthropic-version"] == "2023-06-01"
    assert after.headers["anthropic-version"] == "2023-01-01"
    report = await http.request(
        "GET", "/api/session/cache", params={"session_id": session.session_id}
    )
    latest, first = report["calls"]
    assert first["verdict"] == "cold"
    live = session.watch.events("llm_call_metrics")[-1].data
    assert live["cache_verdict"] == latest["verdict"] == "prefix_broken"
    assert latest["expected"] is None and "cache_expected_tokens" not in live
    assert live["cache_diverged"] == report["forks"][0]["label"] == "system:wire"
