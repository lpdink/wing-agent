"""Thread-safe, process-local Prometheus instruments and declaration registry."""

from __future__ import annotations

import logging
import re
from bisect import bisect_left
from collections.abc import Callable, Iterable
from dataclasses import dataclass
from math import isfinite, isnan
from threading import Lock
from typing import ClassVar

Reader = Callable[[], float | int | None]
_ScalarSample = tuple[tuple[str, ...], float]
_CollectedRows = Iterable[_ScalarSample]
Collect = Callable[[], _CollectedRows]
# A runtime collector may also report that its data source is absent.
_OptionalCollect = Callable[[], _CollectedRows | None]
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


def _plain_text(value: str) -> str:
    if not isinstance(value, str):
        raise ValueError("Metric text must be a string")
    return str.__str__(value)


class _Family[T]:
    _kind: ClassVar[str]

    def __init__(
        self,
        name: str,
        doc: str,
        labels: tuple[str, ...],
        reserved_labels: tuple[str, ...],
    ) -> None:
        name = _plain_text(name)
        doc = _plain_text(doc)
        labels = tuple(_plain_text(label) for label in labels)
        if not _METRIC_NAME.fullmatch(name):
            raise ValueError(f"Invalid metric name: {name!r}")
        if len(set(labels)) != len(labels) or any(
            not _LABEL_NAME.fullmatch(label)
            or label.startswith("__")
            or label in reserved_labels
            for label in labels
        ):
            raise ValueError(f"Invalid label names for {name}: {labels!r}")
        doc.encode("utf-8")
        self._name = name
        self._doc = doc
        self._labels = labels
        self._series: dict[tuple[str, ...], T] = {}
        self._lock = Lock()
        self._drop_counter: Counter | None = None
        self._warned_dropped = False
        self._warned_invalid_labels = False

    @property
    def name(self) -> str:
        return self._name

    @property
    def doc(self) -> str:
        return self._doc

    @property
    def labels(self) -> tuple[str, ...]:
        return self._labels

    @property
    def kind(self) -> str:
        return self._kind

    def _key(self, labels: dict[str, str]) -> tuple[str, ...]:
        names = self._labels
        if len(labels) == len(names):
            try:
                if len(names) == 1:
                    value = labels[names[0]]
                    return (value if type(value) is str else _plain_text(value),)
                return tuple(_plain_text(labels[name]) for name in names)
            except KeyError:
                pass
        raise ValueError(f"{self.name} expects labels {names!r}")

    def _label_values_are_utf8(self, key: tuple[str, ...]) -> bool:
        try:
            for value in key:
                value.encode("utf-8")
        except UnicodeEncodeError:
            return False
        return True

    def _report_invalid_labels(self) -> None:
        with self._lock:
            if self._warned_invalid_labels:
                return
            self._warned_invalid_labels = True
        _log.warning("Metric %s rejected a label that is not valid UTF-8", self.name)

    def _report_dropped(self) -> None:
        counter = self._drop_counter
        # The drop counter itself falls back to its warning when it reaches capacity.
        if counter is not None and self is not counter:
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
            self._warned_invalid_labels = False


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
        if read is not None and (self._labels or collect is not None):
            raise ValueError(
                "read requires an unlabeled metric and no collect callback"
            )
        if collect is not None and not self._labels:
            raise ValueError("collect requires declared labels")
        self._read = read
        self._collect = collect
        self._has_callback = read is not None or collect is not None

    def _update(self, value: float, labels: dict[str, str], *, add: bool) -> None:
        key = self._key(labels) if labels or self._labels else ()
        if self._has_callback:
            raise ValueError(f"{self.name} is supplied by a scrape callback")
        if type(value) is not float:
            value = float(value)
        if self._kind == "counter" and not value >= 0:
            raise ValueError("Counter increments must be nonnegative")
        with self._lock:
            current = self._series.get(key)
            if current is not None:
                self._series[key] = current + value if add else value
                return
            valid_labels = self._label_values_are_utf8(key)
            if valid_labels and len(self._series) < MAX_SERIES_PER_FAMILY:
                self._series[key] = value
                return
        if valid_labels:
            self._report_dropped()
        else:
            self._report_invalid_labels()

    def _snapshot(self, collector_errors: Counter) -> Iterable[_ScalarSample]:
        if self._collect is not None:
            return self._collect_snapshot(collector_errors)
        if self._read is not None:
            try:
                value = self._read()
                if value is not None:
                    value = _collector_number(value)
                    if self._kind == "counter" and not value >= 0:
                        raise ValueError("Counter readings must be nonnegative")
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
                    raw_key, value = row
                    if not isinstance(raw_key, tuple):
                        raise ValueError("Collector labels must be a tuple")
                    key = tuple(_plain_text(label) for label in raw_key)
                    if len(key) != len(self._labels) or not self._label_values_are_utf8(
                        key
                    ):
                        raise ValueError("Collector labels must match the declaration")
                    if key in seen:
                        raise ValueError("Collector labels must be unique")
                    value = _collector_number(value)
                except Exception:
                    collector_errors.inc(collector=self.name)
                    continue
                if len(seen) >= MAX_SERIES_PER_FAMILY:
                    self._report_dropped()
                    continue
                seen.add(key)
                yield key, value
        except Exception:
            collector_errors.inc(collector=self.name)


def _collector_number(value: float) -> float:
    if not isinstance(value, (int, float)):
        raise ValueError("Collector value must be numeric")
    return float(value)


class Counter(_Scalar):
    _kind = "counter"

    def __init__(
        self,
        name: str,
        doc: str,
        labels: tuple[str, ...] = (),
        *,
        read: Reader | None = None,
    ) -> None:
        if not str.endswith(name, "_total"):
            raise ValueError(f"Counter name must end with _total: {name!r}")
        super().__init__(name, doc, labels, ("self", "amount"), read)

    def inc(self, amount: float = 1.0, **labels: str) -> None:
        self._update(amount, labels, add=True)


class Gauge(_Scalar):
    _kind = "gauge"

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
    total: float = 0.0


class Histogram(_Family[_HistogramSeries]):
    _kind = "histogram"

    def __init__(
        self,
        name: str,
        doc: str,
        labels: tuple[str, ...] = (),
        *,
        buckets: tuple[float, ...] = DEFAULT_BUCKETS,
    ) -> None:
        super().__init__(name, doc, labels, ("self", "value", "le"))
        try:
            bounds = tuple(float(bound) for bound in buckets)
        except OverflowError as exc:
            raise ValueError("Histogram buckets must fit in a float") from exc
        if (
            not bounds
            or not all(isfinite(bound) for bound in bounds)
            or any(left >= right for left, right in zip(bounds, bounds[1:]))
        ):
            raise ValueError("Histogram buckets must be finite and strictly increasing")
        self._buckets = bounds

    @property
    def buckets(self) -> tuple[float, ...]:
        return self._buckets

    def observe(self, value: float, **labels: str) -> None:
        key = self._key(labels) if labels or self._labels else ()
        if type(value) is not float:
            value = float(value)
        if isnan(value):
            raise ValueError("Histogram observations cannot be NaN")
        # The last slot is the implicit +Inf bucket, including all overflow.
        bucket = bisect_left(self._buckets, value)
        with self._lock:
            series = self._series.get(key)
            if series is None:
                valid_labels = self._label_values_are_utf8(key)
                if valid_labels and len(self._series) < MAX_SERIES_PER_FAMILY:
                    series = self._series[key] = _HistogramSeries(
                        [0] * (len(self._buckets) + 1)
                    )
            if series is not None:
                series.counts[bucket] += 1
                series.total += value
                return
        if valid_labels:
            self._report_dropped()
        else:
            self._report_invalid_labels()

    def _snapshot(self) -> tuple[tuple[tuple[str, ...], tuple[int, ...], float], ...]:
        with self._lock:
            return tuple(
                (key, tuple(series.counts), series.total)
                for key, series in self._series.items()
            )


@dataclass(frozen=True)
class _ScalarSnapshot:
    family: Counter | Gauge
    samples: tuple[_ScalarSample, ...]


@dataclass(frozen=True)
class _HistogramSnapshot:
    family: Histogram
    samples: tuple[tuple[tuple[str, ...], tuple[int, ...], float], ...]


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

    def _snapshots(self) -> tuple[_ScalarSnapshot | _HistogramSnapshot, ...]:
        families = self.families()
        internal = (self._series_dropped, self._collector_errors)
        snapshots: dict[
            Counter | Gauge | Histogram, _ScalarSnapshot | _HistogramSnapshot
        ] = {}
        for family in families:
            if isinstance(family, Histogram):
                snapshots[family] = _HistogramSnapshot(family, family._snapshot())
            elif family not in internal:
                snapshots[family] = _ScalarSnapshot(
                    family, tuple(family._snapshot(self._collector_errors))
                )
        # Include failures from this scrape while keeping the declaration order.
        for counter in internal:
            snapshots[counter] = _ScalarSnapshot(
                counter, tuple(counter._snapshot(self._collector_errors))
            )
        return tuple(snapshots[family] for family in families)

    def render(self) -> str:
        from .exposition import render

        return render(self)

    def reset(self) -> None:
        """Clear stored samples for tests while retaining declarations and callbacks."""
        for family in self.families():
            family._reset()


registry = Registry()
