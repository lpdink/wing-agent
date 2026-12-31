"""Run the probe suite against a built Go gateway."""

from __future__ import annotations

import argparse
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
GATEWAY_PACKAGE = "github.com/lpdink/wing-agent/gateway/cmd/wing-gateway"
PLUGIN = ["-p", "go_probe_execution"]


def parallel_loadfile(args: list[str]) -> bool:
    parser = argparse.ArgumentParser(add_help=False, allow_abbrev=False)
    parser.add_argument("--dist")
    parser.add_argument("-n", "--numprocesses")
    parser.add_argument("--loadscope-reorder", action="store_true")
    options, _ = parser.parse_known_args(args)
    return (
        options.dist == "loadfile"
        and options.numprocesses not in (None, "0")
        and not options.loadscope_reorder
    )


def read_results(path: Path) -> dict[str, Any]:
    if not path.exists():
        return {}
    return json.loads(path.read_text(encoding="utf-8"))


def collect_nodes(env: dict[str, str], output: Path, *, probe: Path) -> set[str]:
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
        data.update(target="collection", pytest_exit=result.returncode)
        output.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
        print(result.stdout, file=sys.stderr)
        for item in data.get("observed", []):
            print(item, file=sys.stderr)
        raise SystemExit("probe collection failed, skipped, empty or duplicated")
    return set(nodes)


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
    cli = Path(env["WING_BIN"])
    for path, flag in (
        (cli, "--version"),
        (binary, "--help"),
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
    if (
        target != "go"
        or data.get("target") != target
        or type(status) is not int
        or status != 0
    ):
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
    if not isinstance(binary, str) or not Path(binary).is_absolute():
        yield f"invalid gateway binary: {binary}"
    scenarios = {node for node in expected if node.startswith("scenarios/")}
    gateways = data.get("gateways", {})
    if not scenarios:
        yield "no Go scenarios"
    for label, nodes in differences(scenarios, list(gateways)).items():
        if nodes:
            yield f"gateways: {len(nodes)} {label}: {nodes[:8]}"
    for node, spawns in gateways.items():
        if not spawns or any(spawn != ["gateway", binary] for spawn in spawns):
            yield f"{node}: expected {binary}, got {spawns}"
    for item in observed:
        if (
            item.get("phase") != "call"
            or item.get("outcome") != "passed"
            or "wasxfail" in item
        ):
            yield str(item)[:1000]


def verify_execution(data: dict[str, Any], expected: set[str]) -> bool:
    errors = list(report_errors(data, "go", expected))
    if errors:
        for error in errors[:12]:
            print(f"Probe execution: {error}", file=sys.stderr)
        return False
    print(
        f"Verified {len(expected)} Go pytest nodes (one call/passed each)",
        flush=True,
    )
    return True


def probe_env(directory: Path) -> dict[str, str]:
    blocked = {"COVERAGE_PROCESS_START", "GOCOVERDIR", "PYTHONPATH", "PYTEST_PLUGINS"}
    env = {
        key: value
        for key, value in os.environ.items()
        if (not key.startswith("WING_") or key == "WING_BIN") and key not in blocked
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
        WING_GATEWAY_CMD=str(directory / "no-autostart"),
        PYTHONNOUSERSITE="1",
        PYTEST_ADDOPTS="",
        PYTHONPATH=str(Path(__file__).resolve().parent),
    )
    return env


def selftest() -> int:
    from typing import cast
    from unittest import TestCase
    from unittest.mock import Mock, patch

    from pytest import Item

    from go_probe_execution import SLOW_FILES, pytest_collection_modifyitems

    check = TestCase()
    loadfile = ["--dist", "loadfile", "-n", "8"]
    check.assertTrue(parallel_loadfile(loadfile))
    check.assertTrue(parallel_loadfile(["--dist=loadfile", "-n2"]))
    for args in (
        [],
        ["--dist", "loadscope", "-n2"],
        [*loadfile, "-n0"],
        [*loadfile, "--loadscope-reorder"],
    ):
        check.assertFalse(parallel_loadfile(args))

    for scenario in SLOW_FILES:
        check.assertTrue((ROOT / "libs/wing-probe" / scenario).is_file(), scenario)

    early = Mock(nodeid="scenarios/test_a.py::test_a")
    trace = Mock(nodeid="scenarios/test_memory_trace.py::test_a")
    dream = Mock(nodeid="scenarios/test_memory_dream.py::test_b[timeout]")
    last = Mock(nodeid="scenarios/test_memory_dream.py::test_a")
    late = Mock(nodeid="tests/test_memory_dream.py::test_a")
    items = cast(list[Item], [early, trace, dream, last, late])
    with patch.dict(os.environ, WING_PROBE_SLOW_FIRST="0"):
        pytest_collection_modifyitems(items)
        check.assertEqual(items, [early, trace, dream, last, late])
    with patch.dict(os.environ, WING_PROBE_SLOW_FIRST="1"):
        pytest_collection_modifyitems(items)
        check.assertEqual(items, [trace, dream, last, early, late])

    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / "gateway"
        check.assertRaises(SystemExit, executable, "WING_BIN", path)
        path.touch()
        check.assertRaises(SystemExit, executable, "gateway", path)

        with patch.dict(
            os.environ,
            WING_SESSION_ID="outer",
            WING_GATEWAY_BIN="old",
            GOCOVERDIR="old",
            PYTEST_ADDOPTS="-k hidden",
        ):
            env = probe_env(Path(directory))
            check.assertEqual(env["HOME"], str(Path(directory) / "home"))
            check.assertEqual(env["PYTEST_ADDOPTS"], "")
            for key in ("WING_SESSION_ID", "WING_GATEWAY_BIN", "GOCOVERDIR"):
                check.assertNotIn(key, env)

    node = "scenarios/test_example.py::test_gateway"
    passed = dict(nodeid=node, phase="call", outcome="passed")
    gateway = ["gateway", "/go"]
    good = dict(
        target="go",
        binary="/go",
        pytest_exit=0,
        expected=[node],
        collected=[node],
        observed=[passed],
        gateways={node: [gateway, gateway]},
    )
    check.assertFalse(list(report_errors(good, "go", {node})))
    for change in (
        dict(target="other"),
        dict(binary="wing-gateway"),
        dict(pytest_exit=1),
        dict(pytest_exit=False),
        dict(expected=[]),
        dict(collected=[]),
        dict(collected=[node, node]),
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
        dict(gateways={node: []}),
        dict(gateways={node: [gateway], "extra": [gateway]}),
        dict(gateways={node: [gateway, ["other", "/go"]]}),
        dict(gateways={node: [gateway, ["gateway", "/fixture"]]}),
    ):
        check.assertTrue(list(report_errors(good | change, "go", {node})), change)
    print("Go probe selftest passed")
    return 0


def main() -> int:
    if sys.argv[1:] == ["--selftest"]:
        return selftest()
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path, help="built Go gateway")
    parser.add_argument("--go", default="go")
    parser.add_argument("--tree", type=Path, default=ROOT)
    parser.add_argument("--coverage-dir", type=Path)
    parser.add_argument("--execution-report", type=Path)
    argv = sys.argv[1:]
    separator = argv.index("--") if "--" in argv else len(argv)
    args = parser.parse_args(argv[:separator])
    pytest_args = argv[separator + 1 :]
    report = args.execution_report.resolve() if args.execution_report else None
    if args.coverage_dir and not report:
        parser.error("--coverage-dir requires --execution-report")
    tree = args.tree.resolve()
    probe = tree / "libs" / "wing-probe"
    if report:
        report.parent.mkdir(parents=True, exist_ok=True)
        report.unlink(missing_ok=True)

    binary = executable("gateway", args.binary)
    validate_go_binary(args.go, binary)
    with tempfile.TemporaryDirectory(prefix="probe-run.") as run:
        directory = Path(run)
        env = probe_env(directory)
        env["WING_GATEWAY_BIN"] = str(binary)
        if report or "WING_BIN" in env:
            env["WING_BIN"] = str(executable("WING_BIN", Path(env.get("WING_BIN", ""))))
        if report:
            check_environment(env, binary)
        if parallel_loadfile(pytest_args):
            # Share the same order with preflight and workers (xdist resets --dist there).
            env["WING_PROBE_SLOW_FIRST"] = "1"
            pytest_args.insert(0, "--no-loadscope-reorder")
        expected = collect_nodes(env, report, probe=probe) if report else set()
        if args.coverage_dir:
            env["WING_GO_PROBE_COVERAGE_DIR"] = str(args.coverage_dir.resolve())
        observed = directory / "observed.json"
        env["WING_PROBE_EXECUTION_REPORT"] = str(observed)
        status = subprocess.call(
            [sys.executable, "-m", "pytest", *PLUGIN, *pytest_args],
            cwd=probe,
            env=env,
        )
        if report:
            data = read_results(observed)
            data.update(
                target="go",
                binary=str(binary),
                pytest_exit=status,
                expected=sorted(expected),
                **differences(
                    expected, [item["nodeid"] for item in data.get("observed", [])]
                ),
            )
            report.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
            if not verify_execution(data, expected):
                return status or 1
        return status


if __name__ == "__main__":
    raise SystemExit(main())
