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
        ("api.openai.com", "/v1", "gpt-4.1-mini"),
        ("api.deepseek.com", "", "deepseek-flash"),
    ],
)
async def test_official_chat_preset(
    tmp_path: Path, host: str, prefix: str, model: str
) -> None:
    requests: list[dict[str, Any]] = []

    async def completion(request: web.Request) -> web.Response:
        body = await request.json()
        requests.append(body)
        allowed = {"model", "messages", "tools", "stream", "stream_options"}
        if request.host != host or body.keys() != allowed:
            raise web.HTTPBadRequest(text=f"{request.host}: {sorted(body)}")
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
                "explicit_cache_mode": False,
                "max_retries": 0,
            },
            env_overrides={
                "http_proxy": str(upstream.make_url("/")),
                "no_proxy": "localhost,127.0.0.1",
            },
        ) as probe:
            session = await probe.session(model=model)
            result = await session.chat("hello")
            assert result.data["result"] == "ready", result.data
            (sent,) = requests
            assert sent["model"] == model
            assert sent["stream"] and sent["stream_options"] == {"include_usage": True}
            assert sent["tools"] and sent["messages"][-1]["content"] == "hello"
            assert not probe.check_invariants()
