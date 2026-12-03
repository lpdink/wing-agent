from concurrent.futures import ThreadPoolExecutor
from math import inf
from threading import Barrier

import pytest

from wing.telemetry import Counter, Gauge, Histogram, Registry, registry
from wing.telemetry.registry import DEFAULT_BUCKETS, MAX_SERIES_PER_FAMILY


@pytest.mark.parametrize(
    "name", ["", "9metric", "metric-name", "metric.name", "metric\n"]
)
def test_rejects_invalid_metric_names(name):
    with pytest.raises(ValueError, match="Invalid metric name"):
        Registry().gauge(name, "A gauge")


def test_registry_declares_unique_family_and_sample_names():
    reg = Registry()
    with pytest.raises(ValueError, match="must end with _total"):
        reg.counter("requests", "Requests")

    counter = reg.counter(":requests_total", "Requests")
    with pytest.raises(ValueError, match="Duplicate metric name"):
        reg.gauge(counter.name, "A gauge")

    histogram = reg.histogram("latency_seconds", "Latency")
    assert histogram.buckets == DEFAULT_BUCKETS
    with pytest.raises(ValueError, match="Duplicate metric name"):
        reg.gauge("latency_seconds_bucket", "Buckets")

    gauge = reg.gauge("elsewhere_count", "Count")
    with pytest.raises(ValueError, match="Duplicate metric name"):
        reg.histogram("elsewhere", "Elsewhere")
    assert reg.families()[2:] == (counter, histogram, gauge)


@pytest.mark.parametrize(
    "labels", [("region", "region"), ("9region",), ("__region",), ("le",)]
)
def test_rejects_invalid_histogram_label_names(labels):
    with pytest.raises(ValueError, match="Invalid label names"):
        Histogram("latency_seconds", "Latency", labels)


def test_updates_require_exact_declared_label_keys():
    reg = Registry()
    counter = reg.counter("requests_total", "Requests", ("provider", "model"))
    gauge = reg.gauge("inflight", "In-flight calls", ("provider", "model"))
    histogram = reg.histogram("latency_seconds", "Latency", ("provider", "model"))
    for update in (counter.inc, gauge.set, gauge.add, histogram.observe):
        with pytest.raises(ValueError, match="expects labels"):
            update(1, provider="example")
        with pytest.raises(ValueError, match="expects labels"):
            update(1, provider="example", model="small", extra="unexpected")
        with pytest.raises(ValueError, match="expects labels"):
            update(1, provider="example", extra="unexpected")
        update(1, model="small", provider="example")
    assert 'inflight{provider="example",model="small"} 2\n' in reg.render()
    with pytest.raises(ValueError, match="expects labels"):
        reg.counter("unlabeled_total", "Unlabeled").inc(unexpected="extra")


def test_counter_rejects_decreasing_or_nan_updates():
    reg = Registry()
    counter = reg.counter("requests_total", "Requests")
    counter.inc(5)
    for amount in (-1, float("nan")):
        with pytest.raises(ValueError, match="nonnegative"):
            counter.inc(amount)
    assert "\nrequests_total 5\n" in reg.render()


def test_integer_updates_keep_precision_between_snapshots():
    reg = Registry()
    counter = reg.counter("requests_total", "Requests")
    gauge = reg.gauge("resources", "Resources")
    counter.inc(2**53)
    gauge.set(2**53)

    for offset in range(1, 5):
        counter.inc()
        gauge.add(1)
        projected = int(float(2**53 + offset))
        text = reg.render()
        assert f"\nrequests_total {projected}\n" in text
        assert f"\nresources {projected}\n" in text


def test_scalar_snapshot_projects_integer_overflow_without_losing_totals():
    reg = Registry()
    counter = reg.counter("requests_total", "Requests")
    gauge = reg.gauge("resources", "Resources")
    magnitude = 2**1023
    for _ in range(2):
        counter.inc(magnitude)
        gauge.add(-magnitude)

    assert tuple(counter._snapshot(reg._collector_errors)) == (((), inf),)
    assert tuple(gauge._snapshot(reg._collector_errors)) == (((), -inf),)
    assert counter._series[()] == 2 * magnitude
    assert gauge._series[()] == -2 * magnitude


@pytest.mark.parametrize(
    "bounds", [(), (1, 1), (2, 1), (1, float("inf")), (float("nan"),)]
)
def test_rejects_invalid_histogram_bounds(bounds):
    with pytest.raises(ValueError, match="strictly increasing"):
        Histogram("latency_seconds", "Latency", buckets=bounds)


def test_callback_families_require_unambiguous_configuration():
    for factory, name in ((Counter, "example_total"), (Gauge, "example")):
        with pytest.raises(ValueError, match="read requires an unlabeled metric"):
            factory(name, "Example", ("name",), read=lambda: 1)
    with pytest.raises(ValueError, match="collect requires declared labels"):
        Gauge("example", "Example", collect=lambda: ())
    with pytest.raises(ValueError, match="no collect callback"):
        Gauge("example", "Example", read=lambda: 1, collect=lambda: ())
    with pytest.raises(ValueError, match="scrape callback"):
        Counter("example_total", "Example", read=lambda: 1).inc()
    with pytest.raises(ValueError, match="scrape callback"):
        Gauge("example", "Example", read=lambda: 1).set(1)
    with pytest.raises(ValueError, match="scrape callback"):
        Gauge("example", "Example", ("key",), collect=lambda: ()).add(1, key="a")


def test_concurrent_counter_updates_are_exact():
    reg = Registry()
    counter = reg.counter("requests_total", "Requests", ("provider",))
    start = Barrier(8)

    def increment():
        start.wait(timeout=10)
        for _ in range(10_000):
            counter.inc(provider="example")

    with ThreadPoolExecutor(max_workers=8) as pool:
        futures = [pool.submit(increment) for _ in range(8)]
        for future in futures:
            future.result()
    assert 'requests_total{provider="example"} 80000\n' in reg.render()


@pytest.mark.parametrize("kind", ["counter", "gauge", "histogram"])
def test_over_capacity_drops_only_new_series_and_warns_once(kind, caplog):
    reg = Registry()
    if kind == "counter":
        name = "example_total"
        update = reg.counter(name, "Example", ("key",)).inc
        sample_name = name
    elif kind == "gauge":
        name = "example"
        update = reg.gauge(name, "Example", ("key",)).add
        sample_name = name
    else:
        name = "example"
        update = reg.histogram(name, "Example", ("key",)).observe
        sample_name = name + "_count"

    assert MAX_SERIES_PER_FAMILY == 512
    for idx in range(512):
        update(1, key=str(idx))
    update(1, key="512")
    update(1, key="513")
    update(1, key="0")

    text = reg.render()
    assert text.count(f"\n{sample_name}{{") == 512
    assert f'{sample_name}{{key="0"}} 2\n' in text
    assert 'key="512"' not in text
    assert f'wing_metrics_series_dropped_total{{family="{name}"}} 2\n' in text
    assert caplog.messages == [f"Metric {name} reached its 512 series limit"]


def _global_drop_samples():
    return tuple(registry._series_dropped._snapshot(registry._collector_errors))


def test_overflow_in_dropped_series_counter_stays_local(caplog):
    reg = Registry()
    dropped = reg.families()[0]
    assert isinstance(dropped, Counter)
    name = dropped.name
    original = _global_drop_samples()
    for idx in range(MAX_SERIES_PER_FAMILY + 1):
        dropped.inc(family=f"family_{idx}")
    assert reg.render().count(f"\n{name}{{") == MAX_SERIES_PER_FAMILY
    assert _global_drop_samples() == original
    assert caplog.messages == [f"Metric {name} reached its 512 series limit"]


def test_reset_clears_stored_values_and_preserves_declarations():
    reg = Registry()
    counter = reg.counter("requests_total", "Requests")
    gauge = reg.gauge("inflight", "In-flight calls")
    histogram = reg.histogram("latency_seconds", "Latency")
    reg.gauge("ready", "Ready", read=lambda: 1)
    counter.inc()
    gauge.add(1)
    histogram.observe(3)
    families = reg.families()
    reg.reset()
    assert reg.families() == families
    text = reg.render()
    assert "\nrequests_total " not in text
    assert "\ninflight " not in text
    assert "\nlatency_seconds_count " not in text
    assert "\nready 1\n" in text
    counter.inc()
    assert "\nrequests_total 1\n" in reg.render()


def test_family_declaration_is_read_only():
    reg = Registry()
    histogram = reg.histogram("duration_seconds", "Duration", ("scope",), buckets=(1,))
    for attribute, value in (
        ("name", "new"),
        ("doc", "New doc"),
        ("labels", ("other",)),
        ("buckets", (2, 3)),
        ("kind", "gauge"),
    ):
        with pytest.raises(AttributeError):
            setattr(histogram, attribute, value)
    histogram.observe(0.5, scope="local")
    assert 'duration_seconds_bucket{scope="local",le="1"} 1\n' in reg.render()


def test_direct_instrument_overflow_leaves_global_registry_untouched(caplog):
    counter = Counter("standalone_total", "Standalone", ("key",))
    original = _global_drop_samples()
    for idx in range(MAX_SERIES_PER_FAMILY + 1):
        counter.inc(key=str(idx))
    assert _global_drop_samples() == original
    assert caplog.messages == ["Metric standalone_total reached its 512 series limit"]


@pytest.mark.parametrize("kind", ["counter", "histogram"])
def test_bad_utf8_is_rejected_before_quota_accounting(kind, caplog):
    reg = Registry()
    if kind == "counter":
        name = "example_total"
        update = reg.counter(name, "Example", ("key",)).inc
        sample_name = name
    else:
        name = "example"
        update = reg.histogram(name, "Example", ("key",), buckets=(1,)).observe
        sample_name = name + "_count"

    update(1, key="invalid\ud800")
    for idx in range(MAX_SERIES_PER_FAMILY):
        update(1, key=str(idx))
    update(1, key="invalid\ud800")
    update(1, key="0")
    update(1, key="overflow")

    text = reg.render()
    assert text.count(f"\n{sample_name}{{") == MAX_SERIES_PER_FAMILY
    assert f'{sample_name}{{key="0"}} 2\n' in text
    assert "invalid" not in text
    assert f'wing_metrics_series_dropped_total{{family="{name}"}} 1\n' in text
    assert caplog.messages == [
        f"Metric {name} rejected a label that is not valid UTF-8",
        f"Metric {name} reached its 512 series limit",
    ]
