from collections.abc import Iterator
from math import inf, nan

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
    reg.gauge(
        "in_setup", "Setup suppresses live data", ("status",), collect=lambda: None
    )
    loadavg: Collect = lambda: [(("1m",), 1.5), (("5m",), 2)]
    reg.gauge("loadavg", "Load average", ("period",), collect=loadavg)

    first, second, third = (reg.render() for _ in range(3))
    assert "\ncpu_seconds_total " not in first
    assert "\ncpu_seconds_total 0\n" in second
    assert "\ncpu_seconds_total 1.25\n" in third
    assert "\noptional " not in third
    assert "\nin_setup{" not in third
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
