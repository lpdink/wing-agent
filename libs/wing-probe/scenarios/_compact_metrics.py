import pytest

from _metrics_helpers import scrape_metrics

from wing_probe import Probe, Script, Turn
from wing_probe.metrics_text import MetricsText


def assert_compaction_delta(
    before: MetricsText,
    after: MetricsText,
    *,
    mode: str,
    started: int = 0,
    generation: str | None = None,
    output_format: str | None = None,
    disposition: str | None = None,
) -> None:
    mode_labels = (("mode", mode),)
    expected = {}
    if started:
        expected["wing_compaction_started_total", mode_labels] = started
    if generation is not None:
        expected[
            "wing_compaction_generation_total", (*mode_labels, ("outcome", generation))
        ] = 1
        expected["wing_compaction_duration_seconds_count", mode_labels] = 1
    if output_format is not None:
        expected[
            "wing_compaction_output_total", (("format", output_format), *mode_labels)
        ] = 1
    if disposition is not None:
        expected["wing_compactions_total", (*mode_labels, ("outcome", disposition))] = 1

    families = {
        "wing_compaction_started_total",
        "wing_compaction_generation_total",
        "wing_compaction_output_total",
        "wing_compaction_duration_seconds_count",
        "wing_compactions_total",
    }
    actual = {}
    for key in before.samples.keys() | after.samples.keys():
        name, labels = key
        if name in families and ("mode", mode) in labels:
            old = before.samples[key].value if key in before.samples else 0
            new = after.samples[key].value if key in after.samples else 0
            if new != old:
                actual[key] = new - old
    assert actual == expected


async def compaction_metrics(probe: Probe) -> MetricsText:
    return await scrape_metrics(probe.driver_required.http)


def register_compaction_script(
    probe: Probe,
    monkeypatch: pytest.MonkeyPatch,
    model: str,
    chat_turns: list[Turn],
    *compact_turns: Turn,
) -> None:
    """Give racing chat and compaction requests separate fake-provider scripts."""
    probe.register(model, Script(*chat_turns))
    compact_script = Script(*compact_turns)
    scripts = probe.provider.scripts
    consume_chat = scripts.consume

    def consume(request_model: str) -> tuple[Turn, int]:
        # FakeProvider records each request immediately before consuming its script.
        if request_model == model and not probe.requests.last(model).stream:
            return compact_script.consume(model=model)
        return consume_chat(request_model)

    monkeypatch.setattr(scripts, "consume", consume)
