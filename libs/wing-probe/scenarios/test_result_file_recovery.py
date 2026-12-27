"""Spill quota and workspace reads across filesystem failures and repair."""

from __future__ import annotations

import asyncio
import os
import time
from collections.abc import Generator
from contextlib import contextmanager
from pathlib import Path

import pytest
from _metrics_helpers import scrape_metrics

from wing_probe import DriverHttp, DriverHttpError, Probe, ProbeEnv

pytestmark = pytest.mark.asyncio


@contextmanager
def _block_directory(path: Path, access: int) -> Generator[bool, None, None]:
    original = path.stat().st_mode
    path.chmod(0o500 if access == os.W_OK else 0o000)
    try:
        if not os.access(path, access):
            yield True
            return
        # Privileged processes can bypass mode bits. A link loop still fails on open.
        saved = path.rename(path.with_suffix(".saved"))
        try:
            path.symlink_to(path.name, target_is_directory=True)
            yield False
        finally:
            path.unlink(missing_ok=True)
            saved.rename(path)
    finally:
        path.chmod(original)


async def _assert_sweep(env: ProbeEnv, *, failed: bool) -> None:
    labels = (("job", "spill-retention"),)
    failure = ("wing_background_job_failures_total", labels)
    success = ("wing_background_job_last_success_timestamp_seconds", labels)
    http = DriverHttp(env.gateway_url)
    async with http, asyncio.timeout(10):
        delay = 0.025
        while True:
            samples = (await scrape_metrics(http)).samples
            if failure in samples or success in samples:
                break
            await asyncio.sleep(delay)
            delay = min(0.25, delay * 2)
    if failed:
        assert samples[failure].value == 1 and success not in samples
    else:
        assert samples[success].value > 0 and failure not in samples


async def test_spill_quota_recovers_after_failed_sweep(tmp_path: Path) -> None:
    env = ProbeEnv(tmp_path)
    directory = env.wing_home / "core" / "tmp"
    directory.mkdir(parents=True)
    oldest = directory / "wing_truncated_z.txt"
    oldest.write_bytes(b"x")
    older = time.time() - 3600
    os.utime(oldest, (older, older))
    # wing.background.spill_retention.MAX_BYTES and Go storage.spillMaxSize are 256 MiB.
    # The oldest byte puts us over quota. Both survivors must remain at equality.
    survivors = [directory / f"wing_truncated_{name}.txt" for name in ("a", "b")]
    for path in survivors:
        with path.open("wb") as file:
            file.truncate(128 << 20)
    foreign = directory / "other.txt"
    foreign.write_bytes(b"unrelated")
    link = directory / "wing_truncated_link.txt"
    link.symlink_to(foreign.name)

    try:
        await env.start_provider()
        with _block_directory(directory, os.W_OK):
            await env.start_gateway()
            await _assert_sweep(env, failed=True)
        assert oldest.read_bytes() == b"x"
        assert all(path.stat().st_size == 128 << 20 for path in survivors)
        await env.restart_gateway()
        await _assert_sweep(env, failed=False)
        assert not oldest.exists()
        assert all(path.stat().st_size == 128 << 20 for path in survivors)
        assert link.readlink() == Path(foreign.name)
        assert foreign.read_bytes() == b"unrelated"
    finally:
        await env.stop()


async def test_workspace_list_and_read_recover_after_access_restored(
    probe: Probe,
) -> None:
    http = probe.driver_required.http
    directory = probe.workspace / "reports"
    directory.mkdir()
    report = directory / "result.txt"
    report.write_bytes(b"private result")
    neighbor = probe.workspace / "public.txt"
    neighbor.write_bytes(b"public")
    read, listing = "/api/workspace/read", "/api/workspace/list"

    with _block_directory(directory, os.R_OK) as denied:
        expected = (403, "forbidden") if denied else (400, "bad_request")
        for route, path in ((listing, directory), (read, report)):
            with pytest.raises(DriverHttpError) as exc:
                await http.request("GET", route, params={"path": str(path)})
            call = exc.value.call
            assert (call.status, call.response["error"]) == expected
            assert "private result" not in call.text
        _, body = await http.request_raw("GET", read, params={"path": str(neighbor)})
        assert body == b"public"

    page = await http.request("GET", listing, params={"path": str(directory)})
    (entry,) = page["entries"]
    assert entry["path"] == str(report)
    _, body = await http.request_raw("GET", read, params={"path": entry["path"]})
    assert body == b"private result" and entry["size"] == len(body)
