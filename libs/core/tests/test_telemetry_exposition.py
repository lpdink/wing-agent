from collections.abc import Iterator
from math import inf, nan
from unittest.mock import patch

from wing.telemetry import Registry, exposition, render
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


def test_mixed_families_prometheus_text_golden():
    reg = Registry()
    counter = reg.counter("requests_total", "Requests", ("src", "dst"))
    latency = reg.histogram(
        "latency_seconds", "Latency", ("dst", "src"), buckets=(1, 2)
    )
    unlabelled = reg.histogram("queue_seconds", "Queue time", buckets=(0,))
    reg.histogram("empty_seconds", "No observations", buckets=(1, 2))

    label = '中}"\\\n文'
    counter.inc(src=label, dst=label)
    counter.inc(src="other", dst=label)
    for value in (0.5, 2, 3):
        latency.observe(value, src=label, dst=label)
    unlabelled.observe(0)
    unlabelled.observe(1)

    assert (
        reg.render()
        == r"""# HELP wing_metrics_series_dropped_total Series dropped because the metric family reached its limit
# TYPE wing_metrics_series_dropped_total counter
# HELP wing_metrics_collector_errors_total Errors while collecting metric samples
# TYPE wing_metrics_collector_errors_total counter
# HELP requests_total Requests
# TYPE requests_total counter
requests_total{src="中}\"\\\n文",dst="中}\"\\\n文"} 1
requests_total{src="other",dst="中}\"\\\n文"} 1
# HELP latency_seconds Latency
# TYPE latency_seconds histogram
latency_seconds_bucket{dst="中}\"\\\n文",src="中}\"\\\n文",le="1"} 1
latency_seconds_bucket{dst="中}\"\\\n文",src="中}\"\\\n文",le="2"} 2
latency_seconds_bucket{dst="中}\"\\\n文",src="中}\"\\\n文",le="+Inf"} 3
latency_seconds_sum{dst="中}\"\\\n文",src="中}\"\\\n文"} 5.5
latency_seconds_count{dst="中}\"\\\n文",src="中}\"\\\n文"} 3
# HELP queue_seconds Queue time
# TYPE queue_seconds histogram
queue_seconds_bucket{le="0"} 1
queue_seconds_bucket{le="+Inf"} 2
queue_seconds_sum 1
queue_seconds_count 2
# HELP empty_seconds No observations
# TYPE empty_seconds histogram
"""
    )


def test_scrapes_reuse_labels_and_format_only_populated_samples():
    reg = Registry()
    counter = reg.counter("requests_total", "Requests", ("src", "dst"))
    latency = reg.histogram(
        "latency_seconds", "Latency", ("dst", "src"), buckets=(1, 2)
    )
    unlabelled = reg.histogram("queue_seconds", "Queue time", buckets=(0,))
    gauge = reg.gauge("sessions_live", "Live sessions", ("state",))
    reg.histogram("empty_seconds", "No observations", buckets=(1, 2, 3))

    for count in (1, 2):
        counter.inc(src="x", dst="x")
        latency.observe(1, src="x", dst="x")
        unlabelled.observe(1)
        gauge.set(count, state="idle")
        with (
            patch.object(reg, "_snapshots", wraps=reg._snapshots) as snapshots,
            patch.object(exposition, "_labels", wraps=exposition._labels) as labels,
            patch.object(exposition, "_pair", wraps=exposition._pair) as pairs,
            patch.object(exposition, "_number", wraps=exposition._number) as numbers,
        ):
            text = reg.render()

        snapshots.assert_called_once_with()
        assert labels.call_count == 4
        assert pairs.call_count == 3
        assert numbers.call_count == 7
        assert f'\nrequests_total{{src="x",dst="x"}} {count}\n' in text
        assert f'\nlatency_seconds_bucket{{dst="x",src="x",le="1"}} {count}\n' in text
        assert f'\nlatency_seconds_count{{dst="x",src="x"}} {count}\n' in text
        assert f'\nqueue_seconds_bucket{{le="+Inf"}} {count}\n' in text
        assert f'\nsessions_live{{state="idle"}} {count}\n' in text


def test_collected_string_subclasses_preserve_label_text():
    class UnhashableLabel(str):
        __hash__ = None

    class CaseInsensitiveLabel(str):
        def __eq__(self, other: object) -> bool:
            if not isinstance(other, CaseInsensitiveLabel):
                return NotImplemented
            return self.casefold() == other.casefold()

        def __hash__(self) -> int:
            return hash(self.casefold())

    reg = Registry()
    reg.gauge("healthy", "Healthy", read=lambda: 2)
    reg.gauge(
        "upper",
        "Upper",
        ("model", "side"),
        collect=lambda: [((CaseInsensitiveLabel("API"), "local"), 1)],
    )
    reg.gauge(
        "lower",
        "Lower",
        ("model", "side"),
        collect=lambda: [((CaseInsensitiveLabel("api"), "local"), 1)],
    )
    reg.gauge(
        "unhashable",
        "Unhashable",
        ("model", "side"),
        collect=lambda: [((UnhashableLabel("模型"), "local"), 1)],
    )

    text = reg.render()
    assert "\nhealthy 2\n" in text
    assert '\nupper{model="API",side="local"} 1\n' in text
    assert '\nlower{model="api",side="local"} 1\n' in text
    assert '\nunhashable{model="模型",side="local"} 1\n' in text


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
        raise RuntimeError("iteration failed")

    reg.gauge("read_failed", "Read failed", read=broken)
    reg.gauge("collect_failed", "Collect failed", ("key",), collect=broken)
    reg.gauge("partial", "Partial collector", ("key",), collect=partly_broken)
    reg.gauge(
        "wrong_arity",
        "Incorrect label count",
        ("key",),
        collect=lambda: [(("good",), 1), (("bad", "extra"), 2)],
    )
    reg.gauge("other", "Other", read=lambda: 2)

    text = reg.render()
    assert "\nread_failed " not in text
    assert "\ncollect_failed{" not in text
    assert 'wing_metrics_collector_errors_total{collector="read_failed"} 1\n' in text
    assert 'wing_metrics_collector_errors_total{collector="collect_failed"} 1\n' in text
    assert 'wing_metrics_collector_errors_total{collector="partial"} 1\n' in text
    assert "\npartial{" not in text
    assert 'wing_metrics_collector_errors_total{collector="wrong_arity"} 1\n' in text
    assert "\nwrong_arity{" not in text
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
        "rows", "Rows", ("key",), collect=lambda: [(("good",), 2), (("bad\ud800",), 1)]
    )

    response = Response(reg.render(), media_type="text/plain; version=0.0.4")
    text = bytes(response.body).decode("utf-8")
    assert 'requests_total{model="健康"} 1\n' in text
    assert "configured" not in text
    assert "\nduration_seconds_bucket{" not in text
    assert "\nrows{" not in text
    assert 'wing_metrics_collector_errors_total{collector="rows"} 1\n' in text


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
