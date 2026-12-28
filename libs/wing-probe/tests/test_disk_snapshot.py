"""Check probe snapshots against log rotation and business file edits."""

import os
from pathlib import Path

from wing_probe.disk_snapshot import snapshot_probe_state


def test_resolve_disk_snapshot_keeps_business_file_changes(tmp_path: Path) -> None:
    logs = tmp_path / "wing_home/core/logs"
    logs.mkdir(parents=True)
    gateway_log = tmp_path / "gateway.log"
    gateway_log.write_text("starting", encoding="utf-8")
    daily_log = logs / "wing_2026-12-26.log"
    daily_log.write_text("starting", encoding="utf-8")
    active_log = logs / "new.log"
    active_log.symlink_to(daily_log.name)
    business_files = (
        tmp_path / "wing_home/core/config.yaml",
        tmp_path / "sessions/resolved/metadata.json",
        tmp_path / "selected/gateway.log",
        tmp_path / "selected/wing_2026-12-26.log",
        logs / "wing_2026-02-30.log",
        logs / "wing_business.log",
        tmp_path / "creation-marker",
    )
    for path in business_files:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("original", encoding="utf-8")

    before = snapshot_probe_state(tmp_path)
    gateway_log.write_text("started", encoding="utf-8")
    daily_log.write_text("started", encoding="utf-8")
    rotated_log = logs / "wing_2026-12-27.log"
    rotated_log.write_text("rotated", encoding="utf-8")
    active_log.unlink()
    active_log.symlink_to(rotated_log.name)
    assert snapshot_probe_state(tmp_path) == before

    for path in business_files:
        relative = path.relative_to(tmp_path)
        stat = path.stat()
        path.write_text("modified", encoding="utf-8")
        os.utime(path, ns=(stat.st_atime_ns, stat.st_mtime_ns))
        assert snapshot_probe_state(tmp_path)[relative] != before[relative]
