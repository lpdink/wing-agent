"""Incremental Dreaming through the gateway with a scripted Provider."""

from __future__ import annotations

import asyncio
import json

import pytest
import yaml

from wing_probe import Probe, Turn, Usage, read_only_connect

MODEL = "probe/dream"
DREAM = {"purpose": "dream"}


def _answer(text: str) -> Turn:
    return Turn.of(text=text, usage=Usage(prompt_tokens=1000, completion_tokens=10))


def _record(summary: str) -> dict[str, str]:
    return {"summary": summary, "content": f"Instructions for {summary}"}


async def _enable_dream(probe: Probe) -> None:
    config_path = probe.env.gateway_config_path()
    config = yaml.safe_load(config_path.read_text())
    config["memory"] = {"dream_idle_seconds": 1}
    probe.env.config_text = yaml.safe_dump(config)
    await probe.restart_gateway()


@pytest.mark.asyncio
@pytest.mark.probe_env(models=[MODEL])
async def test_dreams_append_with_the_frozen_prefix_and_visible_outcomes(
    probe: Probe,
) -> None:
    await _enable_dream(probe)
    probe.register(
        MODEL,
        Turn.of(text="partial main reply", truncated=True),
        *(_answer(f"main {i}") for i in range(1, 7)),
        _answer(json.dumps([_record("zeolite policy"), _record("opal setup")])),
        *(_answer(f"main {i}") for i in range(7, 13)),
        _answer(json.dumps([_record("basalt verification")])),
        *(_answer(f"main {i}") for i in range(13, 19)),
        Turn.of(text=json.dumps([_record("forbidden halite")]), truncated=True),
    )
    session = await probe.session(model=MODEL)
    http = probe.driver_required.http
    partial = await session.chat("truncated main")
    assert partial.data["subtype"] == "success"
    assert partial.data["result"] == "partial main reply"
    for index in range(1, 6):
        await session.chat(f"task {index}")
    await session.watch.expect_none("aside_started", where=DREAM, within=1.2)
    assert len(probe.requests_for(MODEL)) == 6

    await session.chat("task 6")
    await session.watch.expect("done")
    before = probe.history(session)
    frozen_message = before.messages()[-1]
    started = await session.watch.expect("aside_started", where=DREAM, within=10)
    done = await session.watch.expect("aside_done", where=DREAM, within=10)
    assert started.get("request_id") == done.get("request_id")
    await session.watch.expect("notice", where={"message": "记忆整理已保存 2 条。"})
    assert probe.history(session).records == before.records

    main, dream = (probe.context(MODEL, index) for index in (6, 7))
    assert {k: v for k, v in main.body.items() if k != "messages"} == {
        k: v for k, v in dream.body.items() if k != "messages"
    }
    assert [(m.role, m.content) for m in dream.all_messages[:-2]] == [
        (m.role, m.content) for m in main.all_messages
    ]
    assert dream.all_messages[-2].content == "main 6"
    assert dream.all_messages[-1].role == "user"
    assert "最后约 6 次助手回复" in dream.all_messages[-1].content

    report = await http.request(
        "GET",
        "/api/session/cache",
        params={"session_id": session.session_id, "limit": 20},
    )
    dream_call, main_call = report["calls"][:2]
    assert dream_call["purpose"] == "aside:dream" and main_call["purpose"] == "main"
    conn = read_only_connect(probe.env.wing_home / "core" / "wing.db")
    try:
        head = conn.execute(
            "SELECT fp FROM cache_head WHERE session_id = ?", (session.session_id,)
        ).fetchone()
    finally:
        conn.close()
    assert head is not None and head["fp"] == main_call["fp"]

    first = (
        await http.request("POST", "/api/memory/query", body={"text": "zeolite policy"})
    )["items"][0]
    assert first["source"] == "dream" and first["session_id"] == session.session_id
    assert first["message_uuid"] == frozen_message["uuid"]
    assert (
        "content" not in first
        and "model_name" not in first
        and "workspace" not in first
    )

    for index in range(7, 13):
        await session.chat(f"task {index}")
    await session.watch.expect("notice", where={"message": "记忆整理已保存 1 条。"})
    third = (
        await http.request(
            "POST", "/api/memory/query", body={"text": "basalt verification"}
        )
    )["items"][0]
    assert third["id"] != first["id"]
    detail = (
        await http.request("POST", "/api/memory/query", body={"id": first["id"]})
    )["items"][0]
    assert detail["content"] == "Instructions for zeolite policy"

    for index in range(13, 19):
        await session.chat(f"task {index}")
    await session.watch.expect(
        "notice", where={"level": "warning", "message": "记忆整理失败，未保存记录。"}
    )
    await session.watch.expect_none("aside_started", where=DREAM, within=1.2)
    assert len(probe.requests_for(MODEL)) == 22
    missing = await http.request(
        "POST", "/api/memory/query", body={"text": "forbidden halite"}
    )
    assert missing["items"] == []


@pytest.mark.asyncio
@pytest.mark.probe_env(models=[MODEL])
async def test_gateway_shuts_down_gracefully_during_a_dream(probe: Probe) -> None:
    await _enable_dream(probe)
    probe.register(
        MODEL,
        _answer("main 1"),
        *(_answer(f"main {i}") for i in range(2, 7)),
        Turn.of(text=json.dumps([_record("interrupted note")]), first_delay=8),
    )
    session = await probe.session(model=MODEL)
    for index in range(1, 7):
        await session.chat(f"task {index}")
    await session.watch.expect("aside_started", where=DREAM, within=10)
    async with asyncio.timeout(10):
        while len(probe.requests_for(MODEL)) < 7:
            await asyncio.sleep(0.01)
    wal = probe.env.wing_home / "core" / "wing.db-wal"
    assert wal.is_file()

    await probe.shutdown()

    assert not wal.exists()
    log = probe.env.log_tail(max_lines=200)
    assert "--- probe: terminate() ---" not in log, log
    assert "--- probe: kill() ---" not in log, log
