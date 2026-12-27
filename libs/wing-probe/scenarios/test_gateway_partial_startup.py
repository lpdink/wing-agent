"""The gateway can serve a healthy model while a second client cannot start."""

import pytest
from _log_helpers import is_python_gateway, wait_for_log

from wing_probe import DriverHttpError, Probe, Turn

BROKEN = "probe/unavailable-at-boot"
HEALTHY = "probe/available-at-boot"


@pytest.mark.asyncio
@pytest.mark.probe_env(
    models=[BROKEN],
    provider_extra={"base_url": "http://127.0.0.1:invalid-port/PRIVATE-PATH"},
    extra_providers=[{"name": "alternate", "models": [{"name": HEALTHY}]}],
)
async def test_repair_unavailable_client_without_restarting_sessions(
    probe: Probe,
) -> None:
    probe.register(HEALTHY, Turn.of(text="healthy"), Turn.of(text="still healthy"))
    probe.register(BROKEN, Turn.of(text="recovered"))
    http = probe.driver_required.http
    working = await probe.session(model=HEALTHY)
    unavailable = await probe.session(model=BROKEN)
    assert (await working.chat("before repair")).data["result"] == "healthy"
    request_id = await unavailable.send("cannot run yet")
    error = await unavailable.watch.expect("turn_result")
    assert error.data["subtype"] == "error_during_execution"
    assert any(e.startswith("InvalidURL:") for e in error.data["errors"])
    failure = await unavailable.watch.expect("error")
    done = await unavailable.watch.expect("done")
    assert failure.data["request_id"] == done.data["request_id"] == request_id
    assert probe.requests.count(BROKEN) == 0
    if not is_python_gateway(probe):
        logs = await wait_for_log(probe, "provider unavailable")
        (line,) = [line for line in logs.splitlines() if "provider unavailable" in line]
        assert '"operation"="startup"' in line and '"kind"="invalid_base_url"' in line
        assert "PRIVATE-PATH" not in logs and "probe-key" not in logs
    current = await http.request("GET", "/api/settings/get")
    with pytest.raises(DriverHttpError) as incomplete:
        await http.request(
            "POST",
            "/api/settings/set",
            body={"base": current["fingerprint"], "document": None},
        )
    assert incomplete.value.status == 422
    assert (await http.request("GET", "/api/settings/status"))[
        "fingerprint"
    ] == current["fingerprint"]
    document = current["values"]
    document["providers"][0]["base_url"] = probe.provider.base_url
    document["agents"][0]["yolo"] = True
    saved = await http.request(
        "POST",
        "/api/settings/set",
        body={"base": current["fingerprint"], "document": document},
    )
    assert saved["ok"] and saved["reload"]["ok"] and not saved["setup_mode_exited"]
    preview = await http.request(
        "POST", "/api/agent/resolve", body={"agent": {"model_id": BROKEN}}
    )
    assert preview["yolo"] is True
    assert (
        preview["api_url"]
        == (await unavailable.info())["api_url"]
        == probe.provider.base_url
    )
    assert (await unavailable.chat("retry now")).data["result"] == "recovered"
    assert (await working.chat("after repair")).data["result"] == "still healthy"
    assert probe.requests.count(BROKEN) == 1 and probe.requests.count(HEALTHY) == 2
