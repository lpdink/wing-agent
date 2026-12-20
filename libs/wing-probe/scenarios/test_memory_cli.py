"""Use the built Rust memory commands with the isolated probe gateway."""

from __future__ import annotations

import asyncio
import json
import os
import re
import shlex
from pathlib import Path

import pytest

from wing_probe import DriverHttpError, Probe, ToolCall, Turn

MODEL = "probe/default"
pytestmark = [
    pytest.mark.asyncio,
    pytest.mark.skipif(
        "WING_BIN" not in os.environ,
        reason="WING_BIN must point to a built Rust wing CLI",
    ),
]


async def _memory(
    probe: Probe,
    *args: str,
    content: str | None = None,
) -> tuple[int, str, str]:
    env = probe.env.env_vars()
    env.pop("WING_SESSION_ID", None)
    env["LLVM_PROFILE_FILE"] = str(probe.workspace / "wing-cli-%p.profraw")
    cli = Path(os.environ["WING_BIN"]).resolve(strict=True)
    process = await asyncio.create_subprocess_exec(
        str(cli),
        "memory",
        *args,
        "--json",
        cwd=probe.workspace,
        env=env,
        stdin=asyncio.subprocess.DEVNULL
        if content is None
        else asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )
    try:
        async with asyncio.timeout(15):
            stdout, stderr = await process.communicate(
                None if content is None else content.encode()
            )
    finally:
        if process.returncode is None:
            process.kill()
            await process.wait()
    assert process.returncode is not None
    return process.returncode, stdout.decode(), stderr.decode()


async def test_memory_cli_doctor_and_repair_require_explicit_confirmation(
    probe: Probe,
) -> None:
    original = probe.env.config_path.read_text(encoding="utf-8")
    probe.env.config_text = f"{original}\nmemory:\n  index_history: true\n"
    await probe.restart_gateway()
    config = probe.env.config_path.read_text(encoding="utf-8")
    config = re.sub(r"(?m)^(  port: )\d+$", rf"\g<1>{probe.env.port}", config, count=1)
    probe.env.config_path.write_text(config, encoding="utf-8")
    probe.register(MODEL, Turn.of(text="CLI doctor response."))
    token = "--cli-doctor-token"
    session = await probe.session()
    await session.chat(token)
    http = probe.driver_required.http
    async with asyncio.timeout(45):
        while True:
            page = await http.request(
                "POST", "/api/memory/search", body={"text": token, "sources": ["trace"]}
            )
            if page["items"]:
                break
            await asyncio.sleep(0.2)
    status = await http.request(
        "GET", f"/api/memory/status?source=trace&session_id={session.session_id}"
    )
    root = status["items"][0]["history_root"]
    code, stdout, stderr = await _memory(
        probe, "doctor", "--source", "trace", "--session-id", session.session_id
    )
    assert code == 0, stderr
    doctor = json.loads(stdout)
    assert doctor["items"][0]["session_id"] == session.session_id

    repair_args = (
        "repair",
        "trace",
        "--session-id",
        session.session_id,
        "--history-root",
        root,
    )
    code, stdout, stderr = await _memory(probe, *repair_args)
    assert code != 0 and "confirmation required" in stderr
    dry_run = json.loads(stdout)
    assert dry_run["requires_confirmation"] and not dry_run["executed"]
    code, stdout, stderr = await _memory(probe, *repair_args, "--confirm")
    assert code == 0, stderr
    confirmed = json.loads(stdout)
    assert confirmed["executed"] and confirmed["queued"]


async def test_memory_cli_cross_session_lifecycle_and_service_page_size(
    probe: Probe,
) -> None:
    cli = Path(os.environ["WING_BIN"]).resolve(strict=True)
    summary = "Archive fixture from a tool batch"
    original = "first line\n  originalcliword\n"
    create = shlex.join(
        [str(cli), "memory", "create", "--summary", summary, "--content", "-", "--json"]
    )
    profile = shlex.quote(str(probe.workspace / "wing-cli-%p.profraw"))
    command = f"cd / && printf %s {shlex.quote(original)} | LLVM_PROFILE_FILE={profile} {create}"
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall("Bash", {"command": command}, id="create-note")]),
        Turn.of(text="Note recorded."),
    )
    writer = await probe.session(tools=["Bash"], yolo=True)
    assert (await writer.chat("Record the note.")).data["subtype"] == "success"
    (event,) = writer.watch.events(
        "tool_call_result", where={"tool_call_id": "create-note"}
    )
    assert event.data["tool_success"] is True, event.data
    created = json.loads(event.data["tool_result"].split("\n", 1)[1])
    assert type(created["id"]) is int and created["id"] > 0, created
    assert created["source"] == "explicit", created
    assert created["session_id"] == writer.session_id, created
    assert created["workspace"] == str(probe.workspace), created
    assert created["model_name"] == MODEL, created

    http = probe.driver_required.http
    id_text = str(created["id"])
    path = f"/api/memory/{id_text}"
    assert await http.request("GET", path) == {
        **created,
        "summary": summary,
        "content": original,
    }

    filters = ["--session-id", writer.session_id, "--workspace", str(probe.workspace)]
    code, stdout, stderr = await _memory(probe, "list", *filters, "--limit", "100")
    assert code == 0, stderr
    assert json.loads(stdout) == {"items": [{**created, "summary": summary}]}
    with pytest.raises(DriverHttpError) as invalid_limit:
        await http.request("POST", "/api/memory/list", body={"limit": 101})
    assert invalid_limit.value.status == 400
    code, stdout, stderr = await _memory(probe, "list", "--limit", "101")
    assert code == 1 and stdout == "", (code, stdout, stderr)
    assert invalid_limit.value.call.response["detail"] in stderr, stderr

    changed = "first correction\n  revisedcliword\n"
    code, stdout, stderr = await _memory(
        probe, "update", id_text, "--content", "-", content=changed
    )
    assert code == 0, stderr
    updated = json.loads(stdout)
    assert updated == {**created, "updated_at": updated["updated_at"]}
    code, stdout, stderr = await _memory(probe, "get", id_text)
    assert code == 0, stderr
    assert json.loads(stdout) == {**updated, "summary": summary, "content": changed}
    for term, expected in (
        ("originalcliword", []),
        ("revisedcliword", [{**updated, "summary": summary}]),
    ):
        code, stdout, stderr = await _memory(probe, "search", term, *filters)
        assert code == 0, stderr
        assert json.loads(stdout) == {"items": expected}

    code, stdout, stderr = await _memory(probe, "delete", id_text)
    assert code == 0, stderr
    assert json.loads(stdout) == {"id": created["id"]}
    with pytest.raises(DriverHttpError) as missing:
        await http.request("GET", path)
    assert missing.value.status == 404
