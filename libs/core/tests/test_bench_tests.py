"""基准脚本对旧汇总脚本文本回退的失败判定。"""

from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[3] / "scripts" / "bench_tests.py"


def _checkout(tmp_path: Path, progress: str) -> Path:
    checkout = tmp_path / "checkout"
    scripts = checkout / "scripts"
    scripts.mkdir(parents=True)
    collector = scripts / "collect_output.sh"
    collector.write_text(
        f"#!/bin/bash\nprintf '%b' {progress!r}\nexit 1\n", encoding="utf-8"
    )
    collector.chmod(0o755)
    return checkout


def _run(checkout: Path, *extra: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [
            sys.executable,
            str(SCRIPT),
            "--tree",
            str(checkout),
            "--no-warm",
            "--repeat",
            "1",
            "--allow-load",
            "--pause",
            "0",
            *extra,
        ],
        capture_output=True,
        text=True,
        env={**os.environ, "PYTHONPATH": ""},
        check=False,
    )


def test_known_text_failure_can_continue_with_allow_red(tmp_path: Path) -> None:
    checkout = _checkout(
        tmp_path,
        "  └ python 失败（exit=7），用时 1s\\n",
    )

    run = _run(checkout, "--allow-red")

    assert run.returncode == 0, run.stdout + run.stderr
    assert "第 1 轮：python" in run.stdout


@pytest.mark.parametrize(
    "progress",
    [
        "  └ python 完成，用时 1s\\n",
        "  └ python 失败（未知原因），用时 1s\\n",
    ],
)
def test_nonzero_process_without_identified_failure_aborts(
    tmp_path: Path, progress: str
) -> None:
    checkout = _checkout(tmp_path, progress)

    run = _run(checkout, "--allow-red")

    assert run.returncode != 0
    assert "没有识别失败组" in run.stderr
