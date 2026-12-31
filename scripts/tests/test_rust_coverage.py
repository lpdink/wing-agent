"""Exercise the CI coverage recipe without installing Rust or using a real cache."""

import os
import subprocess
from pathlib import Path

import pytest
from _repo_support import REPO_ROOT


@pytest.mark.parametrize(
    "case",
    ["pass", "custom-target", "unit", "integration", "clean", "metadata", "report"],
)
def test_coverage_groups(tmp_path: Path, case: str) -> None:
    cargo = tmp_path / "cargo"
    cargo.write_text(
        """#!/bin/sh
set -eu
case "$*" in
    'llvm-cov clean --workspace') echo clean >> "$LOG"; test "$CASE" != clean ;;
    'metadata --no-deps --format-version=1')
        test "$CASE" != metadata
        if test "$CASE" = custom-target; then
            echo '{"packages":[{"targets":[{"kind":["bench"],"test":true}]}]}'
            exit 0
        fi
        echo '{"packages":[{"targets":[
            {"kind":["lib"],"test":true}, {"kind":["bin"],"test":true},
            {"kind":["bench"],"test":false}, {"kind":["test"],"test":true,"name":"b"},
            {"kind":["test"],"test":true,"name":"a"}]},
            {"targets":[{"kind":["test"],"test":true,"name":"a"}]}]}' ;;
    'llvm-cov --workspace --no-report') echo workspace >> "$LOG" ;;
    'llvm-cov --workspace --no-report '*)
        shift 3
        echo "$*" >> "$LOG"
        case "$CASE $1" in
            'unit --lib'|'integration --test') echo 'rust test failed' >&2; exit 101 ;;
        esac ;;
    'llvm-cov report') echo report >> "$LOG"; test "$CASE" != report ;;
    *) exit 2 ;;
esac
"""
    )
    cargo.chmod(0o755)
    (tmp_path / "cargo-llvm-cov").symlink_to(cargo)
    log = tmp_path / "cargo.log"
    proc = subprocess.run(
        ["make", "test-rust-instrumented"],
        cwd=REPO_ROOT,
        env={
            "PATH": f"{tmp_path}:{os.environ['PATH']}",
            "LOG": str(log),
            "CASE": case,
        },
        capture_output=True,
        text=True,
    )
    assert (proc.returncode == 0) == (case in ("pass", "custom-target")), proc.stderr
    calls = log.read_text().splitlines()
    assert calls.pop(0) == "clean"
    if case == "custom-target":
        assert calls == ["workspace", "report"]
        return
    if case in ("clean", "metadata"):
        assert not calls
        return
    if case in ("pass", "report"):
        assert calls.pop() == "report"
    else:
        assert "rust test failed" in proc.stdout
        assert "cargo llvm-cov failed (101)" in proc.stderr
    assert sorted(calls) == ["--lib --bins", "--test a", "--test b"]
