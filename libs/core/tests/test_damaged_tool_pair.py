from copy import deepcopy

import pytest

from wing.chain import TrackedList
from wing.schema import Message
from wing.session.fork import _fork_slice, _remap_record_uuids
from wing.store.memory import MemoryMessageLog


def test_rejected_tool_calls_are_local_to_their_branch():
    call = {"type": "tool_use", "id": "lookup", "name": "Read", "input": {}}
    assistant = {"role": "assistant", "content_blocks": [call], "parent_uuid": "root"}
    result = {"role": "tool", "tool_call_id": "lookup"}
    rows: list[dict] = [
        {"uuid": "root", "role": "user", "content": "question"},
        dict(assistant, uuid="before"),
        dict(result, uuid="first", parent_uuid="before", content="first"),
        dict(assistant, uuid="before", usage={"model": []}),
        dict(
            assistant,
            uuid="bad",
            usage={"model": []},
            content_blocks=[
                call,
                None,
                dict(call, id=[]),
                {"type": "text", "id": "other", "text": "x"},
                dict(call, id="second"),
            ],
        ),
        dict(result, uuid="lost", parent_uuid="bad", content="lost"),
        {"uuid": "event", "parent_uuid": "lost", "role": "event", "type": "done"},
        dict(
            result,
            uuid="keep",
            parent_uuid="event",
            tool_call_id="other",
            content="keep",
        ),
        dict(assistant, uuid="after", usage={"model": []}),
        dict(assistant, uuid="after"),
        dict(result, uuid="lost2", parent_uuid="keep", tool_call_id="second"),
        dict(result, uuid="retry", parent_uuid="before", content="retry"),
        dict(result, uuid="last", parent_uuid="after", content="last"),
    ]
    original = deepcopy(rows)
    log = MemoryMessageLog()
    log.append(rows)
    history = TrackedList.load(log, Message)
    assert [node.uuid for node in history] == ["root", "after", "last"]
    assert [row["uuid"] for row in rows if history.find(row["uuid"]) is None] == [
        "bad",
        "lost",
        "lost2",
    ]

    copies = _remap_record_uuids(rows)
    assert [r["content"] for r in copies if r["role"] == "tool"] == [
        "first",
        "keep",
        "retry",
        "last",
    ]
    root, before, first, event, keep, after, retry, last = copies
    assert before["parent_uuid"] == after["parent_uuid"] == root["uuid"]
    assert first["parent_uuid"] == retry["parent_uuid"] == before["uuid"]
    assert "parent_uuid" not in event
    assert keep["parent_uuid"] == event["uuid"]
    assert last["parent_uuid"] == after["uuid"]
    assert rows == original


@pytest.mark.parametrize("order", ["after-final", "after-result", "after-event"])
def test_late_readable_assistant_restores_results_in_selected_prefix(order):
    assistant = {
        "role": "assistant",
        "uuid": "a",
        "parent_uuid": "u",
        "content_blocks": [{"type": "tool_use", "id": "x", "name": "Read"}],
    }
    user = {"role": "user", "uuid": "u", "content": "question"}
    bad = dict(assistant, usage={"model": []})
    event = {"role": "event", "type": "done", "uuid": "e", "parent_uuid": "a"}
    tool = {
        "role": "tool",
        "uuid": "t",
        "parent_uuid": "e" if order == "after-event" else "a",
        "tool_call_id": "x",
        "content": "result",
    }
    final = {
        "role": "assistant",
        "uuid": "f",
        "parent_uuid": "t",
        "content_blocks": [{"type": "text", "text": "found"}],
    }
    rows = {
        "after-final": [user, bad, tool, final, assistant],
        "after-result": [user, bad, tool, assistant, final],
        "after-event": [user, bad, event, assistant, tool, final],
    }[order]
    prefix, _ = _fork_slice(iter(rows), "f")
    assert any(r["role"] == "tool" for r in _remap_record_uuids(prefix)) == (
        order != "after-final"
    )
    copies = _remap_record_uuids(rows)
    assert [r["role"] for r in copies] == [r["role"] for r in rows if r is not bad]
    for group in (rows, copies):
        log = MemoryMessageLog()
        log.append(group)
        chain = TrackedList.load(log, Message)
        assert [node.role for node in chain] == [
            "user",
            "assistant",
            *(["event"] if order == "after-event" else []),
            "tool",
            "assistant",
        ]
        assert chain[-2].content == "result"
        assert chain[-1].content == "found"


def test_fork_rejected_calls_with_broken_links():
    bad = {"role": "assistant", "uuid": "bad", "tool_calls": [{"id": "x"}]}
    tool = {"role": "tool", "tool_call_id": "x"}
    rows: list[dict] = [
        bad,
        {"role": "event", "uuid": "omitted", "type": "unknown", "parent_uuid": "bad"},
        dict(tool, uuid="lost", parent_uuid="omitted"),
        dict(tool, uuid="unlinked", parent_uuid=None),
        dict(tool, uuid="invalid", parent_uuid=[]),
        {"role": "event", "uuid": "broken", "type": "done", "parent_uuid": []},
        dict(tool, uuid="safe", parent_uuid="broken", content="safe"),
        dict(bad, uuid="a"),
        dict(tool, uuid="keep", content="keep"),
        {
            "role": "assistant",
            "uuid": "a",
            "content_blocks": [{"type": "tool_use", "id": "x", "name": "Read"}],
        },
    ]
    log = MemoryMessageLog()
    log.append(rows)
    history = TrackedList.load(log, Message)
    assert [row["uuid"] for row in rows if history.find(row["uuid"]) is None] == [
        "bad",
        "omitted",
        "lost",
        "invalid",
        "broken",
    ]
    copies = _remap_record_uuids(rows)
    assert [r["content"] for r in copies if r["role"] == "tool"] == ["safe", "keep"]
