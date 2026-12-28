"""A settings save must reach the same event decoder as session traffic."""

from datetime import datetime

import pytest

from wing_probe import Probe


@pytest.mark.probe_env(models=["probe/settings-wire"])
@pytest.mark.timeout(60)
@pytest.mark.asyncio
async def test_global_settings_change_has_event_metadata(probe: Probe) -> None:
    driver = probe.driver_required
    current = await driver.http.request("GET", "/api/settings/get")
    document = current["values"]
    document.setdefault("user_agent", {})["preset"] = "opencode"
    saved = await driver.http.request(
        "POST",
        "/api/settings/set",
        body={"base": current["fingerprint"], "document": document},
    )
    assert saved["ok"] and saved["changed"]
    event = await driver.timeline.wait_for(
        lambda event: event.type == "settings_changed", within=5
    )
    assert event is not None
    frame = event.data
    assert datetime.fromisoformat(frame["created_at"]).tzinfo is None
    assert isinstance(frame["request_id"], str) and frame["request_id"]
    assert "session_id" not in frame and "target" not in frame
    for key in ("changed", "restart_required", "fingerprint", "setup_mode_exited"):
        assert frame[key] == saved[key]
