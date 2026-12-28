"""历史不可写时会话仍可复用（#187）。区分确定失败的丢弃回执和结果不明时的历史刷新。"""

from __future__ import annotations

import json
import os
from collections.abc import Generator
from contextlib import contextmanager
from pathlib import Path

import pytest
from _session_helpers import evict

from wing_probe import Driver, Probe, Turn

MODEL = "probe/worker-resilience"

FAILURE_MARKER = "Permission denied"


@contextmanager
def _read_only_history(history: Path) -> Generator[None, None, None]:
    if not hasattr(os, "geteuid") or os.geteuid() == 0:
        pytest.skip(
            "root / 无权限位的平台：本场景靠去掉 history.jsonl 的写权限注入落盘失败"
        )

    mode = history.stat().st_mode
    history.chmod(0o400)
    try:
        yield
    finally:
        history.chmod(mode)


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_persist_outage_does_not_zombie_the_session(probe: Probe) -> None:
    """落盘整体失败 → error 收口 + 会话 idle；恢复后投递仍被消费。"""
    probe.register(MODEL, Turn.of(text="first"), Turn.of(text="recovered"))
    session = await probe.session(model=MODEL)

    result = await session.chat("one")
    assert result.data["subtype"] == "success", result.data
    assert result.data["result"] == "first", result.data

    history = probe.env.session_dir(session.session_id) / "history.jsonl"
    assert history.is_file(), history

    with _read_only_history(history):
        cursor = session.watch.cursor
        failed_id = await session.send("two")
        dropped = await session.watch.expect("user_messages_dropped")
        assert dropped.data["origin_request_ids"] == [failed_id]
        session.watch.assert_never(
            "user_message_committed", where={"origin_request_ids": [failed_id]}
        )
        assert [m["content"] for m in (await session.get())["messages"]] == [
            "one",
            "first",
        ]
        event = await session.watch.expect(["turn_result", "error"], within=30)

        # ① error 收口：报告三连都到达客户端（前端据此复位 working 态）。
        assert event.type == "turn_result", [e.type for e in session.timeline.all()]
        assert event.data["subtype"] == "error_during_execution", event.data
        assert event.data["is_error"] is True, event.data
        assert FAILURE_MARKER in event.data["errors"][-1], event.data
        # 尾部两帧要**等**到（expect 命中 turn_result 即返回，error / done 还在
        # 后续读循环里）；`assert_ordered` 是同步扫描、不等待，直接扫会读到
        # "还没到"的时间线（无 uvloop 的合帧节奏下必红）。等齐再验相对顺序。
        await session.watch.expect("error", within=30)
        await session.watch.expect("done", within=30)
        session.watch.assert_ordered(["turn_result", "error", "done"], since=cursor)

        # ② 状态复位：不是一个卡住的会话——下一次投递可以干净地用上它。
        info = await session.info()
        assert info["status"] == "idle", info

    # ③ 零僵尸：恢复后投递的消息被真的消费并成功收口。
    result = await session.chat("three")
    assert result.data["subtype"] == "success", result.data
    assert result.data["result"] == "recovered", result.data
    assert [m["content"] for m in probe.history(session).messages()] == [
        "one",
        "first",
        "three",
        "recovered",
    ]


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
async def test_indeterminate_append_refreshes_two_subscribers_and_recovers_in_process(
    probe: Probe,
) -> None:
    probe.register(
        MODEL,
        Turn.of(text="first"),
        Turn.of(text="unconfirmed"),
        Turn.of(text="recovered"),
    )
    session = await probe.session(model=MODEL)
    await session.chat("one")
    history = session.session_dir / "history.jsonl"
    await session.watch.expect("done")
    prefix = history.read_bytes()
    # Use a real session's next turn as a complete but unconfirmed tail.
    child = await session.fork("current")
    child_log = child.session_dir / "history.jsonl"
    offset = child_log.stat().st_size
    assert (await child.chat("uncertain input")).data["result"] == "unconfirmed"
    await child.watch.expect("done")
    tail = child_log.read_bytes()[offset:]
    assert b"uncertain input" in tail
    intent = session.session_dir / ".wing-history-append"
    intent.write_text(json.dumps({"previous_size": len(prefix)}), encoding="utf-8")
    with history.open("ab") as stream:
        stream.write(tail)
    # Opening the log for recovery now fails while the confirmed prefix remains readable.
    with _read_only_history(history):
        other = await Driver.connect(probe.env)
        try:
            watcher = await other.attach(session.session_id)
            subscribed = await watcher.watch.expect("sync_session")
            failed_id = await session.send("blocked by recovery")
            for subscriber in (session, watcher):
                await subscriber.watch.expect(
                    "user_message_queued", where={"origin_request_id": failed_id}
                )
                error = await subscriber.watch.expect(
                    "error", where={"request_id": failed_id}
                )
                assert "write outcome unknown" in error.data["message"]
                await subscriber.watch.expect("done", where={"request_id": failed_id})
                reconciled = await subscriber.watch.expect("session_history_refreshed")
                assert reconciled.data["pending_user_messages"] == []
                assert reconciled.data["status"] == "idle"
                assert reconciled.data["messages"] == subscribed.data["messages"]
                subscriber.watch.assert_never(
                    ["user_messages_dropped", "user_message_committed"],
                    where={"origin_request_ids": [failed_id]},
                )
            uncertain = history.read_bytes()
            assert uncertain == prefix + tail
            assert len(probe.requests_for(MODEL)) == 2
            await other.http.unsubscribe(session.session_id, other.client_id)
        finally:
            await other.close()

        driver = session.driver
        await evict(probe, session.session_id)
        await driver.http.subscribe(session.session_id, driver.client_id)
        sync = await session.watch.expect("sync_session")
        assert sync.data["messages"] == subscribed.data["messages"]
        assert sync.data["pending_user_messages"] == []
        assert history.read_bytes() == uncertain
        assert intent.exists()
    assert (await session.chat("three")).data["result"] == "recovered"
    assert probe.context(MODEL, 2).texts("user") == ["one", "three"]
    assert history.read_bytes().startswith(prefix)
    await session.watch.expect("done")
    assert not intent.exists()
    assert b"uncertain input" not in history.read_bytes()
    assert [m["content"] for m in probe.history(session).messages()] == [
        "one",
        "first",
        "three",
        "recovered",
    ]
