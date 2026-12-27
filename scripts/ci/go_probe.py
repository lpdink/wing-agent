"""Run the original probe suite against its Go and Python gateway targets."""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
from collections import Counter
from collections.abc import Iterator
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[2]
PROBE = ROOT / "libs" / "wing-probe"
PYTHON_NODES = Path(__file__).with_name("go-probe-python-nodes.txt")
GATEWAY_PACKAGE = "github.com/lpdink/wing-agent/gateway/cmd/wing-gateway"
FLEET = "scenarios/test_fleet_gateway.py::test_fleet_gateway"
PLUGIN = ["-p", "go_probe_execution"]


def python_nodes(path: Path = PYTHON_NODES) -> list[str]:
    nodes = [
        line.strip()
        for line in path.read_text(encoding="utf-8").splitlines()
        if line.strip() and not line.lstrip().startswith("#")
    ]
    if (
        not nodes
        or len(nodes) != len(set(nodes))
        or any("::" not in node for node in nodes)
    ):
        raise SystemExit(f"invalid pytest node manifest: {path}")
    return nodes


def read_results(path: Path) -> dict[str, Any]:
    if not path.exists():
        return {}
    return json.loads(path.read_text(encoding="utf-8"))


def collect_nodes(
    env: dict[str, str], output: Path | None = None, *, probe: Path = PROBE
) -> set[str]:
    path = Path(env["HOME"]).parent / "collection.json"
    result = subprocess.run(
        [sys.executable, "-m", "pytest", *PLUGIN, "--collect-only", "-q", "."],
        cwd=probe,
        env=dict(env, WING_PROBE_EXECUTION_REPORT=str(path)),
        stdout=subprocess.PIPE,
        text=True,
    )
    data = read_results(path)
    nodes = data.get("collected") or []
    if (
        result.returncode
        or not nodes
        or len(nodes) != len(set(nodes))
        or data.get("observed")
    ):
        if output:
            data.update(target="collection", pytest_exit=result.returncode)
            output.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
        print(result.stdout, file=sys.stderr)
        for item in data.get("observed", []):
            print(item, file=sys.stderr)
        raise SystemExit("probe collection failed, skipped, empty or duplicated")
    return set(nodes)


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


def executable(name: str, path: Path) -> Path:
    if not path.is_file() or not os.access(path, os.X_OK):
        raise SystemExit(f"strict probes require executable {name}: {path}")
    return path.resolve()


def check_environment(env: dict[str, str], binary: Path) -> None:
    if os.name != "posix" or os.geteuid() == 0:
        raise SystemExit("strict probes require a non-root POSIX user")
    if importlib.util.find_spec("coverage") is None:
        raise SystemExit("strict probes require coverage; run uv sync")
    cli = executable("WING_BIN", Path(env.get("WING_BIN", "")))
    env["WING_BIN"] = str(cli)
    for path, flag in (
        (cli, "--version"),
        (executable("gateway", binary), "--help"),
    ):
        result = subprocess.run(
            [path, flag], env=env, capture_output=True, text=True, timeout=15
        )
        output = result.stdout + result.stderr
        valid = (
            result.stdout.startswith("wing ")
            if path == cli
            else "wing-gateway" in output
        )
        if result.returncode or not valid:
            raise SystemExit(f"invalid executable: {path} {flag}: {output}")


def differences(expected: set[str], ids: list[str]) -> dict[str, list[str]]:
    counts = Counter(ids)
    return {
        "missing": sorted(expected - counts.keys()),
        "unexpected": sorted(counts.keys() - expected),
        "duplicates": sorted(node for node, n in counts.items() if n > 1),
    }


def report_errors(
    data: dict[str, Any], target: str, expected: set[str]
) -> Iterator[str]:
    status = data.get("pytest_exit")
    if data.get("target") != target or type(status) is not int or status != 0:
        yield f"expected {target} exit 0, got {data.get('target')} exit {status}"
    observed = data.get("observed", [])
    for field, ids in (
        ("expected", data.get("expected")),
        ("collected", data.get("collected")),
        ("observed", [item["nodeid"] for item in observed]),
    ):
        if not isinstance(ids, list) or not ids:
            yield f"missing or empty {field} list"
            continue
        for label, nodes in differences(expected, ids).items():
            if nodes:
                yield f"{field}: {len(nodes)} {label}: {nodes[:8]}"
    binary = data.get("binary")
    for item in observed:
        node = item["nodeid"]
        if (
            item.get("phase") != "call"
            or item.get("outcome") != "passed"
            or "wasxfail" in item
        ):
            yield str(item)[:1000]
        if target == "python" or not node.startswith("scenarios/"):
            continue
        spawns = data.get("gateways", {}).get(node, [])
        tested = {path for role, path in spawns if role == "gateway"}
        allowed = {"gateway", "fleet_upstream"} if node == FLEET else {"gateway"}
        if (
            not binary
            or tested != {binary}
            or any(role not in allowed for role, _ in spawns)
        ):
            yield f"{node}: expected {binary}, got {spawns}"


def verify_execution(data: dict[str, Any], target: str, expected: set[str]) -> bool:
    errors = list(report_errors(data, target, expected))
    if errors:
        for error in errors[:12]:
            print(f"Probe execution: {error}", file=sys.stderr)
        return False
    print(
        f"Verified {len(expected)} {target} pytest nodes (one call/passed each)",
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
        PYTHONPATH=str(Path(__file__).resolve().parent),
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
        if not verify_execution(read_results(path), target, expected):
            print(f"Probe partition mismatch in {path}", file=sys.stderr)
            return 1
    print(
        f"Verified the Go and Python reports partition all {len(collected)} probe nodes",
        flush=True,
    )
    return 0


def selftest() -> int:
    from unittest import TestCase

    check = TestCase()
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / "manifest"
        check.assertRaises(SystemExit, executable, "WING_BIN", path)
        path.write_text(f"# reason\n\n{FLEET}\n", encoding="utf-8")
        check.assertEqual(python_nodes(path), [FLEET])
        check.assertRaises(SystemExit, executable, "gateway", path)
        path.write_text(f"{FLEET}\n{FLEET}\n", encoding="utf-8")
        check.assertRaises(SystemExit, python_nodes, path)

    passed = dict(nodeid=FLEET, phase="call", outcome="passed")
    hub, remote = ["gateway", "/go"], ["fleet_upstream", "/fixture"]
    good = dict(
        target="go",
        binary="/go",
        pytest_exit=0,
        expected=[FLEET],
        collected=[FLEET],
        observed=[passed],
        gateways={FLEET: [hub, remote]},
    )
    check.assertFalse(list(report_errors(good, "go", {FLEET})))
    python = dict(good, target="python", gateways={})
    check.assertFalse(list(report_errors(python, "python", {FLEET})))
    python["pytest_exit"] = 1
    check.assertTrue(list(report_errors(python, "python", {FLEET})))
    for change in (
        dict(target="python"),
        dict(pytest_exit=1),
        dict(expected=[]),
        dict(collected=[]),
        dict(collected=[FLEET, FLEET]),
        dict(observed=[]),
        dict(observed=[passed, passed]),
        dict(observed=[passed, dict(passed, nodeid="extra")]),
        dict(observed=[dict(passed, outcome="failed")]),
        dict(observed=[dict(passed, phase="setup", outcome="skipped")]),
        dict(observed=[dict(passed, phase="setup")]),
        dict(observed=[dict(passed, outcome="skipped", wasxfail="xfail")]),
        dict(observed=[dict(passed, wasxfail="")]),
        dict(observed=[passed, dict(passed, phase="collect", outcome="skipped")]),
        dict(observed=[passed, dict(passed, phase="teardown", outcome="failed")]),
        dict(gateways={}),
        dict(gateways={FLEET: [remote]}),
        dict(gateways={FLEET: [hub, ["gateway", "/fixture"]]}),
    ):
        check.assertTrue(list(report_errors(good | change, "go", {FLEET})), change)
    print("Go probe selftest passed")
    return 0


def main() -> int:
    if sys.argv[1:] == ["--selftest"]:
        return selftest()
    if len(sys.argv) > 1 and sys.argv[1] == "verify-partition":
        return verify_partition(sys.argv[2:])
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=["go", "python", "go-full"])
    parser.add_argument("--binary", type=Path, help="built Go gateway")
    parser.add_argument("--go", default="go")
    parser.add_argument("--tree", type=Path, default=ROOT)
    parser.add_argument("--coverage-dir", type=Path)
    parser.add_argument("--execution-report", type=Path)
    args, pytest_args = parser.parse_known_args()
    report = args.execution_report.resolve() if args.execution_report else None
    if args.coverage_dir and (args.target != "go" or not report):
        parser.error("--coverage-dir requires strict Go execution")
    tree = args.tree.resolve()
    probe = tree / "libs" / "wing-probe"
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
        binary = args.binary.resolve()
        validate_go_binary(args.go, binary)

    with tempfile.TemporaryDirectory(prefix="probe-run.") as run:
        directory = Path(run)
        env = probe_env(directory)
        env["WING_GATEWAY_BIN"] = str(python_gateway())
        if report:
            check_environment(env, binary)
        nodes = python_nodes(tree / "scripts" / "ci" / PYTHON_NODES.name)
        collected = collect_nodes(env, report, probe=probe)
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
        if args.coverage_dir:
            env["WING_GO_PROBE_COVERAGE_DIR"] = str(args.coverage_dir.resolve())
        observed = directory / "observed.json"
        plugin = []
        if report:
            env["WING_PROBE_EXECUTION_REPORT"] = str(observed)
            plugin = PLUGIN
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
            cwd=probe,
            env=env,
        )
        if report:
            data = read_results(observed)
            data.update(
                target=args.target,
                binary=str(binary),
                pytest_exit=status,
                expected=sorted(expected),
                **differences(
                    expected, [item["nodeid"] for item in data.get("observed", [])]
                ),
            )
            report.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
            if not verify_execution(data, args.target, expected):
                return status or 1
        return status


if __name__ == "__main__":
    raise SystemExit(main())
