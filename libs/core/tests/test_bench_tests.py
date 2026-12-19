"""基准脚本对旧汇总脚本文本回退和机器报告的失败判定。"""

from __future__ import annotations

import json
import os
import shlex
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
    progress = progress.replace("\\n", "\n")
    collector.write_text(
        f"#!/bin/bash\nprintf '%s' {shlex.quote(progress)}\nexit 1\n", encoding="utf-8"
    )
    collector.chmod(0o755)
    return checkout


def _report_checkout(tmp_path: Path, payload: str) -> Path:
    checkout = tmp_path / "checkout"
    scripts = checkout / "scripts"
    scripts.mkdir(parents=True)
    collector = scripts / "collect_output.sh"
    collector.write_text(
        f"#!/bin/bash\nprintf '%s' {shlex.quote(payload)} > \"$WING_TEST_REPORT\"\nexit 0\n",
        encoding="utf-8",
    )
    collector.chmod(0o755)
    return checkout


def _json_checkout(tmp_path: Path, report: dict[str, object]) -> Path:
    return _report_checkout(tmp_path, json.dumps(report, ensure_ascii=False))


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
        "  └ python 失败（exit=7），用时 1s\\n"
        "  └ probe 完成，用时 1s\\n"
        "  └ rust 完成，用时 1s\\n",
    )

    run = _run(checkout, "--allow-red")

    assert run.returncode == 0, run.stdout + run.stderr
    assert "第 1 轮：python" in run.stdout


def test_unknown_text_failure_is_kept_as_a_failure(tmp_path: Path) -> None:
    checkout = _checkout(
        tmp_path,
        "  └ python 失败（exit=7），用时 1s\\n"
        "  └ probe 失败（未知原因），用时 1s\\n"
        "  └ rust 完成，用时 1s\\n",
    )

    run = _run(checkout, "--allow-red")

    assert run.returncode == 0, run.stdout + run.stderr
    assert "第 1 轮：probe, python" in run.stdout


def test_text_exit_overflow_is_an_invalid_failure(tmp_path: Path) -> None:
    checkout = _checkout(
        tmp_path,
        "  └ python 失败（exit=256），用时 1s\\n"
        "  └ probe 完成，用时 1s\\n"
        "  └ rust 完成，用时 1s\\n",
    )

    run = _run(checkout, "--allow-red")

    assert run.returncode == 0, run.stdout + run.stderr
    assert "第 1 轮：python" in run.stdout


def test_nonzero_process_without_identified_failure_aborts(
    tmp_path: Path,
) -> None:
    checkout = _checkout(
        tmp_path,
        "  └ python 完成，用时 1s\\n"
        "  └ probe 完成，用时 1s\\n"
        "  └ rust 完成，用时 1s\\n",
    )

    run = _run(checkout, "--allow-red")

    assert run.returncode != 0
    assert "没有识别失败组" in run.stderr


@pytest.mark.parametrize(
    ("report", "message"),
    [
        (
            {"groups": [{"label": "python", "code": 0, "ms": 1, "stat": ""}]},
            "缺少组",
        ),
        (
            {
                "groups": [
                    {"label": "python", "code": 0, "ms": 1, "stat": ""},
                    {"label": "python", "code": 0, "ms": 1, "stat": ""},
                    {"label": "probe", "code": 0, "ms": 1, "stat": ""},
                    {"label": "rust", "code": 0, "ms": 1, "stat": ""},
                ]
            },
            "组重复",
        ),
        (
            {
                "groups": [
                    {"label": "python", "code": 0, "ms": 1},
                    {"label": "probe", "code": 0, "ms": 1, "stat": ""},
                    {"label": "rust", "code": 0, "ms": 1, "stat": ""},
                ]
            },
            "缺少字段",
        ),
        ({"groups": "invalid"}, "groups 必须是列表"),
        ({"groups": [1]}, "组条目必须是对象"),
        (
            {
                "groups": [
                    {"label": 1, "code": 0, "ms": 1, "stat": ""},
                    {"label": "probe", "code": 0, "ms": 1, "stat": ""},
                    {"label": "rust", "code": 0, "ms": 1, "stat": ""},
                ]
            },
            "组条目字段类型无效",
        ),
        (
            {
                "groups": [
                    {"label": "python", "code": True, "ms": 1, "stat": ""},
                    {"label": "probe", "code": 0, "ms": 1, "stat": ""},
                    {"label": "rust", "code": 0, "ms": 1, "stat": ""},
                ]
            },
            "组条目字段类型无效",
        ),
        (
            {
                "groups": [
                    {"label": "python", "code": 0, "ms": True, "stat": ""},
                    {"label": "probe", "code": 0, "ms": 1, "stat": ""},
                    {"label": "rust", "code": 0, "ms": 1, "stat": ""},
                ]
            },
            "组条目字段类型无效",
        ),
        (
            {
                "groups": [
                    {"label": "python", "code": 0, "ms": 1, "stat": 1},
                    {"label": "probe", "code": 0, "ms": 1, "stat": ""},
                    {"label": "rust", "code": 0, "ms": 1, "stat": ""},
                ]
            },
            "组条目字段类型无效",
        ),
        (
            {
                "groups": [
                    {"label": "python", "code": 0, "ms": -1, "stat": ""},
                    {"label": "probe", "code": 0, "ms": 1, "stat": ""},
                    {"label": "rust", "code": 0, "ms": 1, "stat": ""},
                ]
            },
            "组条目数值无效",
        ),
        (
            {
                "groups": [
                    {"label": "python", "code": 300, "ms": 1, "stat": ""},
                    {"label": "probe", "code": 0, "ms": 1, "stat": ""},
                    {"label": "rust", "code": 0, "ms": 1, "stat": ""},
                ]
            },
            "组条目数值无效",
        ),
        (
            {
                "groups": [
                    {"label": "python", "code": 0, "ms": 1, "stat": ""},
                    {"label": "probe", "code": 0, "ms": 1, "stat": ""},
                    {"label": "rust", "code": 0, "ms": 1, "stat": ""},
                    {"label": "other", "code": 0, "ms": 1, "stat": ""},
                ]
            },
            "多余组",
        ),
    ],
)
def test_invalid_machine_report_aborts(
    tmp_path: Path, report: dict[str, object], message: str
) -> None:
    checkout = _json_checkout(tmp_path, report)

    run = _run(checkout, "--allow-red")

    assert run.returncode != 0
    assert "机器报告无效" in run.stderr
    assert message in run.stderr


def test_invalid_json_report_does_not_use_text_fallback(tmp_path: Path) -> None:
    checkout = _report_checkout(tmp_path, "{")

    run = _run(checkout, "--allow-red")

    assert run.returncode != 0
    assert "机器报告不可解析" in run.stderr


def test_check_mode_validates_its_group_set(tmp_path: Path) -> None:
    checkout = _json_checkout(
        tmp_path,
        {
            "groups": [
                {"label": "python", "code": 0, "ms": 1, "stat": ""},
                {"label": "rust", "code": 0, "ms": 1, "stat": ""},
            ]
        },
    )

    run = _run(checkout, "--mode", "check")

    assert run.returncode == 0, run.stdout + run.stderr
