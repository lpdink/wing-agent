"""Go runtime counters and process gauges on the public Prometheus endpoint."""

import asyncio
import mmap
import sys

import pytest
from _metrics_helpers import delta, scrape_metrics

from wing_probe import Probe, ScriptedHTTPError, Turn, Usage
from wing_probe.metrics_text import MetricsText

pytestmark = pytest.mark.asyncio
MODEL = "probe/runtime-metrics"
RSS = "wing_process_resident_memory_bytes"
PEAK = "wing_process_resident_memory_peak_bytes"
GAUGES = (
    RSS,
    PEAK,
    "wing_go_heap_live_bytes",
    "wing_go_heap_objects_bytes",
    "wing_go_heap_goal_bytes",
    "wing_go_heap_released_bytes",
    "wing_go_heap_objects",
    "wing_go_goroutines",
    "wing_go_gomaxprocs",
)
DISTRIBUTIONS = ("wing_go_gc_pauses", "wing_go_sched_latency_samples")
TOTALS = (
    "wing_go_heap_allocated_bytes_total",
    "wing_go_heap_freed_bytes_total",
    "wing_go_gc_cycles_total",
    *(f"{base}_total" for base in DISTRIBUTIONS),
)
TAILS = tuple(f"{base}_at_least_total" for base in DISTRIBUTIONS)
SECONDS = ("0.000016384", "0.000131072", "0.001048576", "0.01048576", "0.100663296")


def _assert_snapshot(metrics: MetricsText, procs: int) -> None:
    families = metrics.families()
    names = GAUGES + TOTALS + TAILS
    missing = set(names) - families.keys()
    assert not missing, ", ".join(sorted(missing))
    for name in names:
        family = families[name]
        assert family.kind == ("gauge" if name in GAUGES else "counter"), name
        assert family.help and family.help.strip(), name
        if "_bytes" in name:
            assert "bytes" in family.help.lower(), name
        if name in TAILS:
            assert "at or above" in family.help and "seconds" in family.help, name
        assert (
            "wing_metrics_collector_errors_total",
            (("collector", name),),
        ) not in metrics.samples
        expected = {(("ge_seconds", t),) for t in SECONDS} if name in TAILS else {()}
        got = {labels for key, labels in metrics.samples if key == name}
        assert got == expected, name
        for labels in got:
            value = metrics.samples[name, labels].value
            assert value.is_integer() and value >= 0, (name, labels, value)

    for base in DISTRIBUTIONS:
        counts = [metrics.value(f"{base}_total")]
        counts.extend(
            metrics.value(f"{base}_at_least_total", ge_seconds=t) for t in SECONDS
        )
        assert counts == sorted(counts, reverse=True), (base, counts)
        for suffix in ("_bucket", "_count", "_sum"):
            assert not any(name == base + suffix for name, _ in metrics.samples)

    assert "Current" in (families[RSS].help or "")
    assert "Peak" in (families[PEAK].help or "")
    # The two OS readouts are not atomic and Linux reports approximate RSS.
    for name in (RSS, PEAK):
        assert metrics.value(name) > 0
        if sys.platform == "linux":
            assert metrics.value(name) % mmap.PAGESIZE == 0
    assert metrics.value("wing_go_gomaxprocs") == procs
    assert metrics.value("wing_go_goroutines") > 0
    assert metrics.value("wing_go_heap_objects") > 0
    assert metrics.value("wing_go_heap_goal_bytes") > 0
    # Go reads all three fields from the same heap statistics aggregate.
    assert (
        metrics.value("wing_go_heap_allocated_bytes_total")
        - metrics.value("wing_go_heap_freed_bytes_total")
        == metrics.value("wing_go_heap_objects_bytes")
        > 0
    )


def _assert_monotone(before: MetricsText, after: MetricsText) -> None:
    assert before.value("wing_process_start_time_seconds") == after.value(
        "wing_process_start_time_seconds"
    )
    for name in TOTALS + (PEAK,):
        assert after.value(name) >= before.value(name), name
    for base in DISTRIBUTIONS:
        # Each new tail observation also belongs to every lower threshold.
        upper = delta(before, after, f"{base}_total")
        for t in SECONDS:
            increase = delta(before, after, f"{base}_at_least_total", ge_seconds=t)
            assert 0 <= increase <= upper, (base, t, increase, upper)
            upper = increase


@pytest.mark.probe_env(models=[MODEL], env_overrides={"GOMAXPROCS": "2", "GOGC": "10"})
async def test_runtime_metrics_across_turns(probe: Probe) -> None:
    reply = Turn.of(text="answer", usage=Usage(prompt_tokens=37, completion_tokens=2))
    probe.register(MODEL, reply, reply)
    session = await probe.session(model=MODEL)
    http = probe.driver_required.http
    before = await scrape_metrics(http)
    _assert_snapshot(before, procs=2)
    previous = before
    # Each scrape wakes the same session owner. Go 1.27's newproc1 seeds trackingSeq
    # with cheaprand(). Exercise one gTrackingPeriod (8 exits from running or syscall).
    for _ in range(8):
        current = await scrape_metrics(http)
        _assert_snapshot(current, procs=2)
        _assert_monotone(previous, current)
        previous = current

    before_turns = previous
    labels = {"provider": "probe", "model": MODEL}
    # Exercise allocation and natural GC with bounded synthetic input.
    for index in range(2):
        result = await session.chat(f"{index} " + "x" * 65536)
        assert result.data["subtype"] == "success", result.data
        after = await scrape_metrics(http)
        _assert_snapshot(after, procs=2)
        _assert_monotone(previous, after)
        assert delta(previous, after, "wing_go_heap_allocated_bytes_total") > 0
        assert delta(previous, after, "wing_turns_total", subtype="success") == 1
        assert delta(previous, after, "wing_llm_calls_total", **labels) == 1
        assert (
            delta(previous, after, "wing_event_bus_events_total", type="turn_result")
            == 1
        )
        previous = after

    final = previous
    assert final.value("wing_go_heap_live_bytes") > 0
    for name in TOTALS:
        start = (
            before if name == "wing_go_sched_latency_samples_total" else before_turns
        )
        assert delta(start, final, name) > 0, name
    assert final.value("wing_event_loop_lag_seconds") >= 0
    assert final.value("wing_event_loop_lag_max_seconds") >= 0
    assert "wing_event_bus_subscriber_errors_total" not in final.families()
    assert (
        final.value("wing_llm_calls_total", **labels)
        == probe.requests.count(MODEL)
        == 2
    )


@pytest.mark.probe_env(
    models=[MODEL],
    env_overrides={"GOMAXPROCS": "3", "GOGC": "off", "GOMEMLIMIT": "off"},
)
async def test_concurrent_scrapes_during_failure_interrupt_and_recovery(
    probe: Probe,
) -> None:
    probe.register(
        MODEL,
        Turn.of(http_error=ScriptedHTTPError(400, "rejected")),
        Turn.of(text="late reply"),
        Turn.of(text="recovered", usage=Usage(prompt_tokens=53, completion_tokens=3)),
    )
    session = await probe.session(model=MODEL)
    http = probe.driver_required.http
    before = await scrape_metrics(http)
    await session.send("fail")
    assert "400" in str((await session.watch.expect("error")).data)
    await session.watch.expect("done")
    failed = await scrape_metrics(http)
    assert delta(before, failed, "wing_llm_errors_total", **{"class": "http_4xx"}) == 1
    assert (
        delta(before, failed, "wing_turns_total", subtype="error_during_execution") == 1
    )

    with probe.provider.hold_first_content(MODEL) as reached:
        await session.send("interrupt")
        await asyncio.wait_for(reached.wait(), timeout=10)
        during = await asyncio.gather(*(scrape_metrics(http) for _ in range(4)))
        for snapshot in during:
            assert snapshot.value("wing_provider_inflight", provider="probe") == 1
        assert (await session.interrupt())["ok"]
        await session.watch.expect("interrupted")
        cancelled = await scrape_metrics(http)
        assert cancelled.value("wing_provider_inflight", provider="probe") == 0
        assert delta(failed, cancelled, "wing_interrupts_total") == 1
        assert not any(name == "wing_llm_calls_total" for name, _ in cancelled.samples)
        assert ("wing_turns_total", (("subtype", "success"),)) not in cancelled.samples
        session.watch.assert_never("llm_call_metrics")
        result = await session.chat("recover")
        assert result.data["subtype"] == "success"
        assert result.data["result"] == "recovered"
        await session.watch.expect("done")
    after = await scrape_metrics(http)
    assert probe.requests.count(MODEL) == 3
    assert [event.data["subtype"] for event in session.watch.events("turn_result")] == [
        "error_during_execution",
        "success",
    ]
    assert after.value("wing_provider_inflight", provider="probe") == 0
    assert delta(before, after, "wing_turns_total", subtype="success") == 1
    assert (
        delta(before, after, "wing_llm_calls_total", provider="probe", model=MODEL) == 1
    )
    assert delta(before, after, "wing_llm_errors_total", **{"class": "http_4xx"}) == 1
    assert (
        sum(
            sample.value
            for (name, _), sample in after.samples.items()
            if name == "wing_llm_errors_total"
        )
        == 1
    )
    for snapshot in (before, failed, *during, cancelled, after):
        _assert_snapshot(snapshot, procs=3)
    _assert_monotone(before, failed)
    # Concurrent responses can arrive in any order. Bound each by the serial reads.
    for snapshot in during:
        _assert_monotone(failed, snapshot)
        _assert_monotone(snapshot, cancelled)
    _assert_monotone(cancelled, after)
    assert delta(before, after, "wing_go_gc_cycles_total") == 0
    assert delta(before, after, "wing_go_gc_pauses_total") == 0
