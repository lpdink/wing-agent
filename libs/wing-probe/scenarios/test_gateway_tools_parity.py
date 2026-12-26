"""Public tool contracts shared by the Python and Go gateways."""

from __future__ import annotations

import re
from pathlib import Path

import httpx
import pytest
from _probe_media_images import media_dir, object_names, png, sha256
from _sdk_helpers import client_for, host_running, schema_by_name
from wing_sdk import ToolHost
from wing_sdk.schema import RemoteToolSpec, ToolParam

from wing_probe import DriverHttpError, Probe, ToolCall, Turn

MODEL = "probe/tools-public-contract"
VISION = "probe/tools-edge-default"


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
async def test_sdk_required_overrides_and_empty_feedback_id(probe: Probe) -> None:
    async def actual_tool(**arguments: str) -> str:
        return arguments["fallback"]

    spec = RemoteToolSpec(
        name="RequiredContract",
        params=[
            ToolParam("optional_without_default", required=False),
            ToolParam("fallback", default="declared default", required=True),
            ToolParam("inferred_required"),
            ToolParam("inferred_optional", default="other default"),
        ],
    )
    host = ToolHost("tools-contract-host", probe.env.gateway_url)
    host.register_spec(spec, actual_tool)
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[
                ToolCall(
                    spec.name,
                    {"fallback": "ran", "inferred_required": "provided"},
                    id="required-call",
                )
            ]
        ),
        Turn.of(text="checked"),
    )
    async with host_running(host), client_for(probe) as sdk:
        session = await probe.session(
            model=MODEL, tools=[f"{host.client_id}.{spec.name}"]
        )
        with pytest.raises(httpx.HTTPStatusError) as rejected:
            await sdk.send_message(
                session.session_id, "must not enqueue", tool_call_id=""
            )
        assert rejected.value.response.status_code == 400
        assert not probe.requests_for(MODEL)
        await session.chat("check required parameter schema")
        assert schema_by_name(probe, MODEL)[spec.name] == {
            "name": spec.name,
            "description": "",
            "parameters": {
                "type": "object",
                "properties": {
                    "optional_without_default": {"type": "string"},
                    "fallback": {"type": "string", "default": "declared default"},
                    "inferred_required": {"type": "string"},
                    "inferred_optional": {"type": "string", "default": "other default"},
                },
                "required": ["fallback", "inferred_required"],
            },
        }
        (result,) = session.watch.events(
            "tool_call_result", where={"tool_call_id": "required-call"}
        )
        assert result.data["tool_success"] is True
        assert result.data["tool_result"] == "ran"
        assert "must not enqueue" not in str(session.history.messages())


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
async def test_bash_stream_spills_keep_unicode_and_execution_origin(
    probe: Probe,
) -> None:
    stdout, stderr = "前" * 101_001, "後" * 101_003
    (probe.workspace / "stdout.txt").write_text(stdout, encoding="utf-8")
    (probe.workspace / "stderr.txt").write_text(stderr, encoding="utf-8")
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[
                ToolCall(
                    "Bash",
                    {"command": "cat stdout.txt; cat stderr.txt >&2"},
                    id="streams",
                ),
                ToolCall(
                    "Bash",
                    {
                        "command": 'printf \'%s\\n\' "$WING_SESSION_ID" "$WING_MODEL_NAME" "$WING_WORKSPACE" "$(pwd -P)"'
                    },
                    id="origin",
                ),
            ]
        ),
        Turn.of(text="checked"),
    )
    session = await probe.session(model=MODEL, yolo=True)
    await session.chat("check separate Bash streams")
    (streams,) = session.watch.events(
        "tool_call_result", where={"tool_call_id": "streams"}
    )
    assert streams.data["tool_success"] is True
    assert "[stderr] " in streams.data["tool_result"]
    matches = re.findall(
        r"original length: (\d+) chars, full result saved to: (.+?\.txt)\. Use Read tool",
        streams.data["tool_result"],
    )
    assert [int(length) for length, _ in matches] == [len(stdout), len(stderr)]
    assert [Path(path).read_text(encoding="utf-8") for _, path in matches] == [
        stdout,
        stderr,
    ]
    (origin,) = session.watch.events(
        "tool_call_result", where={"tool_call_id": "origin"}
    )
    assert origin.data["tool_success"] is True
    assert origin.data["tool_result"].splitlines()[1:] == [
        session.session_id,
        MODEL,
        str(probe.workspace.resolve()),
        str(probe.workspace.resolve()),
    ]


@pytest.mark.probe_env(models=[{"name": VISION, "capabilities": {"vision": True}}])
@pytest.mark.asyncio
async def test_upload_default_image_edge_has_no_write_on_rejection(
    probe: Probe,
) -> None:
    session = await probe.session(model=VISION)
    http = probe.driver_required.http
    with pytest.raises(DriverHttpError) as rejected:
        await http.upload_media(session.session_id, png(1, 8001), name="over.png")
    assert rejected.value.status == 400
    assert rejected.value.call.response["detail"] == (
        "image too large in pixels: 1x8001 exceeds the 8000 px long-edge limit "
        "(config images.max_edge)"
    )
    assert not media_dir(probe, session.session_id).exists()
    data = png(1, 8000)
    accepted = await http.upload_media(session.session_id, data, name="edge.png")
    assert (accepted["media"]["width"], accepted["media"]["height"]) == (1, 8000)
    assert object_names(probe, session.session_id) == [sha256(data)]
