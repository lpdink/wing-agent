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
        f"Probe collected {len(collected)} nodes, {len(nodes)} in the Python partition",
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
    target: str, expected: set[str], observed_path: Path, output: Path, status: int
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
                "pytest_exit": status,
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


def probe_env(directory: Path) -> dict[str, str]:
    env = {
        key: value
        for key, value in os.environ.items()
        if (not key.startswith("WING_") or key == "WING_BIN")
        and key not in {"COVERAGE_PROCESS_START", "GOCOVERDIR", "PYTHONPATH"}
    }
    home = directory / "home"
    home.mkdir()
    env.update(
        HOME=str(home),
        XDG_CONFIG_HOME=str(home / ".config"),
        XDG_CACHE_HOME=str(home / ".cache"),
        XDG_DATA_HOME=str(home / ".local/share"),
        XDG_STATE_HOME=str(home / ".local/state"),
        WING_HOME=str(directory / "wing"),
        WING_SESSIONS_PATH=str(directory / "sessions"),
        PYTEST_ADDOPTS="",
    )
    return env


def python_gateway() -> Path:
    return Path(sys.executable).with_name("wing-gateway")


def verify_partition(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(
        description="Verify the two runtime reports partition the original probe suite"
    )
    parser.add_argument("python_report", type=Path)
    parser.add_argument("go_report", type=Path)
    args = parser.parse_args(argv)
    with tempfile.TemporaryDirectory(prefix="probe-collect.") as run:
        env = probe_env(Path(run))
        env["WING_GATEWAY_BIN"] = str(python_gateway())
        collected = collect_nodes(env)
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
    parser.add_argument("--binary", type=Path, help="built Go gateway")
    parser.add_argument("--go", default="go")
    parser.add_argument("--execution-report", type=Path)
    args, pytest_args = parser.parse_known_args()
    report = args.execution_report.resolve() if args.execution_report else None
    if report:
        report.parent.mkdir(parents=True, exist_ok=True)
        report.unlink(missing_ok=True)

    if args.target == "python":
        if args.binary is not None:
            parser.error("python uses the current uv environment's wing-gateway")
        binary = python_gateway()
        if not binary.is_file():
            parser.error(f"missing Python gateway: {binary}; run uv sync")
    else:
        if args.binary is None:
            parser.error("Go targets require --binary")
        binary = args.binary.resolve(strict=True)
        validate_go_binary(args.go, binary)

    with tempfile.TemporaryDirectory(prefix="probe-run.") as run:
        directory = Path(run)
        env = probe_env(directory)
        env["WING_GATEWAY_BIN"] = str(python_gateway())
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

        env["WING_GATEWAY_BIN"] = str(binary)
        observed = directory / "observed.json"
        plugin = []
        if report:
            env["WING_PROBE_EXECUTION_REPORT"] = str(observed)
            env["PYTHONPATH"] = str(Path(__file__).resolve().parent)
            plugin = ["-p", "go_probe_execution"]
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
            verify_execution(args.target, expected, observed, report, status)
            if report
            else True
        )
        return status or int(not exact)


if __name__ == "__main__":
    raise SystemExit(main())
