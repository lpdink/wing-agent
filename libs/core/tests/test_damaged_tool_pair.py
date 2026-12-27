from copy import deepcopy

from wing.chain import TrackedList
from wing.schema import Message
from wing.session.fork import _remap_record_uuids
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
