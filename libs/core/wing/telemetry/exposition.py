"""Prometheus text exposition format 0.0.4."""

from __future__ import annotations

from itertools import accumulate
from math import inf, isnan
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from .registry import Counter, Gauge, Histogram, Registry


def _escape_text(text: str) -> str:
    return text.replace("\\", "\\\\").replace("\n", "\\n")


def _labels(names: tuple[str, ...], values: tuple[str, ...]) -> str:
    if not names:
        return ""
    pairs = [
        name + '="' + _escape_text(value).replace('"', '\\"') + '"'
        for name, value in zip(names, values, strict=True)
    ]
    return "{" + ",".join(pairs) + "}"


def _number(value: float) -> str:
    if isinstance(value, int) or value.is_integer():
        return str(int(value))
    if isnan(value):
        return "NaN"
    if value == inf:
        return "+Inf"
    if value == -inf:
        return "-Inf"
    return repr(value)


def _histogram_samples(family: Histogram) -> list[str]:
    bucket_labels = family.labels + ("le",)
    bounds = tuple(_number(bound) for bound in family.buckets) + ("+Inf",)
    lines: list[str] = []
    for key, counts, total in family._snapshot():
        count = 0
        for bound, count in zip(bounds, accumulate(counts), strict=True):
            labels = _labels(bucket_labels, (*key, bound))
            lines.append(f"{family.name}_bucket{labels} {count}")
        labels = _labels(family.labels, key)
        lines.append(f"{family.name}_sum{labels} {_number(total)}")
        lines.append(f"{family.name}_count{labels} {count}")
    return lines


def _render_family(reg: Registry, family: Counter | Gauge | Histogram) -> str:
    lines = [
        f"# HELP {family.name} {_escape_text(family.doc)}",
        f"# TYPE {family.name} {family.kind}",
    ]
    if family.kind == "histogram":
        lines.extend(_histogram_samples(family))
    else:
        lines.extend(
            f"{family.name}{_labels(family.labels, key)} {_number(value)}"
            for key, value in family._snapshot(reg._collector_errors)
        )
    return "\n".join(lines) + "\n"


def render(reg: Registry) -> str:
    families = reg.families()
    # Collect first so self-metrics report this scrape's failures in declaration order.
    internal = (reg._series_dropped, reg._collector_errors)
    blocks = {
        family.name: _render_family(reg, family)
        for family in families
        if family not in internal
    }
    return "".join(
        blocks.get(family.name) or _render_family(reg, family) for family in families
    )
