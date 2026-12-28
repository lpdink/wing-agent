"""A full-document save must never round an unrelated provider option."""

from __future__ import annotations

import asyncio
import json
import os
import pty
import subprocess
import termios
from pathlib import Path

import pytest
import yaml

from wing_probe import Probe, Turn


@pytest.mark.asyncio
async def test_settings_editors_reject_lossy_documents_before_saving(
    probe: Probe,
) -> None:
    cli = Path(os.environ["WING_BIN"]).resolve(strict=True)
    env = probe.env.env_vars()
    env["WING_GATEWAY_CMD"] = str(probe.env.root / "no-autostart")
    path = probe.env.config_path
    document = yaml.safe_load(path.read_bytes())
    document["providers"][0]["extra_body"] = {"options": ["private-text", ["TOKEN"]]}
    template = yaml.safe_dump(document, sort_keys=False)

    async def wing(
        *args: str, tty: int | None = None
    ) -> subprocess.CompletedProcess[str]:
        return await asyncio.to_thread(
            lambda: subprocess.run(
                [cli, *args],
                cwd=probe.workspace,
                env=env,
                stdin=tty if tty is not None else subprocess.DEVNULL,
                stdout=tty if tty is not None else subprocess.PIPE,
                stderr=subprocess.PIPE,
                start_new_session=True,
                text=True,
                timeout=15,
            )
        )

    for token in (
        "0.12345678901234567890123456789",
        "1.0e-500",
        "18446744073709551617",
        '{"$serde_json::private::Number": "1"}',
        '{"$serde_json::private::RawValue": "true"}',
    ):
        original = template.replace("TOKEN", token).encode()
        path.write_bytes(original)
        for args in [
            ("set", "steer", "off"),
            ("set", "steer", "off", "--force"),
            ("get", "providers[0].extra_body", "--json"),
        ]:
            result = await wing("config", *args)
            assert result.returncode == 1 and not result.stdout, result
            assert (
                "直接编辑 config.yaml" in result.stderr
                and "private-" not in result.stderr
            )
            assert path.read_bytes() == original
            assert not path.with_suffix(".yaml.bak").exists()

    # A repairable boolean must not exempt a lossy number elsewhere in the document.
    invalid = (
        template.replace("yolo: false", "yolo: 1.00000000000000001")
        .replace("TOKEN", "1.0e-500")
        .encode()
    )
    path.write_bytes(invalid)
    state = await probe.driver_required.http.request("GET", "/api/settings/get")
    assert [p["path"] for p in state["problems"]] == ["yolo"]
    result = await wing("config", "set", "yolo", "false")
    assert result.returncode == 1 and "直接编辑 config.yaml" in result.stderr
    master, slave = pty.openpty()
    try:
        termios.tcsetwinsize(slave, (40, 120))
        result = await wing("tui", tty=slave)
        assert result.returncode != 0 and "直接编辑 config.yaml" in result.stderr, (
            result
        )
    finally:
        os.close(master)
        os.close(slave)
    assert path.read_bytes() == invalid
    assert not path.with_suffix(".yaml.bak").exists()

    # Exercise a real successful save and the resulting provider request.
    options = [
        0.125,
        0.1,
        9007199254740993,
        "1.0e-500",
        '"$serde_json::private::RawValue"',
    ]
    document["providers"][0]["extra_body"] = {"options": options}
    path.write_text(yaml.safe_dump(document, sort_keys=False), encoding="utf-8")
    result = await wing("config", "set", "steer", "off", "--json")
    assert result.returncode == 0, result
    assert json.loads(result.stdout)["response"]["changed"] == ["steer"]
    assert yaml.safe_load(path.read_bytes()) == document | {"steer": False}
    probe.register(probe.env.model, Turn.of(text="done"))
    session = await probe.session()
    assert (await session.chat("check options", within=15)).data["result"] == "done"
    assert probe.last_request().body["options"] == options
