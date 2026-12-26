"""Filesystem snapshots for probe side-effect assertions."""

import re
from datetime import date
from hashlib import sha256
from pathlib import Path

_LOG_DIR = Path("wing_home/core/logs")
_DAILY_LOG = re.compile(r"wing_([0-9]{4}-[0-9]{2}-[0-9]{2})\.log")


def _is_runtime_log(relative: Path) -> bool:
    if relative == Path("gateway.log"):
        return True
    if relative.parent != _LOG_DIR:
        return False
    if relative.name == "new.log":
        return True
    daily = _DAILY_LOG.fullmatch(relative.name)
    if daily is None:
        return False
    try:
        date.fromisoformat(daily[1])
    except ValueError:
        return False
    return True


def snapshot_probe_state(root: Path) -> dict[Path, tuple[int, int, str | None] | None]:
    """Capture persisted probe state while allowing gateway logs to rotate."""
    snapshot = {}
    for path in root.rglob("*"):
        relative = path.relative_to(root)
        if _is_runtime_log(relative):
            continue
        if relative == _LOG_DIR and path.is_dir():
            # Record the directory and its business files even when logs rotate.
            snapshot[relative] = None
            continue
        stat = path.stat()
        digest = sha256(path.read_bytes()).hexdigest() if path.is_file() else None
        snapshot[relative] = (stat.st_size, stat.st_mtime_ns, digest)
    return snapshot
