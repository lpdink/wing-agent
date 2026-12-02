"""Scrape metrics from a real gateway driven through the public protocol."""

from __future__ import annotations

from collections.abc import Mapping

import pytest
import yaml

from wing_probe import DriverHttp, DriverHttpError, Probe, ToolCall, Turn, Usage
from wing_probe.metrics_text import MetricsText, parse

pytestmark = [pytest.mark.asyncio, pytest.mark.timeout(120)]

MODEL = "probe/prom-metrics"
CONTENT_TYPE = "text/plain; version=0.0.4; charset=utf-8"
ADMIN_KEY = "metrics-probe-admin"
TOOL_KEY = "metrics-probe-tool"


async def _scrape(
    http: DriverHttp, *, headers: Mapping[str, str] | None = None
) -> MetricsText:
    call, body = await http.request_raw("GET", "/metrics", headers=headers)
    assert call.status == 200, call.render()
    assert call.response_headers.get("content-type") == CONTENT_TYPE, (
        call.response_headers
    )
    try:
        return parse(body.decode("utf-8"))
    except ValueError as exc:
        raise AssertionError(f"{call.render()}\n{exc}") from exc


def _counters(scrape: MetricsText) -> dict[str, float]:
    return {
        "llm": scrape.value("wing_llm_calls_total", provider="probe", model=MODEL),
        "tool": scrape.value("wing_tool_calls_total", tool="Bash", outcome="ok"),
        "turn": scrape.value("wing_turns_total", subtype="success"),
        "events": scrape.value("wing_event_bus_events_total", type="turn_result"),
    }


@pytest.mark.probe_env(models=[MODEL])
async def test_completed_turns_increment_scraped_metrics(probe: Probe) -> None:
    tool_round = Turn.of(
        tool_calls=[ToolCall("Bash", {"command": "printf probe-metrics"})],
        usage=Usage(prompt_tokens=100, completion_tokens=12),
    )
    text_round = Turn.of(
        text="done", usage=Usage(prompt_tokens=125, completion_tokens=2)
    )
    probe.register(MODEL, tool_round, text_round, tool_round, text_round)
    session = await probe.session(model=MODEL, yolo=True)
    http = probe.driver_required.http

    result = await session.chat("Run the command once.")
    assert result.data["subtype"] == "success", result.data
    first = await _scrape(http)
    before = _counters(first)
    assert first.families()["wing_llm_calls_total"].kind == "counter"
    assert before["llm"] >= 1, before
    assert before["tool"] == 1, before
    assert before["turn"] >= 1, before
    assert before["events"] > 0, before
    assert (
        sum(
            sample.value
            for (name, _), sample in first.samples.items()
            if name == "wing_sessions_live"
        )
        >= 1
    )
    assert ("wing_process_open_fds", ()) in first.samples

    result = await session.chat("Run the same command again.")
    assert result.data["subtype"] == "success", result.data
    after = _counters(await _scrape(http))
    for name, value in before.items():
        assert after[name] > value, (name, value, after[name])


@pytest.mark.probe_env(
    connect=False,
    auth={
        "enabled": True,
        "keys": [{"key": ADMIN_KEY}, {"key": TOOL_KEY, "role": "tool_runtime"}],
    },
)
async def test_metrics_requires_an_admin_key(probe: Probe) -> None:
    http = DriverHttp(probe.env.gateway_url, started_at=probe.env.started_at)
    try:
        with pytest.raises(DriverHttpError) as missing:
            await http.request_raw("GET", "/metrics")
        assert missing.value.status == 401, missing.value.call.render()

        await _scrape(http, headers={"Authorization": f"Bearer {ADMIN_KEY}"})

        with pytest.raises(DriverHttpError) as forbidden:
            await http.request_raw(
                "GET", "/metrics", headers={"Authorization": f"Bearer {TOOL_KEY}"}
            )
        assert forbidden.value.status == 403, forbidden.value.call.render()
    finally:
        await http.close()


def _config_document(base_url: str) -> dict:
    return {
        "providers": [
            {
                "name": "probe",
                "base_url": base_url,
                "api_key": "probe-key",
                "models": [{"name": MODEL}],
            }
        ],
        "agents": [{"name": "default", "model": MODEL}],
    }


@pytest.mark.probe_env(connect=False, config_text="providers: [\n")
async def test_metrics_remains_available_during_setup(probe: Probe) -> None:
    http = DriverHttp(probe.env.gateway_url, started_at=probe.env.started_at)
    try:
        before = await _scrape(http)
        assert before.value("wing_gateway_setup_mode") == 1
        assert all(name != "wing_sessions_live" for name, _ in before.samples)

        receipt = await http.request(
            "POST",
            "/api/settings/set",
            body={"document": _config_document(probe.env.provider.base_url)},
        )
        assert receipt["ok"] is True, receipt
        assert receipt["setup_mode_exited"] is True, receipt

        after = await _scrape(http)
        assert after.value("wing_gateway_setup_mode") == 0
    finally:
        await http.close()


@pytest.mark.probe_env(
    config_text=yaml.safe_dump(
        {
            **_config_document("http://127.0.0.1:1/v1"),
            "gateway": {"metrics": {"enabled": False}},
        }
    )
)
async def test_disabled_metrics_returns_not_found(probe: Probe) -> None:
    with pytest.raises(DriverHttpError) as missing:
        await probe.driver_required.http.request("GET", "/metrics")
    assert missing.value.status == 404, missing.value.call.render()
    assert missing.value.call.response["error"] == "not_found", (
        missing.value.call.render()
    )
