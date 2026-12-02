from collections.abc import Iterator
from math import inf, nan
from typing import cast

import pytest

from wing.telemetry import Registry, render
from wing.telemetry.registry import Collect


def test_prometheus_text_golden():
    reg = Registry()
    counter = reg.counter(
        "requests_total", 'Requests from "api"\\worker\nPer run', ("side",)
    )
    histogram = reg.histogram("latency_seconds", "Latency", ("side",), buckets=(1, 2))
    reg.gauge("empty", "Never set")
    gauge = reg.gauge("temperature", "Temperature")

    counter.inc(side='a"b\\c\nd')
    for value in (0.5, 1, 2, 12):
        histogram.observe(value, side="local")
    gauge.set(-1.5)

    assert (
        render(reg)
        == r"""# HELP wing_metrics_series_dropped_total Series dropped because the metric family reached its limit
# TYPE wing_metrics_series_dropped_total counter
# HELP wing_metrics_collector_errors_total Errors while collecting metric samples
# TYPE wing_metrics_collector_errors_total counter
# HELP requests_total Requests from "api"\\worker\nPer run
# TYPE requests_total counter
requests_total{side="a\"b\\c\nd"} 1
# HELP latency_seconds Latency
# TYPE latency_seconds histogram
latency_seconds_bucket{side="local",le="1"} 2
latency_seconds_bucket{side="local",le="2"} 3
latency_seconds_bucket{side="local",le="+Inf"} 4
latency_seconds_sum{side="local"} 15.5
latency_seconds_count{side="local"} 4
# HELP empty Never set
# TYPE empty gauge
# HELP temperature Temperature
# TYPE temperature gauge
temperature -1.5
"""
    )


def test_callbacks_read_current_values_and_none_is_absent():
    reg = Registry()
    values = iter([None, 0, 1.25])
    reg.counter("cpu_seconds_total", "CPU time", read=lambda: next(values))
    reg.gauge("optional", "Optional", read=lambda: None)
    setup = iter((True, False, True))

    def collect_live() -> list[tuple[tuple[str, ...], float]] | None:
        return None if next(setup) else [(("idle",), 1)]

    reg.gauge("sessions_live", "Live sessions", ("status",), collect=collect_live)
    loadavg: Collect = lambda: [(("1m",), 1.5), (("5m",), 2)]
    reg.gauge("loadavg", "Load average", ("period",), collect=loadavg)

    first, second, third = (reg.render() for _ in range(3))
    assert "\ncpu_seconds_total " not in first
    assert "\ncpu_seconds_total 0\n" in second
    assert "\ncpu_seconds_total 1.25\n" in third
    assert "\noptional " not in third
    assert "\nsessions_live{" not in first
    assert 'sessions_live{status="idle"} 1\n' in second
    assert "\nsessions_live{" not in third
    assert 'loadavg{period="1m"} 1.5\nloadavg{period="5m"} 2\n' in third
    assert "\nwing_metrics_collector_errors_total{" not in third


def test_failure_during_callback_or_iteration_preserves_other_samples():
    reg = Registry()

    def broken():
        raise RuntimeError("call failed")

    def partly_broken() -> Iterator[tuple[tuple[str, ...], float]]:
        yield ("good",), 1
        yield ("good",), 2
        yield ("bad", "extra"), 3
        yield ("later",), 4
        raise RuntimeError("iteration failed")

    reg.gauge("read_failed", "Read failed", read=broken)
    reg.gauge("collect_failed", "Collect failed", ("key",), collect=broken)
    reg.gauge("partial", "Partial collector", ("key",), collect=partly_broken)
    reg.gauge("other", "Other", read=lambda: 2)

    text = reg.render()
    assert "\nread_failed " not in text
    assert "\ncollect_failed{" not in text
    assert 'wing_metrics_collector_errors_total{collector="read_failed"} 1\n' in text
    assert 'wing_metrics_collector_errors_total{collector="collect_failed"} 1\n' in text
    assert 'wing_metrics_collector_errors_total{collector="partial"} 3\n' in text
    assert text.count("\npartial{") == 2
    assert 'partial{key="good"} 1\n' in text
    assert 'partial{key="later"} 4\n' in text
    assert "\nother 2\n" in text


def test_collected_series_count_toward_family_cap(caplog):
    reg = Registry()
    reg.gauge(
        "collected",
        "Collected",
        ("label",),
        collect=lambda: (((str(n),), n) for n in range(513)),
    )
    text = reg.render()
    assert text.count("\ncollected{") == 512
    assert 'collected{label="511"} 511\n' in text
    assert 'collected{label="512"}' not in text
    assert 'wing_metrics_series_dropped_total{family="collected"} 1\n' in text
    assert caplog.messages == ["Metric collected reached its 512 series limit"]


def test_special_values_use_prometheus_spelling():
    reg = Registry()
    gauge = reg.gauge("numbers", "Numbers", ("kind",))
    gauge.set(inf, kind="positive")
    gauge.set(-inf, kind="negative")
    gauge.set(nan, kind="nan")
    assert reg.render().endswith(
        'numbers{kind="positive"} +Inf\n'
        'numbers{kind="negative"} -Inf\n'
        'numbers{kind="nan"} NaN\n'
    )


@pytest.mark.parametrize("exponent", [309, 4300])
def test_unrepresentable_collector_numbers_are_isolated(exponent):
    oversized = 10**exponent
    reg = Registry()
    reg.gauge("bad_read", "Bad read", read=lambda: oversized)
    reg.gauge(
        "rows",
        "Rows",
        ("key",),
        collect=lambda: [(("first",), 1), (("oversized",), oversized), (("last",), 3)],
    )
    reg.gauge("healthy", "Healthy", read=lambda: 2)

    text = reg.render()
    assert "\nbad_read " not in text
    assert 'rows{key="first"} 1\n' in text
    assert 'rows{key="oversized"}' not in text
    assert 'rows{key="last"} 3\n' in text
    assert "\nhealthy 2\n" in text
    assert 'wing_metrics_collector_errors_total{collector="bad_read"} 1\n' in text
    assert 'wing_metrics_collector_errors_total{collector="rows"} 1\n' in text


def test_configured_and_collected_labels_cannot_break_response_encoding():
    from starlette.responses import Response
    from yaml import safe_load

    from wing.config import ProviderConfig

    model = safe_load(r'model: "configured\uD800"')["model"]
    config = ProviderConfig(
        name="example",
        base_url="http://localhost",
        api_key="sample",
        models=[{"name": model}],
    )
    reg = Registry()
    counter = reg.counter("requests_total", "Requests", ("model",))
    counter.inc(model=config.models[0].name)
    counter.inc(model="健康")
    histogram = reg.histogram("duration_seconds", "Duration", ("model",))
    histogram.observe(1, model=config.models[0].name)
    reg.gauge(
        "rows", "Rows", ("key",), collect=lambda: [(("bad\ud800",), 1), (("good",), 2)]
    )

    response = Response(reg.render(), media_type="text/plain; version=0.0.4")
    text = bytes(response.body).decode("utf-8")
    assert 'requests_total{model="健康"} 1\n' in text
    assert "configured" not in text
    assert "\nduration_seconds_bucket{" not in text
    assert 'rows{key="good"} 2\n' in text
    assert 'wing_metrics_collector_errors_total{collector="rows"} 1\n' in text


class _TextWithOverrides(str):
    def replace(self, old, new, count=-1):
        return "\ud800"

    def __str__(self):
        return "\ud800"

    def __hash__(self):
        raise RuntimeError("text not normalized before hashing")


def test_text_subclasses_are_normalized_before_storage_and_rendering():
    reg = Registry()
    name = _TextWithOverrides("requests_total")
    doc = _TextWithOverrides("Requests")
    key = _TextWithOverrides("key")
    label = _TextWithOverrides("健康")
    counter = reg.counter(name, doc, (key,))
    counter.inc(key="健康")
    counter.inc(key=label)
    reg.gauge("rows", doc, (key,), collect=lambda: [((label,), 3)])

    text = reg.render().encode("utf-8").decode("utf-8")
    assert "# HELP requests_total Requests\n" in text
    assert 'requests_total{key="健康"} 2\n' in text
    assert 'rows{key="健康"} 3\n' in text
    assert "\nwing_metrics_collector_errors_total{" not in text


def test_collector_row_protocol_failures_leave_following_rows_intact():
    class WrongArity(tuple):
        def __iter__(self):
            return iter(("unexpected", "extra"))

    class BadNumber(float):
        def __float__(self):
            raise RuntimeError("cannot convert")

    class BadRow:
        def __iter__(self):
            raise RuntimeError("cannot unpack")

    rows = [
        (("first",), 1),
        (WrongArity(("bad",)), 2),
        (("bad_number",), BadNumber(3)),
        BadRow(),
        (("last",), 4),
    ]
    reg = Registry()
    reg.gauge(
        "rows",
        "Rows",
        ("key",),
        collect=lambda: cast(list[tuple[tuple[str, ...], float]], rows),
    )
    text = reg.render()
    assert text.count("\nrows{") == 2
    assert 'rows{key="first"} 1\n' in text
    assert 'rows{key="last"} 4\n' in text
    assert 'wing_metrics_collector_errors_total{collector="rows"} 3\n' in text


def test_counter_read_rejects_negative_and_nan_values():
    reg = Registry()
    values = iter((-1, nan, 0, 1))
    reg.counter("cpu_seconds_total", "CPU time", read=lambda: next(values))
    reg.gauge("temperature", "Temperature", read=lambda: -1)

    first, second, third, fourth = (reg.render() for _ in range(4))
    for failed_scrape in (first, second):
        assert "\ncpu_seconds_total " not in failed_scrape
        assert "\ntemperature -1\n" in failed_scrape
    assert (
        'wing_metrics_collector_errors_total{collector="cpu_seconds_total"} 1\n'
        in first
    )
    assert (
        'wing_metrics_collector_errors_total{collector="cpu_seconds_total"} 2\n'
        in second
    )
    assert "\ncpu_seconds_total 0\n" in third
    assert "\ncpu_seconds_total 1\n" in fourth
    assert (
        'wing_metrics_collector_errors_total{collector="cpu_seconds_total"} 2\n'
        in fourth
    )
