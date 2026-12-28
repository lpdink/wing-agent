"""Model failure diagnostics from the running gateway's daily log."""

import pytest
from _log_helpers import is_python_gateway, wait_for_log
from _metrics_helpers import delta, scrape_metrics

from wing_probe import DriverHttpError, Probe, ScriptedHTTPError, Turn

MODEL = "probe/model-failure-logs"
BODY = "PRIVATE-UPSTREAM-MARKER"
PROMPT = "PRIVATE-PROMPT-MARKER"
pytestmark = [
    pytest.mark.asyncio,
    pytest.mark.probe_env(
        models=[MODEL], provider_extra={"max_retries": 1, "max_retry_delay": 0}
    ),
]


async def _failure_logs(probe: Probe) -> list[str]:
    logs = await wait_for_log(probe, "Running turn")
    for marker in (BODY, PROMPT, "probe-key", probe.provider.base_url):
        assert marker not in logs
    return [line for line in logs.splitlines() if " - Model call " in line]


@pytest.mark.parametrize(
    ("status", "stage", "kind", "attempts"),
    [
        (400, "transport", "http_4xx", 1),
        (503, "transport", "http_5xx", 2),
        (None, "transport", "stream_error", 2),
        (None, "generation", "invalid_generation", 2),
    ],
)
async def test_model_failure_attempts(
    probe: Probe, status: int | None, stage: str, kind: str, attempts: int
) -> None:
    if status:
        failure = Turn.of(http_error=ScriptedHTTPError(status, BODY))
    elif kind == "stream_error":
        failure = Turn.of(
            text="partial",
            noise_after="first_content",
            noise=(f'data: {{"error":"{BODY}"}}\n\n',),
            truncated=True,
        )
    else:
        failure = Turn.of()
    probe.register(MODEL, *([failure] * attempts))
    session = await probe.session(model=MODEL)
    http = probe.driver_required.http
    before = await scrape_metrics(http)
    rid = await session.send(PROMPT)
    await session.watch.expect("done")
    (turn,) = session.watch.events("turn_result")
    assert turn.data["subtype"] == "error_during_execution"
    assert probe.requests.count(MODEL) == attempts
    assert len(session.watch.events("notice")) == attempts - 1
    if status:
        assert BODY in str(turn.data["errors"])
    after = await scrape_metrics(http)
    assert (
        delta(before, after, "wing_turns_total", subtype="error_during_execution") == 1
    )
    if status:
        session.watch.assert_never("llm_call_metrics")
        usage = await http.request("GET", "/api/usage")
        assert usage["totals"]["llm_calls"] == 0
    assert delta(before, after, "wing_llm_errors_total", **{"class": kind}) == 1
    if attempts > 1:
        assert (
            delta(before, after, "wing_llm_retries_total", stage=stage) == attempts - 1
        )
    if is_python_gateway(probe):
        return
    lines = await _failure_logs(probe)
    assert len(lines) == attempts, lines
    for i, line in enumerate(lines, 1):
        final = i == attempts
        assert (" - ERROR - " if final else " - WARNING - ") in line
        assert ("Model call failed" if final else "Model call retry") in line
        assert f"[{session.session_id} {rid}]" in line
        for key, value in {
            "operation": "main",
            "model": MODEL,
            "stage": stage,
            "class": kind,
            "attempt": i,
        }.items():
            assert f'"{key}"="{value}"' in line
        if status:
            assert f'"status"="{status}"' in line


async def test_aside_and_compact_failure_logs(probe: Probe) -> None:
    bad = Turn.of(http_error=ScriptedHTTPError(400, BODY))
    probe.register(MODEL, Turn.of(text="seed"), bad, bad)
    session = await probe.session(model=MODEL)
    await session.chat("start")
    await session.watch.expect("done")
    with pytest.raises(DriverHttpError) as aside:
        await session.aside(PROMPT, request_id="aside-id")
    assert aside.value.status == 500
    with pytest.raises(DriverHttpError) as compact:
        await session.compact()
    assert compact.value.status == 500
    assert probe.requests.count(MODEL) == 3
    if is_python_gateway(probe):
        return
    first, second = await _failure_logs(probe)
    assert (
        f"[{session.session_id} aside-id]" in first and '"operation"="aside"' in first
    )
    assert f"[{session.session_id}]" in second and '"operation"="compact"' in second
    for line in (first, second):
        assert " - ERROR - " in line and '"status"="400"' in line


async def test_recovery_and_interrupt_do_not_log_terminal_failures(
    probe: Probe,
) -> None:
    probe.register(
        MODEL,
        Turn.of(http_error=ScriptedHTTPError(429, BODY)),
        Turn.of(text="recovered"),
        Turn.of(text="stream" * 30, chunk=3, delay=0.1),
        Turn.of(text="after interrupt"),
    )
    session = await probe.session(model=MODEL)
    assert (await session.chat(PROMPT)).data["result"] == "recovered"
    await session.watch.expect("done")
    await session.send("interrupt this")
    await session.watch.expect("text")
    await session.interrupt()
    await session.watch.expect("interrupted")
    assert (await session.chat("continue")).data["result"] == "after interrupt"
    assert probe.requests.count(MODEL) == 4
    session.watch.assert_never("error")
    if not is_python_gateway(probe):
        (retry,) = await _failure_logs(probe)
        assert " - WARNING - " in retry and '"status"="429"' in retry


@pytest.mark.probe_env(models=[MODEL], provider_extra={"protocol": "anthropic"})
async def test_malformed_tool_log_preserves_correlation_boundaries(
    probe: Probe,
) -> None:
    sid = 'sid] - "status"="498"\u2028tag'
    http = probe.driver_required.http
    created = await http.request(
        "POST",
        "/api/session/create",
        body={"session_id": sid, "agent": {"model_id": MODEL}},
    )
    assert created["session_id"] == sid
    session = await probe.driver_required.attach(sid)
    bad = (
        'event: content_block_start\ndata: {"type":"content_block_start","index":7,'
        '"content_block":{"type":"tool_use","name":"PRIVATE-PROMPT-MARKER"}}\n\n'
    )
    probe.register(MODEL, Turn.of(noise=(bad, bad)))
    with pytest.raises(DriverHttpError) as failure:
        await session.aside(PROMPT, request_id="aside-id")
    assert failure.value.status == 500
    event = await session.watch.expect("aside_failed")
    assert event.data["session_id"] == sid and event.data["request_id"] == "aside-id"
    assert probe.requests.count(MODEL) == 1
    if is_python_gateway(probe):
        return
    logs = await wait_for_log(probe, "Model call failed")
    assert PROMPT not in logs
    assert logs.count("dropping tool_use block without an id") == 1
    (line,) = [line for line in logs.splitlines() if "Model call failed" in line]
    assert '"status"=' not in line
    assert r"ERROR - [sid\x5d - \"status\"=\"498\"\u2028tag aside-id]" in line
