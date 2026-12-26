"""Generation retry budgets follow the provider that survived reload."""

from __future__ import annotations

import asyncio

import pytest
import yaml
from aiohttp.web import Request

from wing_probe import Probe, Session, Turn

MODEL = "probe/provider-retry-policy"
NEXT_MODEL = "probe/provider-retry-next"


def _retry_notices(session: Session) -> list[tuple[int, int, float]]:
    return [
        (event.data["attempt"], event.data["max_attempts"], event.data["retry_in_s"])
        for event in session.watch.events("notice")
        if "attempt" in event.data
    ]


@pytest.mark.parametrize(
    ("old_retries", "warm"),
    [
        pytest.param(
            1,
            True,
            marks=pytest.mark.probe_env(
                models=[MODEL],
                provider_extra={"max_retries": 1, "max_retry_delay": 0.125},
            ),
            id="surviving-retry",
        ),
        pytest.param(
            0,
            True,
            marks=pytest.mark.probe_env(
                models=[MODEL],
                provider_extra={"max_retries": 0, "max_retry_delay": 0.125},
            ),
            id="surviving-single-attempt",
        ),
        pytest.param(
            1,
            False,
            marks=pytest.mark.probe_env(
                models=[MODEL],
                provider_extra={"max_retries": 1, "max_retry_delay": 0.125},
            ),
            id="startup-before-first-request",
        ),
    ],
)
@pytest.mark.asyncio
async def test_generation_retry_survives_failed_reload(
    probe: Probe, old_retries: int, warm: bool
) -> None:
    seed = [Turn.of(text="seed")] if warm else []
    probe.register(MODEL, *seed, Turn.of(), Turn.of(text="valid retry"))
    session = await probe.session(model=MODEL)
    if warm:
        assert (await session.chat("bind the provider")).data["result"] == "seed"
    else:
        assert (await session.info())["api_url"] == probe.provider.base_url
    assert probe.requests.count(MODEL) == int(warm)

    path = probe.env.config_path
    config = yaml.safe_load(path.read_text(encoding="utf-8"))
    config["providers"][0].update(
        base_url="http://[::1", max_retries=1 - old_retries, max_retry_delay=0.375
    )
    path.write_text(yaml.safe_dump(config), encoding="utf-8")
    reload = await probe.driver_required.http.reload()
    assert reload["ok"] is False
    assert (
        next(item for item in reload["results"] if item["name"] == "provider")["ok"]
        is False
    )

    await session.send("try an empty completion")
    result = (await session.watch.expect("turn_result")).data
    if old_retries:
        assert result["subtype"] == "success" and result["result"] == "valid retry", (
            result
        )
        assert _retry_notices(session) == [(1, 1, 0.125)]
    else:
        assert result["subtype"] == "error_during_execution", result
        assert "InvalidGenerationError" in str(result["errors"]), result
        assert _retry_notices(session) == []
    assert probe.requests.count(MODEL) == int(warm) + 1 + old_retries, (
        probe.requests.summary()
    )


@pytest.mark.probe_env(
    models=[MODEL],
    provider_extra={"max_retries": 0, "max_retry_delay": 0},
    extra_providers=[{"name": "next", "models": [{"name": NEXT_MODEL}]}],
)
@pytest.mark.asyncio
async def test_removed_provider_keeps_its_generation_budget(probe: Probe) -> None:
    probe.register(
        MODEL, Turn.of(text="seed"), Turn.of(), Turn.of(text="extra request")
    )
    session = await probe.session(model=MODEL)
    assert (await session.chat("bind the provider")).data["result"] == "seed"

    path = probe.env.config_path
    config = yaml.safe_load(path.read_text(encoding="utf-8"))
    config["providers"] = config["providers"][1:]
    config["agents"][0]["model"] = NEXT_MODEL
    path.write_text(yaml.safe_dump(config), encoding="utf-8")
    http = probe.driver_required.http
    assert (await http.reload())["ok"] is True
    assert [
        item["provider"]
        for item in (await http.request("GET", "/api/models"))["providers"]
    ] == ["next"]

    await session.send("use the retained instance")
    result = (await session.watch.expect("turn_result")).data
    assert result["subtype"] == "error_during_execution", result
    assert "InvalidGenerationError" in str(result["errors"]), result
    assert probe.requests.count(MODEL) == 2 and probe.requests.count(NEXT_MODEL) == 0
    assert _retry_notices(session) == []


@pytest.mark.probe_env(
    models=[MODEL], provider_extra={"max_retries": 1, "max_retry_delay": 0}
)
@pytest.mark.asyncio
async def test_generation_snapshots_budget_and_resolves_each_attempt(
    probe: Probe, monkeypatch: pytest.MonkeyPatch
) -> None:
    reached = asyncio.Event()
    resume = asyncio.Event()
    wait_delay = probe.provider._wait_delay

    async def hold_first_attempt(request: Request, seconds: float) -> None:
        if seconds == 1:
            reached.set()
            await resume.wait()
        else:
            await wait_delay(request, seconds)

    monkeypatch.setattr(probe.provider, "_wait_delay", hold_first_attempt)
    probe.register(
        MODEL,
        Turn.of(header_delay=1),
        Turn.of(),
        Turn.of(),
        Turn.of(),
        Turn.of(text="next turn"),
    )
    session = await probe.session(model=MODEL)
    await session.send("start with the old budget")
    try:
        await asyncio.wait_for(reached.wait(), timeout=5)
        path = probe.env.config_path
        config = yaml.safe_load(path.read_text(encoding="utf-8"))
        config["providers"][0].update(
            extra_body={"enable_thinking": False}, max_retries=2, max_retry_delay=0.375
        )
        path.write_text(yaml.safe_dump(config), encoding="utf-8")
        assert (await probe.driver_required.http.reload())["ok"] is True
    finally:
        resume.set()

    result = (await session.watch.expect("turn_result")).data
    assert result["subtype"] == "error_during_execution", result
    assert "InvalidGenerationError" in str(result["errors"]), result
    assert _retry_notices(session) == [(1, 1, 0.0)]
    assert [req.body["enable_thinking"] for req in probe.requests_for(MODEL)] == [
        True,
        False,
    ]
    await session.watch.expect("done")
    assert (await session.chat("use the new instance")).data["result"] == "next turn"
    assert _retry_notices(session) == [(1, 1, 0.0), (1, 2, 0.375), (2, 2, 0.375)]
    assert probe.requests.count(MODEL) == 5
