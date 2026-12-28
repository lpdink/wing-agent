"""Model call facts, live provider preview, and independent background compaction."""

from __future__ import annotations

import asyncio
from typing import Any

import pytest
import yaml

from _compact_metrics import register_compaction_script
from wing_probe import Probe, ScriptedHTTPError, ToolCall, Turn, Usage, wait_pending

MODEL = "probe/provider-join"


@pytest.mark.probe_env(
    models=[MODEL],
    provider_extra={
        "extra_body": {"enable_thinking": True},
        "reasoning_effort": "low",
    },
)
@pytest.mark.asyncio
async def test_preview_keeps_the_live_provider_when_reload_fails(probe: Probe) -> None:
    probe.register(MODEL, Turn.of(text="first"), Turn.of(text="still serving"))
    session = await probe.session(model=MODEL)
    assert (await session.chat("bind provider")).data["result"] == "first"
    http = probe.driver_required.http
    path = "/api/agent/resolve"
    before = await http.request("POST", path, body={})
    assert before["api_url"] == probe.provider.base_url
    assert before["thinking"] is True
    assert before["reasoning_effort"] == "low"

    config_path = probe.env.config_path
    config = yaml.safe_load(config_path.read_text(encoding="utf-8"))
    upstream = config["providers"][0]
    upstream.update(
        base_url="http://[::1",
        extra_body={"enable_thinking": False},
        reasoning_effort="high",
    )
    config_path.write_text(yaml.safe_dump(config), encoding="utf-8")

    reload = await http.reload()
    assert reload["ok"] is False
    assert (
        next(row for row in reload["results"] if row["name"] == "provider")["ok"]
        is False
    )
    current = await http.request("POST", path, body={})
    assert current == before
    override = await http.request(
        "POST", path, body={"thinking": False, "agent": {"effort": "xhigh"}}
    )
    assert override == current | {"thinking": False, "reasoning_effort": "xhigh"}
    assert (await session.chat("reuse existing connection options")).data[
        "result"
    ] == "still serving"
    latest = probe.requests.last(MODEL).body
    assert latest["enable_thinking"] is True and latest["reasoning_effort"] == "low"
    assert probe.requests.count(MODEL) == 2


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
async def test_assistant_history_records_model_and_workspace(probe: Probe) -> None:
    (probe.workspace / "sample.txt").write_text("original content", encoding="utf-8")
    new_workspace = probe.workspace / "next"
    new_workspace.mkdir()
    (new_workspace / "sample.txt").write_text("updated content", encoding="utf-8")
    probe.register(
        MODEL,
        Turn.of(
            text="before the workspace switch",
            tool_calls=[ToolCall("Read", {"path": "sample.txt"})],
        ),
        Turn.of(text="with usage", usage=Usage(prompt_tokens=12, completion_tokens=2)),
        Turn.of(text="first second", chunk=5, delay=1),
    )
    session = await probe.session(model=MODEL, tools=["Read"])
    with probe.provider.hold_first_content(MODEL) as gate:
        await session.send("read sample.txt")
        await asyncio.wait_for(gate.wait(), timeout=5)
        await session.driver.http.request(
            "POST",
            "/api/session/update",
            body={
                "session_id": session.session_id,
                "workspace": str(new_workspace),
            },
        )
    receipt = await session.watch.expect("tool_result_turn")
    assert "original content" in receipt.data["content"]
    done = await session.watch.expect("turn_result")
    assert done.data["result"] == "with usage"
    records = probe.history(session).messages()
    assert [message["role"] for message in records] == [
        "user",
        "assistant",
        "tool",
        "assistant",
    ]
    assert records[1]["workspace"] == str(probe.workspace)
    assert records[1]["model_name"] == MODEL
    assert "workspace" not in records[2] and "model_name" not in records[2]
    assert records[3]["workspace"] == str(new_workspace)
    assert records[3]["usage"]["model"] == MODEL and "model_name" not in records[3]

    await session.send("interrupt after the first chunk")
    await session.watch.expect("text", where={"content": "first"})
    await session.interrupt()
    await session.watch.expect("interrupted")
    partial = probe.history(session).messages()[-1]
    assert partial["role"] == "assistant" and partial["stop_reason"] == "interrupted"
    assert partial["workspace"] == str(new_workspace) and partial["model_name"] == MODEL
    public = (await session.get())["messages"]
    assert public[-1]["uuid"] == partial["uuid"]
    assert "workspace" not in public[-1] and "model_name" not in public[-1]


@pytest.mark.probe_env(
    models=[MODEL],
    context_window_tokens=1000,
    keep_recent_tokens=400,
    provider_extra={"max_retries": 1, "max_retry_delay": 0},
)
@pytest.mark.parametrize("outcome", ["terminal", "retry", "late", "interrupt"])
@pytest.mark.asyncio
async def test_background_compaction_does_not_wait_for_main_headers(
    probe: Probe, monkeypatch: pytest.MonkeyPatch, outcome: str
) -> None:
    main_at_headers = asyncio.Event()
    compact_started = asyncio.Event()
    release_main = asyncio.Event()
    release_compact = asyncio.Event()

    original_wait = probe.provider._wait_delay

    async def wait_delay(request: Any, seconds: float) -> None:
        if seconds == 1:
            main_at_headers.set()
            await release_main.wait()
        elif seconds == 2:
            compact_started.set()
            await release_compact.wait()
        else:
            await original_wait(request, seconds)

    monkeypatch.setattr(probe.provider, "_wait_delay", wait_delay)
    blocked = Turn.of(text="primary", header_delay=1)
    chat = [
        Turn.of(text="seed one", usage=Usage(prompt_tokens=300, completion_tokens=5)),
        Turn.of(text="seed two", usage=Usage(prompt_tokens=900, completion_tokens=5)),
    ]
    if outcome == "terminal":
        chat.append(Turn.of(http_error=ScriptedHTTPError(400, "terminal primary")))
    elif outcome == "retry":
        chat.extend(
            (Turn.of(http_error=ScriptedHTTPError(503, "retry primary")), blocked)
        )
    else:
        chat.append(blocked)
    register_compaction_script(
        probe,
        monkeypatch,
        MODEL,
        chat,
        Turn.of(text="<summary>accepted background summary</summary>", header_delay=2),
    )
    session = await probe.session(model=MODEL)
    await session.chat("seed one")
    await session.chat("seed two")
    assert not [request for request in probe.requests_for(MODEL) if not request.stream]

    try:
        turn_cursor = session.watch.cursor
        await session.send("reach early compact threshold")
        if outcome == "terminal":
            failure = await session.watch.expect("turn_result")
            assert failure.data["is_error"] and "terminal primary" in str(failure.data)
        else:
            await asyncio.wait_for(main_at_headers.wait(), timeout=5)
        await asyncio.wait_for(compact_started.wait(), timeout=5)
        if outcome == "interrupt":
            await session.interrupt()
            await session.watch.expect("interrupted")
        release_compact.set()
        pending = await wait_pending(probe, session)
        assert "accepted background summary" in pending["compact_content"]
        if outcome in {"late", "retry"}:
            assert not any(
                event.index >= turn_cursor
                for event in session.watch.events("turn_result")
            )
            release_main.set()
            done = await session.watch.expect("turn_result")
            assert done.data["result"] == "primary"
    finally:
        release_main.set()
        release_compact.set()
    requests = probe.requests_for(MODEL)
    assert sum(not request.stream for request in requests) == 1
    assert sum(request.stream for request in requests) == (
        4 if outcome == "retry" else 3
    )
    probe.history(session).assert_chain_invariants()
