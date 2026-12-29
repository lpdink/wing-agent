"""HTTP mutations and WebSocket choices must use the same live window."""

import pytest
from _session_helpers import evict

from wing_probe import DriverHttpError, Probe, Session, Turn

pytestmark = [pytest.mark.asyncio, pytest.mark.timeout(120)]
MODEL = "probe/default"


async def _reject_expired(session: Session, *targets: str) -> None:
    http = session.driver.http
    sid = session.session_id
    path = session.session_dir / "history.jsonl"
    history = path.read_bytes()
    messages = (await session.get())["messages"]
    choices = await session.branches()
    sessions = {row["id"] for row in (await http.list_sessions())["sessions"]}
    children = set(session.session_dir.parent.iterdir())
    for target in targets:
        for request in (http.fork_session, http.rewind_session):
            with pytest.raises(DriverHttpError) as refused:
                await request(sid, target)
            assert refused.value.status == 400, refused.value.call.render()
            assert "active window" in refused.value.call.response["detail"]
    assert path.read_bytes() == history
    assert set(session.session_dir.parent.iterdir()) == children
    assert {row["id"] for row in (await http.list_sessions())["sessions"]} == sessions
    assert (await session.get())["messages"] == messages
    assert await session.branches() == choices


async def test_rewind_expires_both_the_removed_turn_and_the_copied_parent(
    probe: Probe,
) -> None:
    probe.register(
        MODEL, Turn.of(text="one"), Turn.of(text="two"), Turn.of(text="three")
    )
    session = await probe.session(model=MODEL)
    await session.chat("first")
    await session.chat("second")
    first, reply, second, last = (await session.get())["messages"]
    assert (await session.rewind(second["uuid"]))["draft"] == "second"
    targets = (await session.watch.expect("branch_targets")).data["targets"]
    assert targets == (await session.branches())["targets"]
    assert [row["uuid"] for row in targets] == [first["uuid"], "current"]
    await _reject_expired(
        session, reply["uuid"], second["uuid"], last["uuid"], "", "  "
    )
    copy = (await session.get())["messages"][-1]
    assert copy["uuid"] != reply["uuid"]
    child = await session.fork(copy["uuid"])
    assert child.response["draft"] == "one"
    assert [m["content"] for m in (await child.get())["messages"]] == ["first"]
    await session.chat("replacement")
    assert [m.content for m in probe.last_request(MODEL).context().messages] == [
        "first",
        "one",
        "replacement",
    ]
    assert len(session.watch.events("branch_targets")) == 1


async def test_compaction_expires_saved_uuids_and_rewind_refreshes_the_picker(
    probe: Probe,
) -> None:
    probe.register(
        MODEL, Turn.of(text="one"), Turn.of(text="<summary>folded</summary>")
    )
    session = await probe.session(model=MODEL)
    await session.chat("first")
    first, reply = (await session.get())["messages"]
    assert (await session.branches())["targets"][0]["uuid"] == first["uuid"]
    await session.compact()
    await session.watch.expect("compact_done")
    await _reject_expired(session, first["uuid"], reply["uuid"])
    (summary,) = (await session.get())["messages"]
    assert (await session.rewind("current"))["draft"] is None
    targets = (await session.watch.expect("branch_targets")).data["targets"]
    assert targets == (await session.branches())["targets"]
    assert [row["uuid"] for row in targets] == [summary["uuid"], "current"]
    assert len(session.watch.events("branch_targets")) == 1

    await evict(probe, session.session_id)
    restored = await probe.resume(session.session_id)
    assert (await restored.branches())["targets"] == targets
    await _reject_expired(restored, first["uuid"], reply["uuid"])
    assert (await restored.fork(summary["uuid"])).response["draft"] == summary[
        "content"
    ]
