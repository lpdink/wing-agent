"""Run the original probe suite against its Go and Python gateway targets."""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PROBE = ROOT / "libs" / "wing-probe"
PYTHON_NODES = Path(__file__).with_name("go-probe-python-nodes.txt")
GATEWAY_PACKAGE = "github.com/lpdink/wing-agent/gateway/cmd/wing-gateway"


def python_nodes() -> list[str]:
    nodes = PYTHON_NODES.read_text(encoding="utf-8").splitlines()
    if (
        not nodes
        or len(nodes) != len(set(nodes))
        or any("::" not in node for node in nodes)
    ):
        raise SystemExit(f"invalid pytest node manifest: {PYTHON_NODES}")
    return nodes


def collect_nodes(env: dict[str, str]) -> set[str]:
    lines = subprocess.check_output(
        [sys.executable, "-m", "pytest", "--collect-only", "-q", "."],
        cwd=PROBE,
        env=env,
        text=True,
    ).splitlines()
    return {
        line
        for line in lines
        if line.startswith(("scenarios/", "tests/")) and "::" in line
    }


def match_python_nodes(nodes: list[str], collected: set[str]) -> None:
    missing = set(nodes) - collected
    if missing:
        raise SystemExit(
            "manifest contains uncollected nodes:\n" + "\n".join(sorted(missing))
        )
    matches = {
        node for node in collected if any(node.startswith(name) for name in nodes)
    }
    if extra := matches - set(nodes):
        raise SystemExit(
            "--deselect would match extra nodes:\n" + "\n".join(sorted(extra))
        )
    print(
        f"Probe collected {len(collected)} nodes, {len(nodes)} require the Python gateway",
        flush=True,
    )


def validate_go_binary(binary: Path) -> None:
    result = subprocess.run(
        ["go", "version", "-m", str(binary)],
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode or f"\tpath\t{GATEWAY_PACKAGE}\n" not in result.stdout:
        raise SystemExit(f"not a built Go gateway: {binary}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=["go", "python", "go-full"])
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--coverage-dir", type=Path)
    args, pytest_args = parser.parse_known_args()
    binary = args.binary.resolve(strict=True)
    if args.target != "python":
        validate_go_binary(binary)

    env = dict(os.environ, WING_GATEWAY_BIN=str(binary))
    env.pop("WING_PROBE_COVERAGE", None)
    env.pop("COVERAGE_PROCESS_START", None)
    env.pop("GOCOVERDIR", None)

    nodes = python_nodes()
    match_python_nodes(nodes, collect_nodes(env))
    selected = {
        "go": [".", *(f"--deselect={node}" for node in nodes)],
        "python": nodes,
        "go-full": ["."],
    }[args.target]
    if args.coverage_dir:
        directory = args.coverage_dir.resolve()
        directory.mkdir(parents=True, exist_ok=True)
        env.update(GOCOVERDIR=str(directory), WING_PROBE_COVERAGE="1")
    separator = 1 if pytest_args and pytest_args[0] == "--" else 0
    return subprocess.call(
        [sys.executable, "-m", "pytest", *selected, *pytest_args[separator:]],
        cwd=PROBE,
        env=env,
    )


if __name__ == "__main__":
    raise SystemExit(main())
