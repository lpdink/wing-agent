"""Check that a missing flush fails the gate even when another gateway flushed."""

from __future__ import annotations

import argparse
import os
import signal
import socket
import subprocess
import tempfile
import time
from pathlib import Path

from go_probe import export_coverage, prepare_coverage
from smoke_go_gateway import HOST, request


def stop_gateway(directory: Path, env: dict[str, str], *, break_counters: bool) -> Path:
    with socket.socket() as listener:
        listener.bind((HOST, 0))
        port = listener.getsockname()[1]
    wing_home = directory / ("failing-home" if break_counters else "working-home")
    with subprocess.Popen(
        [env["WING_GATEWAY_BIN"], "-H", HOST, "-p", str(port)],
        env={**env, "WING_HOME": str(wing_home)},
        cwd=directory,
    ) as process:
        counters = Path(env["GOCOVERDIR"])
        saved = counters.with_name("saved-counters")
        try:
            deadline = time.monotonic() + 10
            while True:
                try:
                    request(port, "/api/health")
                    break
                except OSError:
                    if time.monotonic() >= deadline or process.poll() is not None:
                        raise
                    time.sleep(0.05)
            launches = list((directory / "launches").glob(f"launch.{process.pid}.*"))
            assert len(launches) == 1, launches
            if break_counters:
                counters.rename(saved)
                counters.write_text(
                    "temporary replacement for the counter directory", encoding="utf-8"
                )
            process.send_signal(signal.SIGUSR1)
            assert process.wait(timeout=10) == -signal.SIGKILL
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=10)
            if saved.exists():
                counters.unlink(missing_ok=True)
                saved.rename(counters)
    return launches[0]


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--go", default="go")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="go-probe-coverage-test.") as tmp:
        directory = Path(tmp).resolve()
        env = dict(os.environ)
        prepare_coverage(directory, args.binary.resolve(strict=True), env)
        working = stop_gateway(directory, env, break_counters=False)
        assert (working / "receipt").read_text(encoding="utf-8").strip() == "ok"
        assert list((directory / "counters" / working.name).glob("covcounters.*"))
        failing = stop_gateway(directory, env, break_counters=True)
        assert (failing / "receipt").read_text(encoding="utf-8").strip() != "ok"
        output = directory / "coverage.out"
        assert not export_coverage(args.go, directory, output)
        assert not output.exists(), output
        print(
            "Coverage gate rejected the failed flush without exporting partial counters"
        )


if __name__ == "__main__":
    main()
