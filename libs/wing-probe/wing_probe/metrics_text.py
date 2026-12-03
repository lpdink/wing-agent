"""Independent parser for Prometheus text exposition format 0.0.4."""

from __future__ import annotations

import re
from collections.abc import Mapping
from dataclasses import dataclass, replace
from math import isfinite

_METRIC_NAME = r"[a-zA-Z_:][a-zA-Z0-9_:]*"
_LABEL_NAME = r"[a-zA-Z_][a-zA-Z0-9_]*"
_QUOTED = r'"(?:[^"\\]|\\.)*"'
_LABEL = re.compile(rf"[ \t]*({_LABEL_NAME})[ \t]*=[ \t]*({_QUOTED})[ \t]*")
_SAMPLE = re.compile(
    rf"({_METRIC_NAME})(?:[ \t]*\{{((?:[^\"{{}}]|{_QUOTED})*)\}}[ \t]*|[ \t]+)"
    r"(\S+)(?:[ \t]+([+-]?[0-9]+))?[ \t]*"
)
_DIRECTIVE = re.compile(rf"#[ \t]*(HELP|TYPE)[ \t]+({_METRIC_NAME})(?:[ \t]+(.*))?")
_DIRECTIVE_START = re.compile(r"#[ \t]*(?:HELP|TYPE)(?:[ \t]|$)")
_ESCAPE = re.compile(r"\\(.)?")
_NUMBER = re.compile(r"[+-]?(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+)(?:[eE][+-]?[0-9]+)?")
_SPECIAL_FLOAT = re.compile(r"nan|[+-]?inf(?:inity)?", re.IGNORECASE | re.ASCII)
_TYPES = {"counter", "gauge", "histogram", "summary", "untyped"}
_FAMILY_SUFFIXES = {
    "histogram": ("_bucket", "_sum", "_count"),
    "summary": ("_sum", "_count"),
}

Labels = tuple[tuple[str, str], ...]
Series = tuple[str, Labels]


@dataclass(frozen=True)
class Sample:
    value: float
    timestamp: int | None = None


@dataclass(frozen=True)
class Family:
    help: str | None = None
    kind: str | None = None


@dataclass(frozen=True)
class MetricsText:
    samples: Mapping[Series, Sample]
    _families: Mapping[str, Family]

    def families(self) -> Mapping[str, Family]:
        """Return explicit HELP and TYPE declarations, including empty families."""
        return self._families

    def value(self, name: str, /, **labels: str) -> float:
        """Look up the value for an exact series. Missing samples raise KeyError."""
        return self.samples[name, tuple(sorted(labels.items()))].value


def _unescape(text: str, *, quotes: bool = False) -> str:
    escapes = {"n": "\n", "\\": "\\"}
    if quotes:
        escapes['"'] = '"'

    def decode(match: re.Match[str]) -> str:
        escaped = match.group(1)
        if escaped is None or escaped not in escapes:
            raise ValueError(f"invalid escape {match[0]!r}")
        return escapes[escaped]

    return _ESCAPE.sub(decode, text)


def _labels(text: str) -> Labels:
    labels: dict[str, str] = {}
    offset = 0
    while text[offset:].strip(" \t"):
        match = _LABEL.match(text, offset)
        if match is None:
            raise ValueError("invalid label assignment")
        name, quoted = match.groups()
        if name in labels:
            raise ValueError(f"duplicate label {name!r}")
        labels[name] = _unescape(quoted[1:-1], quotes=True)
        offset = match.end()
        if offset == len(text):
            break
        if text[offset] != ",":
            raise ValueError("expected a comma between labels")
        offset += 1
    return tuple(sorted(labels.items()))


def _parse_sample(line: str) -> tuple[Series, Sample]:
    match = _SAMPLE.fullmatch(line)
    if match is None:
        raise ValueError("invalid sample syntax")
    name, labels, value_text, timestamp_text = match.groups()
    special = _SPECIAL_FLOAT.fullmatch(value_text)
    if special is None and _NUMBER.fullmatch(value_text) is None:
        raise ValueError(f"invalid sample value {value_text!r}")
    value = float(value_text)
    if special is None and not isfinite(value):
        raise ValueError(f"sample value out of float64 range: {value_text!r}")
    timestamp = int(timestamp_text) if timestamp_text is not None else None
    if timestamp is not None and not -(2**63) <= timestamp < 2**63:
        raise ValueError(f"timestamp out of int64 range: {timestamp_text!r}")
    return (name, _labels(labels or "")), Sample(value, timestamp)


def _parse_directive(
    line: str, families: dict[str, Family], first_samples: Mapping[str, int]
) -> None:
    if not _DIRECTIVE_START.match(line):
        return
    match = _DIRECTIVE.fullmatch(line)
    if match is None:
        raise ValueError("invalid HELP or TYPE declaration")
    directive, name, value = match.groups()
    family = families.get(name, Family())
    if directive == "HELP":
        if family.help is not None:
            raise ValueError(f"duplicate HELP for {name!r}")
        families[name] = replace(family, help=_unescape(value or ""))
        return

    kind = (value or "").rstrip(" \t")
    if kind not in _TYPES:
        raise ValueError(f"invalid metric type {kind!r}")
    if family.kind is not None:
        raise ValueError(f"duplicate TYPE for {name!r}")
    sample_names = [name]
    for suffix in _FAMILY_SUFFIXES.get(kind, ()):
        companion = name + suffix
        if companion not in families:
            sample_names.append(companion)
    for sample_name in sample_names:
        if sample_name in first_samples:
            raise ValueError(
                f"TYPE for {name!r} follows sample {sample_name!r} "
                f"on line {first_samples[sample_name]}"
            )
    families[name] = replace(family, kind=kind)


def parse(text: str) -> MetricsText:
    """Parse a complete scrape, preserving histogram and summary sample names."""
    if text and not text.endswith("\n"):
        raise ValueError("metrics text must end with a newline")
    samples: dict[Series, Sample] = {}
    families: dict[str, Family] = {}
    first_samples: dict[str, int] = {}
    for number, raw_line in enumerate(text.split("\n"), start=1):
        line = raw_line.lstrip(" \t")
        if not line:
            continue
        try:
            if line.startswith("#"):
                _parse_directive(line, families, first_samples)
            else:
                series, sample = _parse_sample(line)
                if series in samples:
                    raise ValueError(f"duplicate sample {series!r}")
                samples[series] = sample
                first_samples.setdefault(series[0], number)
        except ValueError as exc:
            raise ValueError(f"metrics line {number}: {exc}") from exc
    return MetricsText(samples, families)
