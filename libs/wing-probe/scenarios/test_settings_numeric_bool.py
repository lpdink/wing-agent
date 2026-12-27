"""数字布尔值保存后，模型目录应反映重载后的实际能力。"""

import pytest

from wing_probe import Probe


@pytest.mark.asyncio
async def test_numeric_vision_boolean(probe: Probe) -> None:
    http = probe.driver_required.http
    view = await http.request("GET", "/api/settings/get")
    for number, enabled in ((1, True), (0, False)):
        values = view["values"]
        values["providers"][0]["models"][0]["capabilities"] = {"vision": number}
        result = await http.request(
            "POST",
            "/api/settings/set",
            body={"base": view["fingerprint"], "document": values},
        )
        assert result["ok"] is True, result["problems"]
        assert result["reload"]["ok"] is True, result["reload"]
        view = await http.request("GET", "/api/settings/get")
        assert view["problems"] == []
        saved = view["values"]["providers"][0]["models"][0]["capabilities"]
        # 设置文档保留提交的数字，模型目录反映重载后生效的布尔值。
        assert type(saved["vision"]) is int and saved["vision"] == number
        catalog = await http.get_models()
        model = catalog["providers"][0]["models"][0]
        assert model["capabilities"]["vision"] is enabled

    values = view["values"]
    values["providers"][0]["models"][0]["capabilities"]["vision"] = 2
    values.setdefault("memory", {})["index_history"] = 1
    rejected = await http.request(
        "POST",
        "/api/settings/set",
        body={"base": view["fingerprint"], "document": values},
    )
    assert rejected["ok"] is False
    assert rejected["reload"] is None
    assert {p["path"]: p["kind"] for p in rejected["problems"]} == {
        "providers[0].models[0].capabilities.vision": "invalid_value",
        "memory.index_history": "invalid_value",
    }
    unchanged = await http.request("GET", "/api/settings/get")
    assert unchanged["fingerprint"] == view["fingerprint"]
