"""A tool host can correct a rejected result on its existing socket."""

import asyncio
import json

import pytest
from websockets.asyncio.client import connect

from wing_probe import DriverHttpError, Probe, ToolCall, Turn, ws_url

MODEL = "probe/tool-result-retry"


@pytest.mark.asyncio
@pytest.mark.probe_env(models=[MODEL])
async def test_tool_result_retry_finishes_original_call(probe: Probe) -> None:
    http = probe.driver_required.http
    host = "local-notes"
    url = f"{ws_url(probe.env.gateway_url)}?client_id={host}"
    args = {"lines": ["one", "two"]}
    probe.register(
        MODEL, Turn.of(tool_calls=[ToolCall("Join", args)]), Turn.of(text="complete")
    )
    async with connect(url, proxy=None) as ws, asyncio.timeout(20):
        assert json.loads(await ws.recv())["client_id"] == host
        param = {"name": "lines", "type": "array", "required": True}

        async def register(items: str) -> dict:
            return await http.request(
                "POST",
                "/api/tools/register",
                headers={"X-Client-Id": host},
                body={
                    "tools": [{"name": "Join", "params": [param | {"items": items}]}]
                },
            )

        with pytest.raises(DriverHttpError) as bad_schema:
            await register("text")
        assert bad_schema.value.status == 422
        ref = f"{host}.Join"
        assert (await register("string"))["registered"] == [ref]
        session = await probe.session(model=MODEL, tools=[ref], yolo=True)
        await session.send("join the lines")
        call = json.loads(await ws.recv())
        assert call["type"] == "tool_call_request" and call["name"] == "Join"
        assert call["arguments"] == args
        reply = {"type": "tool_call_result", "call_id": call["call_id"]}
        await ws.send(json.dumps(reply | {"result": None}))
        rejected = json.loads(await ws.recv())
        assert rejected["type"] == "error" and "result" in rejected["message"]
        await ws.send(json.dumps(reply | {"result": "one two"}))
        result = await session.watch.expect("tool_call_result")
        assert result.data["tool_success"] is True
        assert result.data["tool_result"] == "one two"
        assert (await session.watch.expect("turn_result")).data["result"] == "complete"
        assert len(session.watch.events("tool_call_result")) == 1
