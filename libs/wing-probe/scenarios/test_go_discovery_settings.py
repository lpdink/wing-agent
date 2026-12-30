"""Verify what the Rust configuration editor sends to a running gateway."""

from __future__ import annotations

import asyncio
import json
import os
import subprocess
from pathlib import Path

import pytest
import yaml

from wing_probe import Probe, Turn


@pytest.mark.asyncio
async def test_cli_settings_preserve_inactive_keys_and_reject_rounded_yolo(
    probe: Probe,
) -> None:
    cli = Path(os.environ["WING_BIN"]).resolve(strict=True)
    env = probe.env.env_vars()
    env["WING_GATEWAY_CMD"] = str(probe.env.root / "no-autostart")
    path = probe.env.config_path
    document = yaml.safe_load(path.read_text(encoding="utf-8"))
    document.update(
        hooks=["private-old-hook"],
        safe_command_patterns=["private-old-pattern"],
        future={"private-extra": [None, "on", 9007199254740993]},
        yolo=False,
    )
    document["providers"][0]["extra_body"] = {"large_id": 9007199254740993}
    original = yaml.safe_dump(document, sort_keys=False)
    path.write_text(original, encoding="utf-8")

    async def wing(*args: str, success: bool = True) -> str:
        result = await asyncio.to_thread(
            lambda: subprocess.run(
                [cli, *args],
                env=env,
                cwd=probe.workspace,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=15,
            )
        )
        assert "private-" not in result.stdout + result.stderr
        assert (result.returncode == 0) == success, result
        return result.stdout + result.stderr

    def assert_no_retired_warning(text: str) -> None:
        assert "已失效" not in text
        assert "safe_command_patterns" not in text and "hooks" not in text

    assert_no_retired_warning(await wing("reload"))
    rejected = await wing("config", "set", "yolo", "--json-value", "0.5", success=False)
    assert_no_retired_warning(rejected)
    assert path.read_text(encoding="utf-8") == original
    for field, number in [
        ("yolo", "1.00000000000000001"),
        ("agents[0].yolo", "0.99999999999999999"),
    ]:
        await wing("config", "set", field, "--json-value", number, success=False)
        assert path.read_text(encoding="utf-8") == original

    document["agents"][0]["yolo"] = "almost-one"
    invalid = yaml.safe_dump(document, sort_keys=False).replace(
        "almost-one", "1.00000000000000001"
    )
    path.write_text(invalid, encoding="utf-8")
    message = await wing("config", "set", "steer", "off", "--force", success=False)
    assert "agents[0].yolo" in message
    assert path.read_text(encoding="utf-8") == invalid
    assert_no_retired_warning(await wing("config", "set", "agents[0].yolo", "false"))
    document["agents"][0]["yolo"] = False
    receipt = json.loads(await wing("config", "set", "steer", "off", "--json"))
    assert receipt["ok"] and receipt["response"]["changed"] == ["steer"]
    assert receipt["response"]["warnings"] == []
    assert_no_retired_warning(json.dumps(receipt, ensure_ascii=False))
    assert yaml.safe_load(path.read_text(encoding="utf-8")) == document | {
        "steer": False
    }
    assert_no_retired_warning(await wing("reload"))
    probe.register(probe.env.model, Turn.of(text="settings saved"))
    session = await probe.session()
    assert (await session.chat("check", within=15)).data["result"] == "settings saved"
    assert probe.last_request().body["large_id"] == 9007199254740993
