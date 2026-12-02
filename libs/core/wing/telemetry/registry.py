"""Thread-safe, process-local Prometheus instruments and declaration registry."""

from __future__ import annotations

import logging
import re
from bisect import bisect_left
from collections.abc import Callable, Iterable
from dataclasses import dataclass
from math import isfinite, isnan
from threading import Lock
from typing import Literal

from .exposition import render

Reader = Callable[[], float | int | None]
_ScalarSample = tuple[tuple[str, ...], float]
Collect = Callable[[], Iterable[_ScalarSample]]
_OptionalCollect = Callable[[], Iterable[_ScalarSample] | None]
DEFAULT_BUCKETS: tuple[float, ...] = (
    0.005,
    0.01,
    0.025,
    0.05,
    0.1,
    0.25,
    0.5,
    1,
    2.5,
    5,
    10,
    30,
    60,
)
MAX_SERIES_PER_FAMILY = 512

_log = logging.getLogger(__name__)
_METRIC_NAME = re.compile(r"[a-zA-Z_:][a-zA-Z0-9_:]*")
_LABEL_NAME = re.compile(r"[a-zA-Z_][a-zA-Z0-9_]*")


class _Family[T]:
    def __init__(
        self,
        name: str,
        doc: str,
        labels: tuple[str, ...],
        reserved_labels: tuple[str, ...],
    ) -> None:
        if not _METRIC_NAME.fullmatch(name):
            raise ValueError(f"Invalid metric name: {name!r}")
        if len(set(labels)) != len(labels) or any(
            not _LABEL_NAME.fullmatch(label)
            or label.startswith("__")
            or label in reserved_labels
            for label in labels
        ):
            raise ValueError(f"Invalid label names for {name}: {labels!r}")
        self.name = name
        self.doc = doc
        self.labels = labels
        self._series: dict[tuple[str, ...], T] = {}
        self._lock = Lock()
        self._drop_counter: Counter | None = None
        self._warned_dropped = False

    def _key(self, labels: dict[str, str]) -> tuple[str, ...]:
        if not self.labels and not labels:
            return ()
        if len(labels) == len(self.labels):
            try:
                return tuple(labels[name] for name in self.labels)
            except KeyError:
                pass
        raise ValueError(f"{self.name} expects labels {self.labels!r}")

    def _validate_label_values(self, key: tuple[str, ...]) -> None:
        if any(not isinstance(value, str) for value in key):
            raise ValueError(f"{self.name} requires string label values")

    def _report_dropped(self) -> None:
        counter = self._drop_counter or registry._series_dropped
        if self is not counter:
            counter.inc(family=self.name)
        with self._lock:
            warn = not self._warned_dropped
            self._warned_dropped = True
        if warn:
            _log.warning(
                "Metric %s reached its %d series limit",
                self.name,
                MAX_SERIES_PER_FAMILY,
            )

    def _reset(self) -> None:
        with self._lock:
            self._series.clear()
            self._warned_dropped = False


class _Scalar(_Family[float]):
    def __init__(
        self,
        name: str,
        doc: str,
        labels: tuple[str, ...],
        reserved_labels: tuple[str, ...],
        read: Reader | None,
        collect: _OptionalCollect | None = None,
    ) -> None:
        super().__init__(name, doc, labels, reserved_labels)
        if read is not None and (labels or collect is not None):
            raise ValueError(
                "read requires an unlabeled metric and no collect callback"
            )
        if collect is not None and not labels:
            raise ValueError("collect requires declared labels")
        self._read = read
        self._collect = collect

    def _update(self, value: float, labels: dict[str, str], *, add: bool) -> None:
        key = self._key(labels)
        if self._read is not None or self._collect is not None:
            raise ValueError(f"{self.name} is supplied by a scrape callback")
        with self._lock:
            current = self._series.get(key)
            if current is not None:
                self._series[key] = current + value if add else value
                return
            if len(self._series) < MAX_SERIES_PER_FAMILY:
                self._validate_label_values(key)
                self._series[key] = value
                return
        self._report_dropped()

    def _snapshot(self, collector_errors: Counter) -> Iterable[_ScalarSample]:
        if self._collect is not None:
            return self._collect_snapshot(collector_errors)
        if self._read is not None:
            try:
                value = self._read()
                if value is not None:
                    if not isinstance(value, (int, float)):
                        raise ValueError("Collector value must be numeric")
                    return (((), value),)
            except Exception:
                collector_errors.inc(collector=self.name)
            return ()
        with self._lock:
            return tuple(self._series.items())

    def _collect_snapshot(self, collector_errors: Counter) -> Iterable[_ScalarSample]:
        assert self._collect is not None
        seen: set[tuple[str, ...]] = set()
        try:
            rows = self._collect()
            if rows is None:
                return
            for row in rows:
                try:
                    key, value = row
                    if not isinstance(key, tuple) or len(key) != len(self.labels):
                        raise ValueError("Collector labels must match the declaration")
                    self._validate_label_values(key)
                    if key in seen or not isinstance(value, (int, float)):
                        raise ValueError("Collector series must be unique and numeric")
                except (TypeError, ValueError):
                    collector_errors.inc(collector=self.name)
                    continue
                if len(seen) >= MAX_SERIES_PER_FAMILY:
                    self._report_dropped()
                    continue
                seen.add(key)
                yield key, value
        except Exception:
            collector_errors.inc(collector=self.name)


class Counter(_Scalar):
    kind: Literal["counter"] = "counter"

    def __init__(
        self,
        name: str,
        doc: str,
        labels: tuple[str, ...] = (),
        *,
        read: Reader | None = None,
    ) -> None:
        if not name.endswith("_total"):
            raise ValueError(f"Counter name must end with _total: {name!r}")
        super().__init__(name, doc, labels, ("self", "amount"), read)

    def inc(self, amount: float = 1.0, **labels: str) -> None:
        if not amount >= 0:
            raise ValueError("Counter increments must be nonnegative")
        self._update(amount, labels, add=True)


class Gauge(_Scalar):
    kind: Literal["gauge"] = "gauge"

    def __init__(
        self,
        name: str,
        doc: str,
        labels: tuple[str, ...] = (),
        *,
        read: Reader | None = None,
        collect: _OptionalCollect | None = None,
    ) -> None:
        super().__init__(name, doc, labels, ("self", "value", "delta"), read, collect)

    def set(self, value: float | int, **labels: str) -> None:
        self._update(value, labels, add=False)

    def add(self, delta: float, **labels: str) -> None:
        self._update(delta, labels, add=True)


@dataclass
class _HistogramSeries:
    counts: list[int]
    total: float = 0


class Histogram(_Family[_HistogramSeries]):
    kind: Literal["histogram"] = "histogram"

    def __init__(
        self,
        name: str,
        doc: str,
        labels: tuple[str, ...] = (),
        *,
        buckets: tuple[float, ...] = DEFAULT_BUCKETS,
    ) -> None:
        super().__init__(name, doc, labels, ("self", "value", "le"))
        if (
            not buckets
            or not all(isfinite(bound) for bound in buckets)
            or any(left >= right for left, right in zip(buckets, buckets[1:]))
        ):
            raise ValueError("Histogram buckets must be finite and strictly increasing")
        self.buckets = buckets

    def observe(self, value: float, **labels: str) -> None:
        key = self._key(labels)
        if isnan(value):
            raise ValueError("Histogram observations cannot be NaN")
        # The last slot is the implicit +Inf bucket, including all overflow.
        bucket = bisect_left(self.buckets, value)
        with self._lock:
            series = self._series.get(key)
            if series is None and len(self._series) < MAX_SERIES_PER_FAMILY:
                self._validate_label_values(key)
                series = self._series[key] = _HistogramSeries(
                    [0] * (len(self.buckets) + 1)
                )
            if series is not None:
                series.counts[bucket] += 1
                series.total += value
                return
        self._report_dropped()

    def _snapshot(self) -> tuple[tuple[tuple[str, ...], tuple[int, ...], float], ...]:
        with self._lock:
            return tuple(
                (key, tuple(series.counts), series.total)
                for key, series in self._series.items()
            )


class Registry:
    def __init__(self) -> None:
        self._families: dict[str, Counter | Gauge | Histogram] = {}
        self._names: set[str] = set()
        self._lock = Lock()
        self._series_dropped = Counter(
            "wing_metrics_series_dropped_total",
            "Series dropped because the metric family reached its limit",
            ("family",),
        )
        self._register(self._series_dropped)
        self._collector_errors = self.counter(
            "wing_metrics_collector_errors_total",
            "Errors while collecting metric samples",
            ("collector",),
        )

    def _register[T: (Counter, Gauge, Histogram)](self, family: T) -> T:
        names = {family.name}
        if isinstance(family, Histogram):
            names.update(
                family.name + suffix for suffix in ("_bucket", "_sum", "_count")
            )
        with self._lock:
            conflicts = names & self._names
            if conflicts:
                raise ValueError(f"Duplicate metric name: {min(conflicts)}")
            family._drop_counter = self._series_dropped
            self._names.update(names)
            self._families[family.name] = family
        return family

    def counter(
        self,
        name: str,
        doc: str,
        labels: tuple[str, ...] = (),
        *,
        read: Reader | None = None,
    ) -> Counter:
        return self._register(Counter(name, doc, labels, read=read))

    def gauge(
        self,
        name: str,
        doc: str,
        labels: tuple[str, ...] = (),
        *,
        read: Reader | None = None,
        collect: _OptionalCollect | None = None,
    ) -> Gauge:
        return self._register(Gauge(name, doc, labels, read=read, collect=collect))

    def histogram(
        self,
        name: str,
        doc: str,
        labels: tuple[str, ...] = (),
        *,
        buckets: tuple[float, ...] = DEFAULT_BUCKETS,
    ) -> Histogram:
        return self._register(Histogram(name, doc, labels, buckets=buckets))

    def families(self) -> tuple[Counter | Gauge | Histogram, ...]:
        with self._lock:
            return tuple(self._families.values())

    def render(self) -> str:
        return render(self)

    def reset(self) -> None:
        """Clear stored samples for tests while retaining declarations and callbacks."""
        for family in self.families():
            family._reset()


registry = Registry()
