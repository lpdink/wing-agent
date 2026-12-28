"""Scrape compaction admission, completion and tokens from a real gateway."""

import pytest
from _metrics_helpers import scrape_metrics

from wing_probe import Probe, Turn, Usage

MODEL = "probe/data-compaction"


@pytest.mark.probe_env(models=[MODEL])
@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("prompt_counts", "expected_totals"),
    [
        ((45, 10**308, 10**308, 45, 10**309), (45, 45, 45, 90, 90)),
        ((2**53, 1, 1, 1, 1), tuple(float(2**53 + offset) for offset in range(5))),
    ],
    ids=["outliers", "float64-integer-boundary"],
)
async def test_compaction_usage_and_metrics(
    probe: Probe, prompt_counts: tuple[int, ...], expected_totals: tuple[float, ...]
) -> None:
    probe.register(
        MODEL,
        Turn.of(text="reply"),
        *(
            Turn.of(text=f"<summary>summary {index}</summary>", usage=Usage(tokens, 7))
            for index, tokens in enumerate(prompt_counts, 1)
        ),
    )
    session = await probe.session(model=MODEL)
    assert (await session.chat("prepare a summary")).data["subtype"] == "success"
    for index, (tokens, total) in enumerate(
        zip(prompt_counts, expected_totals, strict=True), 1
    ):
        assert await session.compact() == {
            "ok": True,
            "original_tokens": tokens,
            "compressed_tokens": 7,
        }
        await session.watch.expect("compact_done")
        scrape = await scrape_metrics(probe.driver_required.http)
        assert scrape.value("wing_compaction_started_total", mode="manual") == index
        assert (
            scrape.value("wing_compaction_duration_seconds_count", mode="manual")
            == index
        )
        assert (
            scrape.value("wing_compactions_total", mode="manual", outcome="applied")
            == index
        )
        assert (
            scrape.value("wing_compaction_tokens_total", mode="manual", kind="prompt")
            == total
        )
        assert (
            scrape.value(
                "wing_compaction_tokens_total", mode="manual", kind="completion"
            )
            == 7 * index
        )
