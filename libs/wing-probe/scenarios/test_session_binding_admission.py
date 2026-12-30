"""Session ownership across rejected adoption and template changes."""

import pytest

from _session_helpers import evict
from wing_probe import DriverHttpError, Probe, ToolCall, Turn, read_metadata

MODEL = "probe/binding-admission"
NEXT = "probe/binding-retry"
pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL, NEXT])]


async def test_rejected_adoption_keeps_tool_permissions_until_retry(
    probe: Probe,
) -> None:
    write = ToolCall("Write", {"path": "proof.txt", "content": "permitted"})
    probe.register(
        MODEL,
        Turn.of(text="ready"),
        Turn.of(tool_calls=[write]),
        Turn.of(text="denied"),
    )
    probe.register(NEXT, Turn.of(tool_calls=[write]), Turn.of(text="allowed"))
    http = probe.driver_required.http
    sid = "binding-owner"
    create = {
        "session_id": sid,
        "workspace": str(probe.workspace),
        "title": "original",
        "agent": {"model_id": MODEL, "tools": ["Read"]},
    }
    with pytest.raises(DriverHttpError) as overflow:
        await http.request(
            "POST",
            "/api/session/create",
            body=create | {"tags": [f"t{i}" for i in range(65)]},
        )
    assert (
        overflow.value.status == 400
        and "too many tags" in overflow.value.call.response["detail"]
    )
    assert not probe.env.session_dir(sid).exists()
    await http.request("POST", "/api/session/create", body=create)
    session = await probe.driver_required.attach(sid)
    await session.chat("prepare")
    before = await session.get()
    adopt = {
        "session_id": sid,
        "tags": ["writer"],
        "agent": {"model_id": NEXT, "tools": ["Write"]},
    }
    with pytest.raises(DriverHttpError) as bad_title:
        await http.request(
            "POST", "/api/session/create", body=adopt | {"title": "invalid\ntitle"}
        )
    assert (
        bad_title.value.status == 400
        and "title" in bad_title.value.call.response["detail"]
    )
    with pytest.raises(DriverHttpError) as bad_tool:
        await http.request(
            "POST",
            "/api/session/create",
            body=adopt
            | {"agent": {"model_id": NEXT, "tools": ["Write", "UnknownTool"]}},
        )
    assert (
        bad_tool.value.status == 400
        and "UnknownTool" in bad_tool.value.call.response["detail"]
    )
    assert (await session.get())["messages"] == before["messages"]
    assert (await session.info())["tags"] == []
    assert (await session.chat("try writing")).data["result"] == "denied"
    assert probe.context(MODEL, 1).tool_names == ["Read"]
    assert "unknown tool: Write" in probe.context(MODEL, 2).messages[-1].content
    probe.files.assert_missing("proof.txt")

    await evict(probe, sid)
    adopted = await http.request("POST", "/api/session/create", body=adopt)
    assert adopted["session_id"] == sid and adopted["title"] == "original"
    await http.subscribe(sid, probe.driver_required.client_id)
    assert (await session.info())["tags"] == ["writer"]
    assert (await session.chat("retry writing")).data["result"] == "allowed"
    assert (
        sum(
            "Added: Write" in (msg.content or "")
            for msg in probe.context(NEXT, 0).messages
        )
        == 1
    )
    probe.files.assert_content("proof.txt", equals="permitted")


async def test_waiting_owner_survives_invalid_switch_and_lost_template(
    probe: Probe,
) -> None:
    """A deleted template keeps its recorded name and never widens default powers."""
    http = probe.driver_required.http
    settings = await http.request("GET", "/api/settings/get")
    document = settings["values"]
    document["agents"].append(
        {
            "name": "temporary",
            "model": MODEL,
            "tools": ["AskUserQuestion"],
            "yolo": True,
        }
    )
    saved = await http.request(
        "POST",
        "/api/settings/set",
        body={"base": settings["fingerprint"], "document": document},
    )
    assert saved["ok"] is True
    question = {
        "id": "continue",
        "header": "Continue",
        "question": "Continue?",
        "options": [{"label": "yes"}],
    }
    probe.register(
        MODEL,
        Turn.of(tool_calls=[ToolCall("AskUserQuestion", {"questions": [question]})]),
        Turn.of(text="answered"),
        Turn.of(
            tool_calls=[
                ToolCall("Write", {"path": "forbidden.txt", "content": "unexpected"})
            ]
        ),
        Turn.of(text="blocked"),
    )
    session = await probe.session(template="temporary", model=MODEL)
    sid = session.session_id
    await session.send("ask first")
    ask = await session.watch.expect("ask")
    assert (await session.info())["yolo"] is True
    with pytest.raises(DriverHttpError) as busy:
        await session.release()
    assert busy.value.status == 409 and "waiting" in busy.value.call.response["detail"]
    tools_before = (await session.get())["agent"]["tools"]
    with pytest.raises(DriverHttpError) as missing:
        await http.request(
            "POST",
            "/api/session/update",
            body={"session_id": sid, "agent": "absent", "tools": ["Write"]},
        )
    assert missing.value.status == 404
    assert (await session.info())["status"] == "waiting"
    assert (await session.get())["agent"]["tools"] == tools_before
    await session.answer(ask, "yes")
    assert (await session.watch.expect("turn_result")).data["result"] == "answered"
    await session.watch.expect("done")
    await session.set_tools([])
    await evict(probe, sid)
    metadata_before = read_metadata(probe.env.session_dir(sid))
    assert metadata_before is not None
    assert metadata_before["template_name"] == "temporary"

    current = await http.request("GET", "/api/settings/get")
    document["agents"].pop()
    restored = await http.request(
        "POST",
        "/api/settings/set",
        body={"base": current["fingerprint"], "document": document},
    )
    assert restored["ok"] is True
    resumed = await http.resume_session(sid)
    assert resumed["template_name"] == "temporary"
    assert read_metadata(probe.env.session_dir(sid)) == metadata_before
    await http.subscribe(sid, probe.driver_required.client_id)
    assert (await session.info())["yolo"] is False
    assert (await session.get())["agent"]["tools"] == []
    assert (await session.chat("try default capabilities")).data["result"] == "blocked"
    assert probe.context(MODEL, 2).tool_names == ["AskUserQuestion"]
    assert "Removed: AskUserQuestion" in str(probe.context(MODEL, 2).texts("user"))
    assert "unknown tool: Write" in probe.context(MODEL, 3).messages[-1].content
    probe.files.assert_missing("forbidden.txt")
