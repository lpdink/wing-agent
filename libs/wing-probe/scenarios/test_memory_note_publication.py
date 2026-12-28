"""Rejected tool operations and obsolete Dream batches leave no new facts."""

from __future__ import annotations

import asyncio
import json
from contextlib import ExitStack

import pytest
from _metrics_helpers import scrape_metrics
from test_memory_dream import DREAM, _enable_dream, _expect_dream_metrics, _record

from wing_probe import Probe, ToolCall, Turn

MEMORY = "/api/memory"
MODEL = "probe/default"
pytestmark = pytest.mark.asyncio


async def test_conflicting_writes_preserve_notes_until_a_targeted_edit(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    target = _record("export policy")
    other = _record("import policy")
    first = await http.request("POST", MEMORY, body=target)
    second = await http.request("POST", MEMORY, body=other)
    path = f"{MEMORY}/{first['id']}"
    edit = {"action": "update", "content": "Use --compressed for exports"}
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[
                ToolCall(
                    "MemoryWrite",
                    {"action": "delete", "id": first["id"], "content": "obsolete"},
                    id="conflict",
                ),
                ToolCall("MemoryWrite", edit, id="untargeted"),
            ]
        ),
        Turn.of(text="Need a single operation and target."),
        Turn.of(
            tool_calls=[
                ToolCall("MemoryWrite", {**edit, "id": first["id"]}, id="edit"),
                ToolCall(
                    "MemoryWrite",
                    {"action": "update", "id": second["id"], **other},
                    id="unchanged",
                ),
            ]
        ),
        Turn.of(
            tool_calls=[ToolCall("MemoryQuery", {"sources": ["explicit"]}, id="list")]
        ),
        Turn.of(text="Checked."),
    )
    session = await probe.session(tools=["MemoryWrite", "MemoryQuery"])
    await session.chat("Revise the policies.")
    for call_id, action in [("conflict", "delete"), ("untargeted", "update")]:
        (error,) = session.watch.events(
            "tool_call_result", where={"tool_call_id": call_id}
        )
        assert error["tool_success"] is False
        assert f'Use MemoryWrite(action="{action}", id=' in error["tool_result"]
    assert await http.request("GET", path) == {**first, **target}
    assert await http.request("GET", f"{MEMORY}/{second['id']}") == {**second, **other}

    await session.chat("Change exports only and verify both policies.")
    results = {e["tool_call_id"]: e for e in session.watch.events("tool_call_result")}
    assert all(results[key]["tool_success"] for key in ("edit", "unchanged", "list"))
    assert results["list"]["tool_result"].splitlines() == [
        "2 条",
        f"[{second['id']}] explicit {second['ts'][:10]}  import policy",
        f"[{first['id']}] explicit {first['ts'][:10]}  export policy · 已编辑",
    ]
    edited = await http.request("GET", path)
    assert edited["updated_at"]
    assert edited == {
        **first,
        **target,
        "content": edit["content"],
        "updated_at": edited["updated_at"],
    }
    assert await http.request("GET", f"{MEMORY}/{second['id']}") == {**second, **other}


async def test_invalid_middle_candidate_rejects_the_whole_dream(probe: Probe) -> None:
    await _enable_dream(probe)
    http = probe.driver_required.http
    before = await scrape_metrics(http)
    prior = _record("existing policy")
    receipt = await http.request("POST", MEMORY, body=prior)
    mixed = [
        _record("prefix"),
        {"summary": "missing evidence", "content": " "},
        _record("suffix"),
    ]
    valid = _record("verified policy")
    probe.register(
        MODEL,
        *(Turn.of(text=f"answer {i}") for i in range(6)),
        Turn.of(text=json.dumps(mixed)),
        *(Turn.of(text=f"answer {i}") for i in range(6, 12)),
        Turn.of(text=json.dumps([valid])),
    )
    session = await probe.session()
    for i in range(6):
        await session.chat(f"task {i}")
    done = await session.watch.expect("aside_done", where=DREAM)
    assert json.loads(done["content"]) == mixed
    await session.watch.expect(
        "notice",
        where={
            "request_id": done["request_id"],
            "level": "warning",
            "message": "记忆整理失败，未保存记录。",
        },
    )
    await _expect_dream_metrics(
        http, before, aside={"success": 1}, batches={"invalid": 1}
    )
    previous = {**receipt, "summary": prior["summary"]}
    assert await http.request("POST", f"{MEMORY}/list", body={}) == {
        "items": [previous]
    }

    for i in range(6, 12):
        await session.chat(f"task {i}")
    await session.watch.expect("notice", where={"message": "记忆整理已保存 1 条。"})
    await _expect_dream_metrics(
        http,
        before,
        aside={"success": 2},
        batches={"invalid": 1, "saved": 1},
        inserted=1,
    )
    page = await http.request("POST", f"{MEMORY}/list", body={})
    new, old = page["items"]
    assert old == previous
    assert await http.request("GET", f"{MEMORY}/{receipt['id']}") == {
        **receipt,
        **prior,
    }
    assert new["source"] == "dream"
    assert new["message_uuid"] == session.history.messages()[-1]["uuid"]
    assert await http.request("GET", f"{MEMORY}/{new['id']}") == {**new, **valid}


async def test_rewind_invalidates_active_and_waiting_dreams(probe: Probe) -> None:
    await _enable_dream(probe)
    http = probe.driver_required.http
    before = await scrape_metrics(http)
    probe.register(
        MODEL,
        *(Turn.of(text=f"active {i}") for i in range(6)),
        Turn.of(text=json.dumps([_record("discarded policy")])),
        *(Turn.of(text=f"waiting {i}") for i in range(6)),
        *(Turn.of(text=f"replacement {i}") for i in range(6)),
        Turn.of(text=json.dumps([_record("replacement policy")])),
    )
    active = await probe.session()
    waiting = await probe.session()
    for i in range(5):
        await active.chat(f"original {i}")
    with ExitStack() as gates:
        # Arm the Dream gate before the sixth reply can start the idle timer.
        with probe.provider.hold_first_content(MODEL) as sixth:
            await active.send("original 5")
            await asyncio.wait_for(sixth.wait(), timeout=10)
            dream = gates.enter_context(probe.provider.hold_first_content(MODEL))
        await asyncio.wait_for(dream.wait(), timeout=10)
        assert (await active.watch.expect("turn_result"))["result"] == "active 5"
        started = await active.watch.expect("aside_started", where=DREAM)
        for i in range(6):
            await waiting.chat(f"pending {i}")
        await waiting.watch.expect_none("aside_started", where=DREAM, within=1.2)
        for session in (waiting, active):
            target = session.history.messages()[2]
            assert (await session.rewind(target["uuid"]))["draft"] == target["content"]
    await active.watch.expect(
        "aside_failed",
        where={**DREAM, "request_id": started["request_id"], "message": "interrupted"},
    )
    await _expect_dream_metrics(
        http, before, aside={"cancelled": 1}, batches={"cancelled": 1}
    )
    assert await http.request("POST", f"{MEMORY}/list", body={}) == {"items": []}

    for i in range(6):
        await waiting.chat(f"new branch {i}")
    await waiting.watch.expect("notice", where={"message": "记忆整理已保存 1 条。"})
    await _expect_dream_metrics(
        http,
        before,
        aside={"cancelled": 1, "success": 1},
        batches={"cancelled": 1, "saved": 1},
        inserted=1,
    )
    request = probe.requests_for(MODEL)[-1].context()
    assert [m.content for m in request.all_messages if m.role == "assistant"] == [
        "waiting 0",
        *(f"replacement {i}" for i in range(6)),
    ]
    (note,) = (await http.request("POST", f"{MEMORY}/list", body={}))["items"]
    assert note["summary"] == "replacement policy"
    assert note["session_id"] == waiting.session_id
    assert note["message_uuid"] == waiting.history.messages()[-1]["uuid"]
