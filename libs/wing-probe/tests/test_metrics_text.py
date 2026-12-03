from __future__ import annotations

from math import inf, isnan

import pytest

from wing_probe.metrics_text import Family, Sample, parse

GOLDEN = r"""# an ordinary comment
# HELP requests_total Requests from C:\\logs\nAcross lines
# TYPE requests_total counter
requests_total{route="/a,b={c}", note="say \"你好\"\\n\nnext"} 12 1733100000000

# HELP latency_seconds Request latency
# TYPE latency_seconds histogram
latency_seconds_bucket{route="",le="0.1"} 1
latency_seconds_bucket{le="+Inf", route="",} 2
latency_seconds_sum{route=""} 3.5e-01
latency_seconds_count{route=""} 2
# HELP empty_metric No samples yet
# TYPE empty_metric gauge
# TYPE temperature gauge
temperature -2.5
untyped{} +Inf
"""


def test_golden_text_decodes_to_samples_and_families() -> None:
    scrape = parse(GOLDEN)

    assert scrape.families() == {
        "requests_total": Family("Requests from C:\\logs\nAcross lines", "counter"),
        "latency_seconds": Family("Request latency", "histogram"),
        "empty_metric": Family("No samples yet", "gauge"),
        "temperature": Family(kind="gauge"),
    }
    assert scrape.samples == {
        ("requests_total", (("note", 'say "你好"\\n\nnext'), ("route", "/a,b={c}"))): (
            Sample(12, 1733100000000)
        ),
        ("latency_seconds_bucket", (("le", "0.1"), ("route", ""))): Sample(1),
        ("latency_seconds_bucket", (("le", "+Inf"), ("route", ""))): Sample(2),
        ("latency_seconds_sum", (("route", ""),)): Sample(0.35),
        ("latency_seconds_count", (("route", ""),)): Sample(2),
        ("temperature", ()): Sample(-2.5),
        ("untyped", ()): Sample(inf),
    }
    assert scrape.value("latency_seconds_bucket", route="", le="+Inf") == 2
    with pytest.raises(KeyError):
        scrape.value("latency_seconds_bucket", le="+Inf")


def test_closed_label_set_marks_value_boundary() -> None:
    scrape = parse('tagged{name="one",self="two"}1\nempty{}-2\nplain 3\n')

    assert scrape.value("tagged", name="one", self="two") == 1
    assert scrape.value("empty") == -2
    assert scrape.value("plain") == 3


def test_companion_name_can_have_its_own_type() -> None:
    scrape = parse(
        "# TYPE latency_count gauge\nlatency_count 1\n"
        '# TYPE latency histogram\nlatency_bucket{le="+Inf"} 2\n'
    )

    assert scrape.families()["latency_count"].kind == "gauge"
    assert scrape.value("latency_count") == 1
    assert scrape.value("latency_bucket", le="+Inf") == 2


def test_special_values_and_text_whitespace() -> None:
    scrape = parse(
        "\t # comment\n\t\n\tnegative\t-Inf\t -9223372036854775808\t\n"
        "invalid \tNaN\npositive +Infinity +9223372036854775807\n"
    )

    assert scrape.samples["negative", ()] == Sample(-inf, -(2**63))
    assert scrape.samples["positive", ()] == Sample(inf, 2**63 - 1)
    assert isnan(scrape.value("invalid"))
    assert parse("").samples == {}


@pytest.mark.parametrize(
    ("text", "error"),
    [
        ("metric 1", "must end with a newline"),
        ("metric1\n", "invalid sample syntax"),
        ('metric{tag="one",tag="two"} 1\n', "duplicate label"),
        ('metric{a="1",b="2"} 1\nmetric{b="2",a="1"} 2\n', "line 2: duplicate sample"),
        ('metric{tag="one" other="two"} 1\n', "expected a comma"),
        ('metric{tag="unterminated} 1\n', "invalid sample syntax"),
        ('metric{tag="\\r"} 1\n', "invalid escape"),
        ("metric 1_000\n", "invalid sample value"),
        ("metric 1e999\n", "out of float64 range"),
        ("metric 1 0.5\n", "invalid sample syntax"),
        ("metric 1 9223372036854775808\n", "out of int64 range"),
        ("# HELP metric bad\\q\n", "invalid escape"),
        ("# HELP metric one\n# HELP metric two\n", "duplicate HELP"),
        ("# TYPE metric gauge\n# TYPE metric gauge\n", "duplicate TYPE"),
        ("# TYPE metric bogus\n", "invalid metric type"),
        ("# TYPE\n", "invalid HELP or TYPE declaration"),
    ],
)
def test_rejects_malformed_text(text: str, error: str) -> None:
    with pytest.raises(ValueError, match=error):
        parse(text)


@pytest.mark.parametrize(
    ("sample", "kind"),
    [
        ("measurement 1", "counter"),
        ('measurement_bucket{le="+Inf"} 1', "histogram"),
        ("measurement_sum 1", "histogram"),
        ("measurement_count 1", "histogram"),
        ('measurement{quantile="0.5"} 1', "summary"),
        ("measurement_count 1", "summary"),
    ],
)
def test_type_must_precede_its_first_sample(sample: str, kind: str) -> None:
    with pytest.raises(
        ValueError, match=r"line 2: TYPE .* follows sample .* on line 1"
    ):
        parse(f"{sample}\n# TYPE measurement {kind}\n")
