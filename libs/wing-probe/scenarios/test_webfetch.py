"""Run the builtin through the real gateway with only a loopback HTTP proxy."""

from pathlib import Path

import pytest
from _sdk_helpers import results_of, schema_by_name
from aiohttp import web
from aiohttp.test_utils import TestServer

from wing_probe import Probe, ToolCall, Turn

MODEL = "probe/webfetch"
URL = "http://public.example/guide"


def proxy_env(proxy: str) -> dict[str, str]:
    return {
        "http_proxy": proxy,
        "HTTP_PROXY": proxy,
        "HTTPS_PROXY": proxy,
        "https_proxy": proxy,
        "NO_PROXY": "localhost,127.0.0.1",
        "no_proxy": "localhost,127.0.0.1",
    }


@pytest.mark.asyncio
async def test_webfetch_model_roundtrip_and_public_boundary(tmp_path: Path) -> None:
    seen = []

    async def article(request: web.Request) -> web.Response:
        seen.append(request.host)
        return web.Response(
            content_type="text/html",
            text="<nav>NOISE</nav><main><h1>指南</h1><p>见 <a href='/part'>第一节</a></p></main>",
        )

    served: set[str] = set()

    async def scripted(request: web.Request) -> web.Response:
        # The initial GET has a useful preview or an empty shell. Browser navigation fails.
        if request.path in served:
            raise web.HTTPForbidden()
        served.add(request.path)
        text = "静态正文" if request.path == "/preview" else "Loading..."
        return web.Response(
            content_type="text/html", text=f"<main>{text}</main><script></script>"
        )

    app = web.Application()
    app.router.add_get("/guide", article)
    app.router.add_get("/preview", scripted)
    app.router.add_get("/shell", scripted)
    async with TestServer(app, host="127.0.0.1") as upstream:
        proxy = str(upstream.make_url("/"))
        async with await Probe.start(
            tmp_path / "probe",
            models=[MODEL],
            env_overrides=proxy_env(proxy),
        ) as probe:
            probe.register(
                MODEL,
                Turn.of(
                    tool_calls=[
                        ToolCall("WebFetch", {"url": URL}, id="article"),
                        ToolCall(
                            "WebFetch",
                            {"url": "http://public.example/preview"},
                            id="preview",
                        ),
                        ToolCall(
                            "WebFetch",
                            {"url": "http://public.example/shell"},
                            id="shell",
                        ),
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
            assert "static only" not in content
            preview = results["preview"]
            assert preview["tool_success"]
            assert preview["tool_result"].startswith("[WebFetch static only: ")
            assert preview["tool_result"].endswith("\n静态正文")
            shell = results["shell"]
            assert not shell["tool_success"]
            assert (
                "loading" in shell["tool_result"] and "browser:" in shell["tool_result"]
            )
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


@pytest.mark.asyncio
async def test_webfetch_mobile_shares(tmp_path: Path) -> None:
    requests: list[tuple[str, str]] = []

    async def share(request: web.Request) -> web.Response:
        requests.append((request.path, request.headers["User-Agent"]))
        if request.path == "/o/share":
            raise web.HTTPFound("http://www.xiaohongshu.com/discovery/item/123")
        if request.path == "/discovery/item/123":
            html = (
                '<img id="normal_note_first_img" src="/photo.jpg">'
                '<div class="author-desc"><div class="author-desc-content">'
                "图文笔记</div></div><script></script>"
            )
        elif request.path == "/s/post":
            html = (
                '<h1>标题</h1><div class="rich_media_content" id="js_content" '
                'style="visibility:hidden;opacity:0;"><p>文章原文</p></div>'
            )
        elif request.path == "/s/blocked":
            raise web.HTTPFound("http://mp.weixin.qq.com/mp/wappoc_appmsgcaptcha")
        else:
            html = "<h2>环境异常</h2><p>去验证</p>"
        return web.Response(content_type="text/html", text=html)

    app = web.Application()
    app.router.add_get("/{path:.*}", share)
    async with TestServer(app, host="127.0.0.1") as upstream:
        proxy = str(upstream.make_url("/"))
        async with await Probe.start(
            tmp_path / "probe",
            models=[MODEL],
            env_overrides=proxy_env(proxy),
        ) as probe:
            urls = {
                "note": "http://xhslink.com/o/share",
                "post": "http://mp.weixin.qq.com/s/post",
                "blocked": "http://mp.weixin.qq.com/s/blocked",
            }
            probe.register(
                MODEL,
                Turn.of(
                    tool_calls=[
                        ToolCall("WebFetch", {"url": url}, id=key)
                        for key, url in urls.items()
                    ]
                ),
                Turn.of(text="done"),
            )
            session = await probe.session(model=MODEL, tools=["WebFetch"])
            await session.chat("read shared posts")
            results = results_of(session)
            assert results["note"]["tool_success"] and results["post"]["tool_success"]
            note = results["note"]["tool_result"]
            assert "图文笔记" in note and "http://www.xiaohongshu.com/photo.jpg" in note
            assert "static only" not in note
            assert "文章原文" in results["post"]["tool_result"]
            assert not results["blocked"]["tool_success"]
            assert "verification" in results["blocked"]["tool_result"]
            assert len(requests) == 5
            for path, ua in requests:
                assert "Wing-WebFetch/" in ua
                assert ("Mobile" in ua) == (path != "/mp/wappoc_appmsgcaptcha")
