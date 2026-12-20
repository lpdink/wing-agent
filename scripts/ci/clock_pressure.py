"""Run a command beside disposable CPU workers for clock-sensitive test checks."""

from __future__ import annotations

import argparse
import os
import signal
import subprocess
from collections.abc import Sequence

_MAX_WORKERS = 64


def stop_process(process: subprocess.Popen[bytes]) -> None:
    if process.poll() is None:
        os.killpg(process.pid, signal.SIGTERM)
    try:
        process.wait(timeout=2)
    except subprocess.TimeoutExpired:
        os.killpg(process.pid, signal.SIGKILL)
        process.wait()


def stop_workers(workers: Sequence[subprocess.Popen[bytes]]) -> None:
    for worker in workers:
        stop_process(worker)


def start_workers(count: int) -> list[subprocess.Popen[bytes]]:
    workers: list[subprocess.Popen[bytes]] = []
    try:
        for _ in range(count):
            workers.append(
                subprocess.Popen(
                    ["yes"],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    start_new_session=True,
                )
            )
    except BaseException:
        stop_workers(workers)
        raise
    return workers


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--workers",
        type=int,
        default=min(_MAX_WORKERS, max(1, (os.cpu_count() or 1) * 8)),
        help="number of disposable CPU workers",
    )
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if args.workers < 1 or not command:
        parser.error("provide at least one worker and a command after --")

    workers = start_workers(args.workers)
    command_process: subprocess.Popen[bytes] | None = None
    try:
        command_process = subprocess.Popen(command, start_new_session=True)
        try:
            return command_process.wait()
        except KeyboardInterrupt:
            stop_process(command_process)
            return 130
    finally:
        if command_process is not None:
            stop_process(command_process)
        stop_workers(workers)


if __name__ == "__main__":
    raise SystemExit(main())
