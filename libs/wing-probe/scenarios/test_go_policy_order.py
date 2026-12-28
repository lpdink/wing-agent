"""Provider schema order survives settings reads, edits and reloads."""

from __future__ import annotations

import json

import pytest
import yaml

from wing_probe import Probe, ToolCall, Turn, Usage

MODEL = "probe/policy-order"
pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]


async def test_provider_schema_order_through_editor_and_reload(probe: Probe) -> None:
    path = probe.env.config_path
    config = yaml.safe_load(path.read_bytes())
    provider = config["providers"][0]
    provider["api_key"] = "order-fixture-secret"
    properties = {"z": {"enum": [3, 2, 1]}, "a": {"type": "string"}}
    provider["extra_body"] = {
        "schema": {"properties": properties},
        "copies": [properties],
    }
    config["future"] = {"shared": properties}
    probe.env.config_text = yaml.safe_dump(config, sort_keys=False)
    await probe.restart_gateway()
    http = probe.driver_required.http
    probe.register(
        MODEL,
        *(
            Turn.of(
                text=str(i),
                usage=Usage(prompt_tokens=1000 + i * 100, completion_tokens=1),
            )
            for i in range(4)
        ),
    )
    session = await probe.session(model=MODEL)

    async def check(index: int, order: list[str]) -> None:
        assert (await session.chat(f"schema {index}")).data["result"] == str(index)
        request = probe.last_request(MODEL)
        assert request.headers["authorization"] == "Bearer order-fixture-secret"
        assert list(request.body["schema"]["properties"]) == order
        assert list(request.body["copies"][0]) == ["z", "a"]
        assert request.body["copies"][0]["z"]["enum"] == [3, 2, 1]
        view = await http.request("GET", "/api/settings/get")
        assert (
            "order-fixture-secret" not in json.dumps(view)
            and "future" not in view["values"]
        )
        opts = view["values"]["providers"][0]["extra_body"]
        assert list(opts["schema"]["properties"]) == order
        assert list(opts["copies"][0]) == ["z", "a"]

    await check(0, ["z", "a"])
    view = await http.request("GET", "/api/settings/get")
    view["values"]["steer"] = not view["values"].get("steer", False)
    receipt = await http.request(
        "POST",
        "/api/settings/set",
        body={"document": view["values"], "base": view["fingerprint"]},
    )
    assert receipt["ok"] and receipt["reload"]["ok"] and receipt["changed"] == ["steer"]
    saved = yaml.safe_load(path.read_bytes())
    options = saved["providers"][0]["extra_body"]
    assert (
        options["schema"]["properties"]
        is options["copies"][0]
        is saved["future"]["shared"]
    )
    await check(1, ["z", "a"])

    view = await http.request("GET", "/api/settings/get")
    schema = view["values"]["providers"][0]["extra_body"]["schema"]
    schema["properties"] = {"a": properties["a"], "z": properties["z"]}
    receipt = await http.request(
        "POST",
        "/api/settings/set",
        body={"document": view["values"], "base": view["fingerprint"]},
    )
    assert receipt["ok"] and receipt["reload"]["ok"]
    assert receipt["changed"] == ["providers[0].extra_body"]
    await check(2, ["a", "z"])
    live = session.watch.events("llm_call_metrics")[-1].data
    assert (
        live["cache_verdict"] == "prefix_broken"
        and live["cache_diverged"] == "system:wire"
    )
    assert (await http.request("POST", "/api/system/reload"))["ok"]
    await check(3, ["a", "z"])
    saved = yaml.safe_load(path.read_bytes())
    options = saved["providers"][0]["extra_body"]
    assert saved["future"]["shared"] == properties
    assert options["copies"][0] is saved["future"]["shared"]
    assert options["schema"]["properties"] is not saved["future"]["shared"]


async def test_inexact_base60_yolo_rejected_on_reload(probe: Probe) -> None:
    path = probe.env.config_path
    config = yaml.safe_load(path.read_bytes())
    config["yolo"] = "permission-token"
    original = yaml.safe_dump(config, sort_keys=False)
    http = probe.driver_required.http
    for number in ["0:01.00000000000000001", "!!float '0:00.99999999999999999'"]:
        path.write_text(original.replace("permission-token", number), encoding="utf-8")
        assert not (await http.request("POST", "/api/system/reload"))["ok"]
        current = await http.request("GET", "/api/settings/get")
        assert [problem["path"] for problem in current["problems"]] == ["yolo"]
        assert (await http.request("POST", "/api/agent/resolve", body={"agent": {}}))[
            "yolo"
        ] is False
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall("Bash", {"command": "printf unsafe > denied"})]),
        Turn.of(text="declined"),
        Turn.of(tool_calls=[ToolCall("Bash", {"command": "printf exact > approved"})]),
        Turn.of(text="approved"),
    )
    session = await probe.session(model=MODEL, tools=["Bash"])
    await session.send("check retained permissions")
    ask = await session.watch.expect("ask", within=15)
    await session.answer(ask, "n")
    assert (await session.watch.expect("turn_result", within=15)).data[
        "result"
    ] == "declined"
    probe.files.assert_missing("denied")

    path.write_text(
        original.replace("permission-token", "!!float '0:01.00'"), encoding="utf-8"
    )
    assert (await http.request("POST", "/api/system/reload"))["ok"]
    assert (await http.request("POST", "/api/agent/resolve", body={"agent": {}}))[
        "yolo"
    ] is True
    fresh = await probe.session(model=MODEL, tools=["Bash"])
    assert (await fresh.chat("use precise setting", within=15)).data[
        "result"
    ] == "approved"
    fresh.watch.assert_never("ask")
    probe.files.assert_content("approved", equals="exact")
