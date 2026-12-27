"""Run with the tree's Python and pytest against the installed Go toolchain."""

from __future__ import annotations

import asyncio
import json
import signal
import subprocess
from pathlib import Path

import pytest

from go_probe_coverage import (
    GATEWAY_PACKAGE,
    HOOK_NAME,
    build_gateway,
    convert_profile,
    prepare_module,
    save_profile,
    verify_counters,
)
from go_probe_execution import track_coverage_processes

NODE = "scenarios/test_capture.py::test_gateway"
SOURCE = """\
package main
import ("fmt"; "os"; "syscall"; "time")
func helpOnly() { fmt.Println("help") }
func main() {
    switch os.Args[1] {
    case "--help":
        helpOnly()
    case "locked":
        os.Exit(75)
    case "graceful":
        if err := syscall.Kill(os.Getpid(), syscall.SIGTERM); err != nil { panic(err) }
    case "fast":
        fmt.Println("ready")
        time.Sleep(30 * time.Second)
    }
}
"""


@pytest.mark.asyncio
async def test_collects_real_counters_from_each_exit_path(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    source = tmp_path / "source"
    command = source / "cmd" / "wing-gateway"
    command.mkdir(parents=True)
    (source / "go.mod").write_text(
        f"module {GATEWAY_PACKAGE.rsplit('/cmd/', 1)[0]}\n\ngo 1.26.0\n"
    )
    main = command / "main.go"
    main.write_text(SOURCE)
    module = prepare_module(source, tmp_path)
    binary = tmp_path / "wing-gateway"
    build_gateway(module, binary, "01234567")
    assert main.read_text() == SOURCE
    (tmp_path / "spawns").mkdir()
    (tmp_path / "counters").mkdir()
    monkeypatch.delenv("GOCOVERDIR", raising=False)
    monkeypatch.setenv("WING_GO_PROBE_COVERAGE_DIR", str(tmp_path))
    monkeypatch.setenv("WING_GATEWAY_BIN", str(binary))

    with monkeypatch.context() as patch:
        track_coverage_processes(patch, NODE)
        help_result = subprocess.run([binary, "--help"], capture_output=True, timeout=5)
        assert help_result.returncode == 0 and help_result.stdout == b"help\n"
        assert not list((tmp_path / "spawns").iterdir())
        assert not list((tmp_path / "counters").iterdir())
        assert subprocess.run([binary, "locked"], timeout=5).returncode == 75
        graceful = await asyncio.create_subprocess_exec(binary, "graceful")
        assert await asyncio.wait_for(graceful.wait(), 5) == -signal.SIGTERM
        with subprocess.Popen([binary, "fast"], stdout=subprocess.PIPE) as fast:
            try:
                assert fast.stdout is not None and fast.stdout.readline() == b"ready\n"
                fast.send_signal(signal.SIGUSR1)
                assert fast.wait(timeout=5) == -signal.SIGKILL
            finally:
                if fast.poll() is None:
                    fast.kill()

    report = tmp_path / "report.json"
    report.write_text(json.dumps({"gateways": {NODE: [["gateway", str(binary)]] * 2}}))
    assert verify_counters(tmp_path, report) == 3
    profile = tmp_path / "published.out"
    convert_profile(tmp_path, profile)
    assert HOOK_NAME not in profile.read_text()
    totals = subprocess.check_output(
        ["go", "tool", "cover", f"-func={profile}"], cwd=source, text=True
    )
    functions = {line.split()[-2]: line.split()[-1] for line in totals.splitlines()}
    assert functions["helpOnly"] == "0.0%"
    assert functions["main"] not in {"0.0%", "100.0%"}

    counter = next((tmp_path / "counters").glob("covcounters.*"))
    counter.write_bytes(b"corrupt")
    with pytest.raises(ValueError, match="covdata textfmt failed"):
        convert_profile(tmp_path, tmp_path / "corrupt.out")
    assert not (tmp_path / "corrupt.out").exists()


def test_rejects_missing_empty_or_unexpected_process_coverage(tmp_path: Path) -> None:
    spawns = tmp_path / "spawns"
    spawns.mkdir()
    counters = tmp_path / "counters"
    counters.mkdir()
    report = tmp_path / "report.json"
    report.write_text(json.dumps({"gateways": {NODE: [["gateway", "/go"]]}}))
    with pytest.raises(ValueError, match="tracked 0 Go processes"):
        verify_counters(tmp_path, report)
    (spawns / "10.json").write_text(json.dumps(NODE))
    with pytest.raises(ValueError, match="nonempty Go coverage metadata"):
        verify_counters(tmp_path, report)
    digest = "a" * 32
    (counters / f"covmeta.{digest}").write_bytes(b"metadata")
    with pytest.raises(ValueError, match=f"pid 10: {NODE}"):
        verify_counters(tmp_path, report)
    counter = counters / f"covcounters.{digest}.10.1"
    counter.touch()
    with pytest.raises(ValueError, match="invalid or empty Go process coverage"):
        verify_counters(tmp_path, report)
    counter.write_bytes(b"counters")
    assert verify_counters(tmp_path, report) == 1
    for pid in (10, 11):
        unexpected = counters / f"covcounters.{digest}.{pid}.2"
        unexpected.write_bytes(b"unexpected")
        with pytest.raises(ValueError, match="unexpected or duplicate"):
            verify_counters(tmp_path, report)
        unexpected.unlink()


def test_rejects_a_profile_without_executed_gateway_blocks(tmp_path: Path) -> None:
    raw = tmp_path / "combined.out"
    raw.write_text(f"mode: atomic\n{GATEWAY_PACKAGE}/{HOOK_NAME}:1.1,1.2 1 1\n")
    output = tmp_path / "published.out"
    with pytest.raises(ValueError, match="no executed gateway blocks"):
        save_profile(raw, output)
    assert not output.exists()
