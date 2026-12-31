"""Exercise first-run Chat Completions presets against a strict local upstream."""

from pathlib import Path
from typing import Any

import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer

from wing_probe import Probe, Turn
from wing_probe.provider import encode_turn_stream


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("host", "prefix", "model"),
    [
        ("api.openai.com", "/v1", "gpt-5-mini"),
        ("api.deepseek.com", "", "deepseek-flash"),
    ],
)
async def test_official_chat_preset(
    tmp_path: Path, host: str, prefix: str, model: str
) -> None:
    requests: list[dict[str, Any]] = []
    openai = host == "api.openai.com"
    expected: dict[str, Any] = {}

    async def completion(request: web.Request) -> web.Response:
        body = await request.json()
        requests.append(body)
        allowed = {"model", "messages", "tools", "stream", "stream_options"}
        options = {k: v for k, v in body.items() if k not in allowed}
        if request.host != host or not allowed.issubset(body) or options != expected:
            raise web.HTTPBadRequest(text=f"{request.host}: {options=}, {expected=}")
        if any(not isinstance(msg["content"], str) for msg in body["messages"]):
            raise web.HTTPBadRequest(text="expected plain text messages")
        response = encode_turn_stream(
            Turn.of(text="ready"),
            turn_index=0,
            model=model,
            completion_id="chatcmpl-probe",
            created=1,
        )
        return web.Response(body=response, content_type="text/event-stream")

    # HTTP proxy mode keeps the preset host and path while routing only to loopback.
    app = web.Application()
    app.router.add_post(prefix + "/chat/completions", completion)
    async with TestServer(app, host="127.0.0.1") as upstream:
        async with await Probe.start(
            tmp_path / "probe",
            models=[model],
            provider_extra={
                "base_url": f"http://{host}{prefix}",
                "explicit_cache_mode": openai,
                "max_retries": 0,
            },
            env_overrides={
                "http_proxy": str(upstream.make_url("/")),
                "no_proxy": "localhost,127.0.0.1",
            },
        ) as probe:
            session = await probe.session(model=model)
            if openai:
                expected["prompt_cache_key"] = session.session_id

            async def chat(text: str) -> None:
                count = len(requests)
                result = await session.chat(text)
                assert result.data["result"] == "ready", result.data
                assert len(requests) == count + 1
                sent = requests[-1]
                assert sent["model"] == model
                assert sent["stream"] and sent["stream_options"] == {
                    "include_usage": True
                }
                assert sent["tools"] and sent["messages"][-1]["content"] == text

            await chat("hello")
            http = probe.driver_required.http
            await http.update_session(session.session_id, thinking=False)
            assert (await session.info())["thinking"] is False
            if not openai:
                expected["thinking"] = {"type": "disabled"}
            await chat("off")

            await http.update_session(
                session.session_id, thinking=True, reasoning_effort="high"
            )
            assert (await session.info())["thinking"] is True
            expected["reasoning_effort"] = "high"
            if not openai:
                expected["thinking"] = {"type": "enabled"}
            await chat("high")

            # A boolean update leaves the previously requested effort in place.
            await http.update_session(session.session_id, thinking=False)
            if not openai:
                expected["thinking"] = {"type": "disabled"}
            await chat("off after high")
            assert not probe.check_invariants()
