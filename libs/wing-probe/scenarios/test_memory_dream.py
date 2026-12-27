"""Incremental Dreaming through the gateway with a scripted Provider."""

from __future__ import annotations

import asyncio
import json
from datetime import datetime

import pytest
import yaml
from _log_helpers import is_python_gateway, wait_for_log
from _metrics_helpers import scrape_metrics

from wing_probe import DriverHttp, Probe, Turn, Usage, read_only_connect
from wing_probe.driver import DriverHttpError
from wing_probe.metrics_text import MetricsText, Series

MODEL = "probe/dream"
DREAM = {"purpose": "dream"}


def _dream_metrics(metrics: MetricsText) -> dict[Series, float]:
    return {
        (name, labels): sample.value
        for (name, labels), sample in metrics.samples.items()
        if name.startswith(("wing_aside_", "wing_dream_"))
    }


async def _expect_dream_metrics(
    http: DriverHttp,
    before: MetricsText,
    *,
    aside: dict[str, int],
    batches: dict[str, int],
    inserted: int = 0,
) -> None:
    old = _dream_metrics(before)
    attempts = sum(batches.values())
    expected = {
        ("wing_aside_started_total", (("purpose", "dream"),)): attempts,
        ("wing_dream_started_total", ()): attempts,
        **{
            (
                "wing_aside_finished_total",
                (("outcome", outcome), ("purpose", "dream")),
            ): count
            for outcome, count in aside.items()
        },
        **{
            ("wing_dream_finished_total", (("outcome", outcome),)): count
            for outcome, count in batches.items()
        },
    }
    if inserted:
        expected["wing_dream_notes_total", (("outcome", "inserted"),)] = inserted
    async with asyncio.timeout(5):
        while True:
            new = _dream_metrics(await scrape_metrics(http))
            assert new.keys() == old.keys()
            actual = {
                key: value - old[key] for key, value in new.items() if value != old[key]
            }
            if all(actual.get(key, 0) >= count for key, count in expected.items()):
                break
            await asyncio.sleep(0.01)
    assert actual == expected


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
    metrics_before = await scrape_metrics(http)
    partial = await session.chat("truncated main")
    assert partial.data["subtype"] == "success"
    assert partial.data["result"] == "partial main reply"
    for index in range(1, 6):
        await session.chat(f"task {index}")
    await session.watch.expect_none("aside_started", where=DREAM, within=1.2)
    assert len(probe.requests_for(MODEL)) == 6
    assert _dream_metrics(await scrape_metrics(http)) == _dream_metrics(metrics_before)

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
    assert (
        "已经显式保存为记忆的内容（例如 MemoryWrite 成功创建的笔记）"
        in dream.all_messages[-1].content
    )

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
        await http.request(
            "POST", "/api/memory/search", body={"text": "zeolite policy"}
        )
    )["items"][0]
    assert first["source"] == "dream" and first["session_id"] == session.session_id
    assert first["message_uuid"] == frozen_message["uuid"]
    assert type(first["id"]) is int and first["id"] > 0
    assert first["workspace"] == str(probe.workspace)
    assert first["model_name"] == MODEL
    assert datetime.fromisoformat(first["ts"]).tzinfo is not None
    assert "content" not in first and "updated_at" not in first

    for index in range(7, 13):
        await session.chat(f"task {index}")
    await session.watch.expect("notice", where={"message": "记忆整理已保存 1 条。"})
    third = (
        await http.request(
            "POST", "/api/memory/search", body={"text": "basalt verification"}
        )
    )["items"][0]
    assert third["id"] != first["id"]
    first_path = f"/api/memory/{first['id']}"
    detail = await http.request("GET", first_path)
    assert detail["content"] == "Instructions for zeolite policy"
    updated = await http.request("PATCH", first_path, body={"content": "Use corundum"})
    assert updated["id"] == first["id"] and updated["source"] == "dream"
    assert updated["ts"] == first["ts"] and updated["updated_at"]
    edited = await http.request("GET", first_path)
    assert edited["content"] == "Use corundum" and edited["summary"] == first["summary"]
    assert edited["message_uuid"] == frozen_message["uuid"]
    matches = await http.request(
        "POST", "/api/memory/search", body={"text": "corundum"}
    )
    assert [item["id"] for item in matches["items"]] == [first["id"]]
    assert await http.request("DELETE", first_path) == {"id": first["id"]}
    with pytest.raises(DriverHttpError) as removed:
        await http.request("GET", first_path)
    assert removed.value.status == 404

    for index in range(13, 19):
        await session.chat(f"task {index}")
    await session.watch.expect(
        "notice", where={"level": "warning", "message": "记忆整理失败，未保存记录。"}
    )
    await session.watch.expect_none("aside_started", where=DREAM, within=1.2)
    assert len(probe.requests_for(MODEL)) == 22
    missing = await http.request(
        "POST", "/api/memory/search", body={"text": "forbidden halite"}
    )
    assert missing["items"] == []
    await _expect_dream_metrics(
        http,
        metrics_before,
        aside={"success": 3},
        batches={"saved": 2, "invalid": 1},
        inserted=3,
    )


@pytest.mark.asyncio
@pytest.mark.probe_env(
    models=[MODEL], provider_extra={"timeout_first_chunk": 2, "max_retries": 0}
)
@pytest.mark.parametrize(
    "reply,dream_outcome,warning",
    [
        pytest.param(Turn.of(text="[]"), "empty", None, id="empty-array"),
        pytest.param(
            Turn.of(text=""),
            "generation_error",
            "记忆整理失败，未保存记录。",
            id="empty-stream",
        ),
        pytest.param(
            Turn.of(text="[]", header_delay=4),
            "generation_error",
            "记忆整理生成失败（调用超时），未保存记录。",
            id="upstream-deadline",
        ),
    ],
)
async def test_dream_terminal_metrics_without_notes(
    probe: Probe, reply: Turn, dream_outcome: str, warning: str | None
) -> None:
    await _enable_dream(probe)
    http = probe.driver_required.http
    before = await scrape_metrics(http)
    assert before.value("wing_dream_started_total") == 0
    for outcome in (
        "timeout",
        "cancelled",
        "generation_error",
        "invalid",
        "empty",
        "unconfirmed",
        "partial",
        "write_error",
        "saved",
    ):
        assert before.value("wing_dream_finished_total", outcome=outcome) == 0
    for outcome in ("inserted", "failed", "unconfirmed", "skipped"):
        assert before.value("wing_dream_notes_total", outcome=outcome) == 0
    for purpose in ("btw", "dream", "other"):
        assert before.value("wing_aside_started_total", purpose=purpose) == 0
        for outcome in ("success", "error", "cancelled"):
            assert (
                before.value(
                    "wing_aside_finished_total", purpose=purpose, outcome=outcome
                )
                == 0
            )
    probe.register(MODEL, *(_answer(f"main {i}") for i in range(6)), reply)
    session = await probe.session(model=MODEL)
    for i in range(6):
        await session.chat(f"task {i}")
    terminal = await session.watch.expect(
        "aside_done" if warning is None else "aside_failed", where=DREAM
    )
    if warning is not None:
        await session.watch.expect(
            "notice",
            where={
                "level": "warning",
                "message": warning,
                "request_id": terminal.get("request_id"),
            },
        )
    await _expect_dream_metrics(
        http,
        before,
        aside={"success" if warning is None else "error": 1},
        batches={dream_outcome: 1},
    )
    if warning is not None and not is_python_gateway(probe):
        logs = await wait_for_log(probe, "Model call failed")
        (failure,) = [line for line in logs.splitlines() if "Model call failed" in line]
        assert f"[{session.session_id} {terminal.get('request_id')}]" in failure
        kind = "header_timeout" if reply.header_delay else "invalid_generation"
        assert '"operation"="dream"' in failure and f'"class"="{kind}"' in failure


@pytest.mark.asyncio
@pytest.mark.timeout(160)
@pytest.mark.probe_env(models=[MODEL], provider_extra={"timeout_first_chunk": 150})
@pytest.mark.parametrize("outcome", ["cancelled", "timeout"])
async def test_delayed_dream_reply_is_discarded(probe: Probe, outcome: str) -> None:
    await _enable_dream(probe)
    http = probe.driver_required.http
    before = await scrape_metrics(http)
    delay = 123 if outcome == "timeout" else 2
    probe.register(
        MODEL,
        *(_answer(f"main {i}") for i in range(6)),
        Turn.of(text=json.dumps([_record("late note")]), header_delay=delay),
    )
    session = await probe.session(model=MODEL)
    for i in range(6):
        await session.chat(f"task {i}")
    await session.watch.expect("aside_started", where=DREAM)
    async with asyncio.timeout(5):
        while len(probe.requests_for(MODEL)) < 7:
            await asyncio.sleep(0.01)
    if outcome == "cancelled":
        await session.interrupt()
    else:
        await session.watch.expect(
            "notice", where={"message": "记忆整理超时，未保存记录。"}, within=130
        )
    await session.watch.expect(
        "aside_failed", where={**DREAM, "message": "interrupted"}
    )
    await _expect_dream_metrics(
        http, before, aside={"cancelled": 1}, batches={outcome: 1}
    )
    await session.watch.expect_none("aside_done", where=DREAM, within=4)
    await _expect_dream_metrics(
        http, before, aside={"cancelled": 1}, batches={outcome: 1}
    )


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
