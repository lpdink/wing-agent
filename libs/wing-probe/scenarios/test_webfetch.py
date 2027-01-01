"""Run the builtin through the real gateway with only a loopback HTTP proxy."""

from pathlib import Path

import pytest
from _sdk_helpers import results_of, schema_by_name
from aiohttp import web
from aiohttp.test_utils import TestServer

from wing_probe import Probe, ToolCall, Turn

MODEL = "probe/webfetch"
URL = "http://public.example/guide"


@pytest.mark.asyncio
async def test_webfetch_model_roundtrip_and_public_boundary(tmp_path: Path) -> None:
    seen = []

    async def article(request: web.Request) -> web.Response:
        seen.append(request.host)
        return web.Response(
            content_type="text/html",
            text="<nav>NOISE</nav><main><h1>指南</h1><p>见 <a href='/part'>第一节</a></p></main>",
        )

    app = web.Application()
    app.router.add_get("/guide", article)
    async with TestServer(app, host="127.0.0.1") as upstream:
        proxy = str(upstream.make_url("/"))
        async with await Probe.start(
            tmp_path / "probe",
            models=[MODEL],
            env_overrides={
                "http_proxy": proxy,
                "HTTP_PROXY": proxy,
                "NO_PROXY": "localhost,127.0.0.1",
            },
        ) as probe:
            probe.register(
                MODEL,
                Turn.of(
                    tool_calls=[
                        ToolCall("WebFetch", {"url": URL}, id="article"),
                        ToolCall("WebFetch", {"url": URL, "limit": 4}, id="excerpt"),
                        ToolCall(
                            "WebFetch", {"url": "http://127.0.0.1/guide"}, id="private"
                        ),
                    ]
                ),
                Turn.of(text="read"),
                Turn.of(tool_calls=[ToolCall("WebFetch", {"url": URL}, id="off")]),
                Turn.of(text="restricted"),
            )
            session = await probe.session(model=MODEL, tools=["WebFetch"])
            await session.chat("read the guide")
            schema = schema_by_name(probe, MODEL)["WebFetch"]["parameters"]
            assert schema["required"] == ["url"]
            results = results_of(session)
            assert results["article"]["tool_success"]
            content = results["article"]["tool_result"]
            assert "# 指南" in content and "NOISE" not in content
            assert "[第一节](http://public.example/part)" in content
            assert results["excerpt"]["tool_result"].endswith("\n# 指南")
            assert "next offset 4" in results["excerpt"]["tool_result"]
            assert not results["private"]["tool_success"]
            assert "public HTTP" in results["private"]["tool_result"]
            assert any(
                msg.get("content") == content
                for msg in probe.request(MODEL, 1).body["messages"]
            )
            restricted = await probe.session(model=MODEL, tools=["Read"])
            await restricted.chat("no web access")
            assert not results_of(restricted)["off"]["tool_success"]
            assert seen == ["public.example", "public.example"]
