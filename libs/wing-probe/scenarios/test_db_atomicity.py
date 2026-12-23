"""SQLite 回滚审计事务后，公开用量仍与实际落盘的流水一致。"""

from __future__ import annotations

import asyncio
import sqlite3
from contextlib import closing
from pathlib import Path

import pytest
from _metrics_helpers import scrape_metrics

from wing_probe import Probe, Turn, Usage, read_only_connect

ATOMICITY_MODEL = "probe/db-atomicity"


async def _assert_audit_matches_usage(
    probe: Probe, db_path: Path, *, prompts: list[int], messages: int
) -> None:
    body = await probe.driver_required.http.request(
        "GET", "/api/usage", params={"since": "all"}
    )
    with closing(read_only_connect(db_path)) as conn:
        tokens = [
            row["prompt_tokens"]
            for row in conn.execute(
                "SELECT prompt_tokens FROM audit_llm_call ORDER BY id"
            )
        ]
        user_messages = conn.execute(
            "SELECT count(*) FROM audit_user_message"
        ).fetchone()[0]
    assert tokens == prompts
    assert user_messages == messages

    totals = body["totals"]
    assert (totals["llm_calls"], totals["prompt_tokens"], totals["user_messages"]) == (
        len(tokens),
        sum(tokens),
        user_messages,
    )


@pytest.mark.probe_env(models=[ATOMICITY_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_audit_rollback_does_not_leave_phantom_usage(probe: Probe) -> None:
    probe.register(
        ATOMICITY_MODEL,
        Turn.of(text="first", usage=Usage(prompt_tokens=101, completion_tokens=1)),
        Turn.of(text="second", usage=Usage(prompt_tokens=202, completion_tokens=1)),
    )
    session = await probe.session(model=ATOMICITY_MODEL, yolo=True)
    db_path = probe.env.wing_home / "core" / "wing.db"

    await _assert_audit_matches_usage(probe, db_path, prompts=[], messages=0)
    with closing(read_only_connect(db_path)) as conn:
        meta = conn.execute(
            "SELECT built FROM usage_rollup_meta WHERE id = 1"
        ).fetchone()
        assert meta is not None and meta[0] == 1, meta

    http = probe.driver_required.http
    write_failed = (
        "wing_errors_total",
        (("component", "db"), ("kind", "write_failed")),
    )
    before = (await scrape_metrics(http)).samples.get(write_failed)
    with closing(sqlite3.connect(db_path, isolation_level=None)) as conn:
        conn.execute(
            "CREATE TRIGGER probe_fail_llm BEFORE INSERT ON audit_llm_call "
            "BEGIN SELECT RAISE(ROLLBACK, 'forced audit rollback'); END"
        )
        try:
            with probe.provider.hold_first_content(ATOMICITY_MODEL) as reached:
                await session.send("trigger audit rollback")
                await asyncio.wait_for(reached.wait(), 5)
                await _assert_audit_matches_usage(
                    probe, db_path, prompts=[], messages=1
                )
            failed_audit = await session.watch.expect("turn_result")
            assert failed_audit.data["subtype"] == "success", failed_audit.data
            assert failed_audit.data["usage"]["input_tokens"] == 101
            await _assert_audit_matches_usage(probe, db_path, prompts=[], messages=1)
            after = (await scrape_metrics(http)).samples[write_failed].value
            # 用户消息已单独提交，单行写和块外补写各失败一次。
            assert after - (before.value if before is not None else 0) == 2
        finally:
            conn.execute("DROP TRIGGER probe_fail_llm")

    recovered = await session.chat("verify audit recovery")
    assert recovered.data["subtype"] == "success", recovered.data
    assert recovered.data["usage"]["input_tokens"] == 202
    session.watch.assert_never("error")
    await _assert_audit_matches_usage(probe, db_path, prompts=[202], messages=2)
