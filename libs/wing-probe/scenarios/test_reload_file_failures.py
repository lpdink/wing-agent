"""Live settings and command recovery when files become unreadable."""

import re

import pytest
import yaml
from _log_helpers import wait_for_log

from wing_probe import DriverHttp, DriverHttpError, Probe, Turn
from wing_probe.env import candidate_gateway_binaries, config_fingerprint

MODEL = "probe/reload-files"


async def _save(http: DriverHttp, view: dict) -> dict:
    return await http.request(
        "POST",
        "/api/settings/set",
        body={"base": view["fingerprint"], "document": view["values"]},
    )


async def _assert_read_failure(probe: Probe, endpoint: str, previous: str) -> None:
    http = probe.driver_required.http
    binary = probe.env.gateway_bin
    assert binary is not None
    path = f"/api/settings/{endpoint}"
    headers = {"Connection": "close"}
    # Known divergence (#496): Python read_document lets IsADirectoryError escape.
    if any(binary == candidate.resolve() for candidate in candidate_gateway_binaries()):
        with pytest.raises(DriverHttpError) as failure:
            await http.request("GET", path, headers=headers)
        assert failure.value.status == 500
        assert failure.value.call.text == "Internal Server Error"
        return

    result = await http.request("GET", path, headers=headers)
    call = http.last_call(path=path)
    assert call is not None and call.status == 200
    assert not result["setup_mode"] and result["fingerprint"] != previous
    (problem,) = result["problems"]
    assert problem["path"] is None and problem["kind"] == "invalid_value"
    assert "config.yaml" in problem["message"]
    if endpoint == "get":
        assert result["values"] == {} and result["secrets"] == {}
    else:
        assert not result["valid"]


@pytest.mark.probe_env(
    models=[MODEL], provider_extra={"extra_body": {"probe_revision": "live"}}
)
@pytest.mark.asyncio
async def test_config_read_failure_preserves_live_session_and_pending_edit(
    probe: Probe,
) -> None:
    probe.register(MODEL, Turn.of(text="still running"), Turn.of(text="updated"))
    http = probe.driver_required.http
    path = probe.env.config_path
    backup = path.with_suffix(".yaml.bak")
    original = path.read_bytes()
    view = await http.request("GET", "/api/settings/get")
    assert view["fingerprint"] == config_fingerprint(path)
    view["values"]["providers"][0]["extra_body"] = {"probe_revision": "edited"}
    session = await probe.session(model=MODEL)

    displaced = path.rename(path.with_suffix(".saved"))
    try:
        path.mkdir()
        for endpoint in ("get", "status"):
            await _assert_read_failure(probe, endpoint, view["fingerprint"])
        failed = await http.reload()
        assert not failed["ok"]
        (item,) = failed["results"]
        assert item["name"] == "config.yaml" and not item["ok"] and item["detail"]
        with pytest.raises(DriverHttpError) as failure:
            await _save(http, view)
        assert failure.value.status == 500 and "config.yaml" in failure.value.call.text
        assert path.is_dir() and not backup.exists()
        await session.chat("during outage")
        assert probe.request(MODEL, 0).body["probe_revision"] == "live"
    finally:
        if path.is_dir():
            path.rmdir()
        displaced.rename(path)

    restored = await http.request("GET", "/api/settings/status")
    assert restored["valid"] and restored["fingerprint"] == view["fingerprint"]
    saved = await _save(http, view)
    assert saved["ok"] and saved["reload"]["ok"], saved
    assert backup.read_bytes() == original
    assert saved["fingerprint"] != view["fingerprint"]
    reread = await http.request("GET", "/api/settings/get")
    assert reread["fingerprint"] == saved["fingerprint"] == config_fingerprint(path)
    provider = yaml.safe_load(path.read_bytes())["providers"][0]
    assert (
        provider["extra_body"]
        == reread["values"]["providers"][0]["extra_body"]
        == {"probe_revision": "edited"}
    )
    await session.chat("after repair")
    assert probe.request(MODEL, 1).body["probe_revision"] == "edited"


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
async def test_invalid_override_cannot_steal_alias_and_repair_restores_expansion(
    probe: Probe,
) -> None:
    probe.register(
        MODEL, Turn.of(text="base"), Turn.of(text="literal"), Turn.of(text="team")
    )
    http = probe.driver_required.http
    base = probe.env.root / "base.md"
    override = probe.env.root / "override.md"
    base.write_text(
        "---\nname: review\naliases: [rv]\n---\nBase review", encoding="utf-8"
    )
    view = await http.request("GET", "/api/settings/get")
    view["values"]["commands"]["paths"] = [base.name, override.name]
    view["values"]["log"]["level"] = "CRITICAL"
    saved = await _save(http, view)
    assert saved["ok"] and saved["reload"]["ok"], saved
    session = await probe.session(model=MODEL)

    override.write_text(
        "---\nname: []\naliases: [rv]\n---\nTeam review", encoding="utf-8"
    )
    assert (await http.reload())["ok"]
    listed = await http.request("GET", "/api/commands")
    assert [(c["name"], c["aliases"]) for c in listed["commands"]] == [
        ("review", ["rv"])
    ]
    await session.chat("/rv")
    assert probe.context(MODEL, 0).messages[-1].content == "Base review"
    warning = re.compile(r" - WARNING - .*override\.md")
    # CRITICAL suppresses the console warning. The daily log always accepts DEBUG
    # and above, and both gateways check the console filter before writing it.
    await wait_for_log(probe, warning)
    assert not warning.search(
        probe.env.log_path.read_text(encoding="utf-8", errors="replace")
    )

    valid = b"---\nname: team\naliases: [rv]\n---\nTeam review"
    override.write_bytes(valid)
    view = await http.request("GET", "/api/settings/get")
    view["values"]["log"]["level"] = "WARNING"
    repaired = await _save(http, view)
    assert repaired["ok"] and repaired["reload"]["ok"], repaired
    listed = await http.request("GET", "/api/commands")
    assert {c["name"]: c["aliases"] for c in listed["commands"]} == {
        "review": [],
        "team": ["rv"],
    }

    # A registered file may become unreadable between discovery and invocation.
    offset = probe.env.log_path.stat().st_size
    mode = override.stat().st_mode
    try:
        override.chmod(0)
        try:
            override.read_bytes()
        except PermissionError:
            pass
        else:
            # Some filesystems still allow reads. Force a decoding failure instead.
            override.chmod(mode)
            override.write_bytes(b"\xff")
        await session.chat("/rv keep this")
        assert probe.context(MODEL, 1).messages[-1].content == "/rv keep this"
        await wait_for_log(
            probe,
            re.compile(r" - (?:WARNING|ERROR) - .*override\.md"),
            console=True,
            offset=offset,
        )
    finally:
        override.chmod(mode)
        override.write_bytes(valid)
    await session.chat("/rv")
    assert probe.context(MODEL, 2).messages[-1].content == "Team review"
