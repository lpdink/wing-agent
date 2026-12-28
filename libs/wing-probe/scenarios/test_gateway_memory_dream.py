"""Dream batches serialize across file sessions while main calls continue."""

from __future__ import annotations

import asyncio
import json

import pytest
import yaml

from wing_probe import Probe, Turn

FIRST_MODEL = "probe/dream-queue-first"
NEXT_MODEL = "probe/dream-queue-next"
ASIDE = {"purpose": "dream"}


@pytest.mark.asyncio
@pytest.mark.probe_env(models=[FIRST_MODEL, NEXT_MODEL])
async def test_dream_slot_holds_until_generation_finishes(probe: Probe) -> None:
    config = yaml.safe_load(probe.env.gateway_config_path().read_text())
    config["memory"] = {"dream_idle_seconds": 0.5}
    probe.env.config_text = yaml.safe_dump(config)
    await probe.restart_gateway()

    first = await probe.session(model=FIRST_MODEL)
    second = await probe.session(model=NEXT_MODEL)
    memory_only = await probe.session(model=NEXT_MODEL, backend="memory")
    probe.register(
        FIRST_MODEL,
        *(Turn.of(text=f"first {i}") for i in range(6)),
        Turn.of(text=json.dumps([{"summary": "first crystal", "content": "proof"}])),
    )
    probe.register(
        NEXT_MODEL,
        *(Turn.of(text=f"temporary {i}") for i in range(6)),
        *(Turn.of(text=f"second {i}") for i in range(6)),
        Turn.of(text=json.dumps([{"summary": "second crystal", "content": "proof"}])),
    )
    for i in range(6):
        await memory_only.chat(f"transient input {i}")
    await memory_only.watch.expect_none("aside_started", where=ASIDE, within=0.7)
    assert len(probe.requests_for(NEXT_MODEL)) == 6

    for i in range(6):
        await first.chat(f"first input {i}")
    with probe.provider.hold_first_content(FIRST_MODEL) as held:
        await asyncio.wait_for(held.wait(), timeout=8)
        await first.watch.expect("aside_started", where=ASIDE)
        for i in range(6):
            result = await second.chat(f"second input {i}")
            assert result.data["result"] == f"second {i}"
        await second.watch.expect_none("aside_started", where=ASIDE, within=0.7)
        assert len(probe.requests_for(NEXT_MODEL)) == 12
    await first.watch.expect("notice", where={"message": "记忆整理已保存 1 条。"})
    await second.watch.expect("aside_started", where=ASIDE)
    await second.watch.expect("notice", where={"message": "记忆整理已保存 1 条。"})

    page = await probe.driver_required.http.request(
        "POST", "/api/memory/list", body={"sources": ["dream"]}
    )
    assert [(hit["session_id"], hit["summary"]) for hit in page["items"]] == [
        (second.session_id, "second crystal"),
        (first.session_id, "first crystal"),
    ]
