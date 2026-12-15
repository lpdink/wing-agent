"""Prometheus text exposition format 0.0.4."""

from __future__ import annotations

from itertools import accumulate
from math import inf, isnan

from .registry import Registry, _HistogramSnapshot, _ScalarSnapshot


def _escape_text(text: str) -> str:
    return text.replace("\\", "\\\\").replace("\n", "\\n")


_LabelPairs = dict[tuple[str, str], str]


def _pair(name: str, value: str) -> str:
    return name + '="' + _escape_text(value).replace('"', '\\"') + '"'


def _labels(names: tuple[str, ...], values: tuple[str, ...], pairs: _LabelPairs) -> str:
    if not names:
        return ""
    if len(names) == len(values) == 1:
        return "{" + _pair(names[0], values[0]) + "}"
    parts: list[str] = []
    for pair in zip(names, values, strict=True):
        # String subclasses can customize hashing, equality, or escaping.
        if type(pair[0]) is type(pair[1]) is str:
            text = pairs.get(pair)
            if text is None:
                text = pairs[pair] = _pair(*pair)
        else:
            text = _pair(*pair)
        parts.append(text)
    return "{" + ",".join(parts) + "}"


def _number(value: float) -> str:
    if value.is_integer():
        return str(int(value))
    if isnan(value):
        return "NaN"
    if value == inf:
        return "+Inf"
    if value == -inf:
        return "-Inf"
    return repr(value)


def _append_histogram(
    lines: list[str], snapshot: _HistogramSnapshot, pairs: _LabelPairs
) -> None:
    family = snapshot.family
    name = family.name
    bounds = tuple(_number(bound) for bound in family.buckets) + ("+Inf",)
    for key, counts, total in snapshot.samples:
        labels = _labels(family.labels, key, pairs)
        prefix = labels[:-1] + "," if labels else "{"
        count = 0
        for bound, count in zip(bounds, accumulate(counts), strict=True):
            lines.append(f'{name}_bucket{prefix}le="{bound}"}} {count}\n')
        lines.append(
            f"{name}_sum{labels} {_number(total)}\n{name}_count{labels} {count}\n"
        )


def _render_family(
    snapshot: _ScalarSnapshot | _HistogramSnapshot, pairs: _LabelPairs
) -> str:
    family = snapshot.family
    name = family.name
    header = f"# HELP {name} {_escape_text(family.doc)}\n# TYPE {name} {family.kind}\n"
    if not snapshot.samples:
        return header
    lines = [header]
    if isinstance(snapshot, _HistogramSnapshot):
        _append_histogram(lines, snapshot, pairs)
    else:
        for key, value in snapshot.samples:
            labels = _labels(family.labels, key, pairs)
            lines.append(f"{name}{labels} {_number(value)}\n")
    return "".join(lines)


def render(reg: Registry) -> str:
    pairs: _LabelPairs = {}
    return "".join(_render_family(snapshot, pairs) for snapshot in reg._snapshots())
