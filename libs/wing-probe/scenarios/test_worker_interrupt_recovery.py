"""A cancellation-resistant user hook must leave the session recoverable."""

import asyncio
import re

import pytest
from _metrics_helpers import scrape_metrics

from wing_probe import Probe, Turn

MODEL = "probe/worker-interrupt-recovery"


@pytest.mark.probe_env(models=[MODEL], hooks=["hooks/*.py"])
@pytest.mark.asyncio
async def test_interrupt_reports_a_stalled_worker_and_renews_after_late_exit(
    probe: Probe,
) -> None:
    hook_dir = probe.env.root / "hooks"
    hook_dir.mkdir()
    (hook_dir / "interrupt_fixture.py").write_text(
        """\
import asyncio
from pathlib import Path
from wing.hooks import hooks


@hooks.on("before_user_message")
async def wait_for_release(value, **context):
    if value != "hold this input":
        return
    Path("worker-hook-started").touch()
    while not Path("worker-hook-release").exists():
        try:
            await asyncio.sleep(0.01)
        except asyncio.CancelledError:
            pass
""",
        encoding="utf-8",
    )
    driver = probe.driver_required
    assert (await driver.http.request("POST", "/api/system/reload"))["ok"]
    probe.register(MODEL, Turn.of(text="recovered"))
    session = await probe.session(model=MODEL)
    await session.send("hold this input")
    started = probe.env.root / "worker-hook-started"
    release = probe.env.root / "worker-hook-release"

    try:
        async with asyncio.timeout(10):
            while not started.exists():
                await asyncio.sleep(0.05)
        await session.interrupt()
        notice = await session.watch.expect("notice", where={"level": "error"})
        assert "worker" in notice.data["message"]
        log = (probe.env.wing_home / "core" / "logs" / "new.log").read_text(
            encoding="utf-8"
        )
        assert re.search(r"stack=\[.*interrupt_fixture\.py:\d+:wait_for_release", log)
        scraped = await scrape_metrics(driver.http)
        assert (
            scraped.value("wing_errors_total", component="worker", kind="undead") == 1
        )
        assert probe.requests.count(MODEL) == 0
    finally:
        release.touch()

    assert (await session.chat("resume after hook released")).data[
        "result"
    ] == "recovered"
    [request] = probe.requests.by_model(MODEL)
    assert request.context().texts("user") == ["resume after hook released"]
    assert [message["content"] for message in probe.history(session).messages()] == [
        "resume after hook released",
        "recovered",
    ]
