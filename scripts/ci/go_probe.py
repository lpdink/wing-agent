"""Run the original probe suite against its Go and Python gateway targets."""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import tempfile
from collections import Counter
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
        env={**env, "PYTEST_ADDOPTS": ""},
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


def validate_go_binary(go: str, binary: Path) -> None:
    result = subprocess.run(
        [go, "version", "-m", str(binary)],
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode or f"\tpath\t{GATEWAY_PACKAGE}\n" not in result.stdout:
        raise SystemExit(f"not a built Go gateway: {binary}")


def verify_execution(
    target: str, expected: set[str], observed_path: Path, output: Path
) -> bool:
    observed = (
        json.loads(observed_path.read_text(encoding="utf-8"))
        if observed_path.exists()
        else []
    )
    reports = Counter(item["nodeid"] for item in observed)
    missing = sorted(expected - reports.keys())
    unexpected = sorted(reports.keys() - expected)
    duplicates = sorted(node for node, count in reports.items() if count > 1)
    output.write_text(
        json.dumps(
            {
                "target": target,
                "expected": sorted(expected),
                "observed": observed,
                "missing": missing,
                "unexpected": unexpected,
                "duplicates": duplicates,
            },
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    for label, nodes in (
        ("missing", missing),
        ("unexpected", unexpected),
        ("duplicate", duplicates),
    ):
        if nodes:
            print(
                f"Probe execution: {len(nodes)} {label} node(s): {', '.join(nodes[:8])}",
                file=sys.stderr,
            )
    if missing or unexpected or duplicates:
        return False
    skipped = sum(item["outcome"] == "skipped" for item in observed)
    print(
        f"Verified {len(reports)} expected pytest outcomes ({skipped} skipped)",
        flush=True,
    )
    return True


def prepare_coverage(directory: Path, binary: Path, env: dict[str, str]) -> None:
    counters = directory / "counters"
    counters.mkdir()
    ledger = directory / "launches"
    ledger.mkdir()
    launcher = directory / "wing-gateway"
    # Register before exec, so even a launch that never reached the Go signal handler is tracked.
    # exec preserves ProbeEnv's process ID, process group and signal exit status.
    launcher.write_text(
        """#!/bin/sh
set -eu
entry=$(mktemp -d "$WING_PROBE_COVERAGE_LEDGER/launch.$$.XXXXXX")
export WING_PROBE_COVERAGE_RECEIPT="$entry/receipt"
export GOCOVERDIR="$GOCOVERDIR/${entry##*/}"
mkdir "$GOCOVERDIR"
exec "$WING_PROBE_COVERAGE_BINARY" "$@"
""",
        encoding="utf-8",
    )
    launcher.chmod(0o700)
    env.update(
        WING_GATEWAY_BIN=str(launcher),
        GOCOVERDIR=str(counters),
        WING_PROBE_COVERAGE="1",
        WING_PROBE_COVERAGE_LEDGER=str(ledger),
        WING_PROBE_COVERAGE_BINARY=str(binary),
    )


def export_coverage(go: str, directory: Path, output: Path) -> bool:
    launches = sorted((directory / "launches").iterdir())
    if not launches:
        print("No Go gateway process registered for coverage", file=sys.stderr)
        return False
    verified = directory / "verified"
    verified.mkdir()
    failed = False
    for launch in launches:
        receipt = launch / "receipt"
        result = (
            receipt.read_text(encoding="utf-8").strip()
            if receipt.is_file()
            else "missing receipt"
        )
        raw = directory / "counters" / launch.name
        pid = launch.name.split(".")[1]
        counters = sorted(raw.glob(f"covcounters.*.{pid}.*"))
        metadata = sorted(raw.glob("covmeta.*"))
        if result != "ok" or not counters or not metadata:
            print(
                f"Go gateway coverage {launch.name}: {result}; {len(counters)} counter and {len(metadata)} metadata file(s)",
                file=sys.stderr,
            )
            failed = True
            continue
        for source in metadata:
            target = verified / source.name
            if not target.exists():
                target.hardlink_to(source)
        for source in counters:
            (verified / source.name).hardlink_to(source)
    if failed:
        return False
    profile = directory / "coverage.out"
    subprocess.run(
        [go, "tool", "covdata", "textfmt", f"-i={verified}", f"-o={profile}"],
        check=True,
    )
    profile.replace(output)
    print(f"Verified Go coverage for all {len(launches)} gateway launches", flush=True)
    return True


def verify_partition(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(
        description="Verify the two runtime reports partition the original probe suite"
    )
    parser.add_argument("python_report", type=Path)
    parser.add_argument("go_report", type=Path)
    args = parser.parse_args(argv)
    collected = collect_nodes(dict(os.environ))
    nodes = python_nodes()
    match_python_nodes(nodes, collected)
    for path, target, expected in (
        (args.python_report, "python", set(nodes)),
        (args.go_report, "go", collected - set(nodes)),
    ):
        report = json.loads(path.read_text(encoding="utf-8"))
        actual = Counter(item["nodeid"] for item in report["observed"])
        if report["target"] != target or actual != Counter(expected):
            print(f"Probe partition mismatch in {path}", file=sys.stderr)
            return 1
    print(
        f"Verified the Go and Python reports partition all {len(collected)} probe nodes",
        flush=True,
    )
    return 0


def main() -> int:
    if len(sys.argv) > 1 and sys.argv[1] == "verify-partition":
        return verify_partition(sys.argv[2:])
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=["go", "python", "go-full"])
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--go", default="go")
    parser.add_argument("--coverage-profile", type=Path)
    parser.add_argument("--execution-report", type=Path)
    args, pytest_args = parser.parse_known_args()
    binary = args.binary.resolve(strict=True)
    if args.target != "python":
        validate_go_binary(args.go, binary)
    if args.target == "python" and args.coverage_profile:
        parser.error("--coverage-profile requires a Go target")

    env = dict(os.environ, WING_GATEWAY_BIN=str(binary))
    for key in (
        "WING_PROBE_COVERAGE",
        "COVERAGE_PROCESS_START",
        "GOCOVERDIR",
        "WING_PROBE_COVERAGE_RECEIPT",
    ):
        env.pop(key, None)

    nodes = python_nodes()
    collected = collect_nodes(env)
    match_python_nodes(nodes, collected)
    expected, selected = {
        "go": (
            collected - set(nodes),
            [".", *(f"--deselect={node}" for node in nodes)],
        ),
        "python": (set(nodes), nodes),
        "go-full": (collected, ["."]),
    }[args.target]
    profile = args.coverage_profile.resolve() if args.coverage_profile else None
    report = args.execution_report.resolve() if args.execution_report else None
    for output in (profile, report):
        if output:
            output.parent.mkdir(parents=True, exist_ok=True)
            output.unlink(missing_ok=True)

    with tempfile.TemporaryDirectory(
        prefix="probe-run.", dir=profile.parent if profile else None
    ) as run:
        directory = Path(run)
        observed = directory / "observed.json"
        plugin = []
        if report:
            env["WING_PROBE_EXECUTION_REPORT"] = str(observed)
            scripts = str(Path(__file__).resolve().parent)
            env["PYTHONPATH"] = os.pathsep.join(
                filter(None, (scripts, env.get("PYTHONPATH")))
            )
            plugin = ["-p", "go_probe_execution"]
        if profile:
            prepare_coverage(directory, binary, env)
        separator = 1 if pytest_args and pytest_args[0] == "--" else 0
        status = subprocess.call(
            [
                sys.executable,
                "-m",
                "pytest",
                *plugin,
                *selected,
                *pytest_args[separator:],
            ],
            cwd=PROBE,
            env=env,
        )
        exact = (
            verify_execution(args.target, expected, observed, report)
            if report
            else True
        )
        if profile and exact and not export_coverage(args.go, directory, profile):
            return 1
        return status if exact else 1


if __name__ == "__main__":
    raise SystemExit(main())
