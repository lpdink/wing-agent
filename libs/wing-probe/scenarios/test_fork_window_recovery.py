"""A fork's durable leaf must stay inside the source's visible window."""

import json
from pathlib import Path

import pytest
from _session_helpers import midjoin_snapshot

from wing_probe import Driver, DriverHttpError, Probe, Turn

pytestmark = [pytest.mark.asyncio, pytest.mark.timeout(120)]
MODEL = "probe/default"
OLD = dict(role="user", uuid="o", content="old")
SUMMARY = dict(
    role="user",
    uuid="s",
    sender="compaction",
    unzip_last_uuid="o",
    content="[Compact] summary",
)
DRAFT = dict(role="user", uuid="t", parent_uuid="s", content="draft")
OTHER = dict(role="user", uuid="g", parent_uuid="s", content="discarded")
EMPTY = dict(role="user", uuid="", parent_uuid="o", content="unindexed")
BAD = dict(role="assistant", uuid="bad", tool_calls=[{"id": "c"}])
TOOL = dict(role="tool", uuid="t", tool_call_id="c", content="orphan")


def _seed(probe: Probe, rows: list[dict]) -> Path:
    directory = probe.env.session_dir("damaged")
    directory.mkdir()
    (directory / "metadata.json").write_text("{}", encoding="utf-8")
    path = directory / "history.jsonl"
    path.write_text("".join(json.dumps(row) + "\n" for row in rows), encoding="utf-8")
    return path


@pytest.mark.parametrize(
    ("rows", "target"),
    [
        pytest.param([OLD, SUMMARY, DRAFT], "t", id="linear"),
        pytest.param([OTHER, OLD, SUMMARY, DRAFT], "t", id="forward"),
        pytest.param(
            [OTHER, dict(OLD, content="x" * (1 << 20)), SUMMARY, DRAFT],
            "t",
            id="forward-after-projection-fallback",
        ),
        pytest.param([OLD, SUMMARY, OTHER, SUMMARY, DRAFT], "t", id="duplicate"),
        pytest.param(
            [OLD, BAD, dict(TOOL, parent_uuid="bad"), SUMMARY, DRAFT],
            "t",
            id="filtered-duplicate",
        ),
        pytest.param([OLD, SUMMARY, DRAFT, EMPTY], "current", id="empty-id"),
        pytest.param(
            [OLD, EMPTY, dict(SUMMARY, parent_uuid=""), DRAFT], "t", id="empty-parent"
        ),
    ],
)
async def test_fork_keeps_the_visible_prefix_after_resume(
    probe: Probe, rows: list[dict], target: str
) -> None:
    probe.register(MODEL, Turn.of(text="continued"))
    path = _seed(probe, rows)
    before = path.read_bytes()
    http = probe.driver_required.http
    await http.resume_session("damaged")
    assert [m["uuid"] for m in (await http.get_session("damaged"))["messages"]] == [
        "s",
        "t",
    ]
    assert [m["uuid"] for m in (await http.get_branches("damaged"))["targets"]] == [
        "s",
        "t",
        "current",
    ]
    fork = await http.fork_session("damaged", target)
    assert fork["draft"] == ("" if target == "current" else "draft")
    child = fork["session_id"]
    expected = [SUMMARY["content"]] + (["draft"] if target == "current" else [])
    hot = (await http.get_session(child))["messages"]
    async with midjoin_snapshot(probe, child) as snapshot:
        assert snapshot["messages"] == hot
    hot_targets = (await http.get_branches(child))["targets"]
    assert (await http.release_session(child))["released"]
    # A child can retain a deliberately unindexed legacy row. Verify its
    # physical ID separately from both the replay and the provider request.
    reader = await Driver.connect(probe.env)
    try:
        resumed = await reader.resume(child)
        assert (await resumed.watch.expect("sync_session")).data["messages"] == hot
        assert (await resumed.get())["messages"] == hot
        assert (await resumed.branches())["targets"] == hot_targets
        assert (await resumed.chat("continue")).data["result"] == "continued"
        await resumed.watch.expect("done")
    finally:
        await reader.close()
    assert path.read_bytes() == before
    request = probe.last_request(MODEL).context()
    assert [m.content for m in request.messages] == [*expected, "continue"]
    assert [m["content"] for m in hot] == expected
    assert [m["content"] for m in hot_targets] == [*expected, "(current)"]
    history = probe.history(child)
    if EMPTY in rows:
        (unindexed,) = [r for r in history.records if r.get("content") == "unindexed"]
        assert unindexed["uuid"] == ""
        if target == "t":
            (root,) = [r for r in history.records if r.get("sender") == "compaction"]
            assert root["parent_uuid"] == ""
    else:
        assert not probe.check_invariants([history])


@pytest.mark.parametrize(
    ("rows", "target"),
    [
        pytest.param([OLD, BAD, TOOL], "current", id="filtered-current"),
        pytest.param([OLD, DRAFT, SUMMARY], "t", id="missing-summary"),
    ],
)
async def test_unsafe_fork_never_publishes_a_child(
    probe: Probe, rows: list[dict], target: str
) -> None:
    path = _seed(probe, rows)
    before = path.read_bytes()
    http = probe.driver_required.http
    await http.resume_session("damaged")
    messages = (await http.get_session("damaged"))["messages"]
    children = set(path.parent.parent.iterdir())
    with pytest.raises(DriverHttpError) as rejected:
        await http.fork_session("damaged", target)
    assert rejected.value.status == 400
    assert "active window" in rejected.value.call.response["detail"]
    assert set(path.parent.parent.iterdir()) == children
    assert path.read_bytes() == before
    async with midjoin_snapshot(probe, "damaged") as replay:
        assert replay["messages"] == messages


async def test_rewind_does_not_copy_an_ancestor_cycle(probe: Probe) -> None:
    path = _seed(
        probe,
        [
            dict(role="user", uuid="a", parent_uuid="b", content="first"),
            dict(role="user", uuid="b", parent_uuid="a", content="second"),
            dict(role="user", uuid="l", parent_uuid="b", content="leaf"),
        ],
    )
    before = path.read_bytes()
    reader = await Driver.connect(probe.env)
    try:
        session = await reader.resume("damaged")
        messages = (await session.watch.expect("sync_session")).data["messages"]
        assert [m["uuid"] for m in messages] == ["a", "b", "l"]
        for target in ("a", "b", "l"):
            with pytest.raises(DriverHttpError) as rejected:
                await session.rewind(target)
            assert rejected.value.status == 400
            assert "cyclic" in rejected.value.call.response["detail"]
        assert (await session.get())["messages"] == messages
        assert not session.watch.events("branch_targets")
        assert len(session.watch.events("sync_session")) == 1
        await reader.http.unsubscribe("damaged", reader.client_id)
        assert (await session.release())["released"]
    finally:
        await reader.close()
    await probe.driver_required.http.resume_session("damaged")
    async with midjoin_snapshot(probe, "damaged") as replay:
        assert replay["messages"] == messages
    assert path.read_bytes() == before
