"""Scrape failure counters after real tool execution and file recovery."""

import pytest
from _metrics_helpers import delta, scrape_metrics
from _session_helpers import evict

from wing_probe import Probe, ToolCall, Turn

MODEL = "probe/error-metrics"
pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]


async def test_tool_errors_are_counted_by_cause(probe: Probe) -> None:
    probe.allow_arguments_error(
        "Deliberate malformed arguments to verify short-circuit accounting"
    )
    probe.register(
        MODEL,
        Turn.of(
            tool_calls=[
                ToolCall("Read", '{"path":'),
                ToolCall("MissingTool", {}),
                ToolCall("Read", {"path": "absent.txt"}),
                ToolCall("Read", {}),
                ToolCall("Read", {"path": "present.txt"}),
            ]
        ),
        Turn.of(text="done"),
    )
    session = await probe.session(model=MODEL, tools=["Read"], yolo=True)
    (probe.workspace / "present.txt").write_text("ok")
    http = probe.driver_required.http
    before = await scrape_metrics(http)
    assert (await session.chat("try all five")).data["subtype"] == "success"
    results = session.watch.events("tool_call_result")
    assert sorted(e.data["tool_success"] for e in results) == [False] * 4 + [True]
    after = await scrape_metrics(http)
    for kind in ("unknown_tool", "invalid_args", "error", "exception"):
        assert (
            delta(before, after, "wing_errors_total", component="tool", kind=kind) == 1
        )


async def test_unreadable_aux_is_counted_once(probe: Probe) -> None:
    session = await probe.session(model=MODEL)
    http = probe.driver_required.http
    await evict(probe, session.session_id)
    path = session.session_dir / "pending_compact.json"
    path.write_bytes(b"{broken")
    before = await scrape_metrics(http)
    await probe.resume(session.session_id)
    assert not path.exists()
    await evict(probe, session.session_id)
    await probe.resume(session.session_id)
    after = await scrape_metrics(http)
    assert (
        delta(before, after, "wing_errors_total", component="store", kind="aux_corrupt")
        == 1
    )
