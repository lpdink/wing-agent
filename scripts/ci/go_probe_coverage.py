"""Collect a standard Go coverprofile from one tree's strict Go probe run."""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from collections import Counter
from pathlib import Path

from go_probe import GATEWAY_PACKAGE, executable

HERE = Path(__file__).resolve().parent
HOOK_NAME = "go_probe_coverage_hook.go"
RERAISE = b"syscall.Kill(os.Getpid(), syscall.SIGTERM)"
META = re.compile(r"covmeta\.([0-9a-f]{32})")
COUNTERS = re.compile(r"covcounters\.([0-9a-f]{32})\.([0-9]+)\.[0-9]+")


def prepare_module(source: Path, scratch: Path) -> Path:
    # Go 1.26's cover tool reads original files directly, bypassing build overlays.
    module = scratch / "gateway"
    shutil.copytree(source, module, symlinks=True)
    gateway = module / "cmd" / "wing-gateway"
    main = gateway / "main.go"
    hook = gateway / HOOK_NAME
    if not gateway.resolve().is_relative_to(module) or main.is_symlink():
        raise ValueError(f"Go coverage hook must stay inside the module copy: {main}")
    content = main.read_bytes()
    if content.count(RERAISE) != 1 or hook.exists() or hook.is_symlink():
        raise ValueError(
            f"unsupported Go gateway coverage hook location: {source / main.relative_to(module)}"
        )
    # The same-width substitution preserves the gateway's original cover block positions.
    main.write_bytes(
        content.replace(RERAISE, RERAISE.replace(b"syscall.Kill", b"coverageKill"))
    )
    shutil.copyfile(HERE / HOOK_NAME, hook)
    return module


def go_env() -> dict[str, str]:
    return dict(os.environ, CGO_ENABLED="0")


def build_gateway(
    module: Path, binary: Path, commit: str, *, version: str = ""
) -> None:
    subprocess.run(
        [
            "go",
            "build",
            "-mod=readonly",
            "-trimpath",
            "-cover",
            "-covermode=atomic",
            "-buildvcs=false",
            f"-ldflags=-X main.version={version} -X main.commit={commit}",
            "-o",
            binary,
            "./cmd/wing-gateway",
        ],
        cwd=module,
        env=go_env(),
        check=True,
    )


def verify_counters(scratch: Path, report: Path) -> int:
    records = {
        int(path.stem): json.loads(path.read_text(encoding="utf-8"))
        for path in (scratch / "spawns").glob("*.json")
    }
    spawns = Counter(records.values())
    execution = json.loads(report.read_text(encoding="utf-8"))
    for node, processes in execution["gateways"].items():
        expected = sum(role == "gateway" for role, _ in processes)
        if spawns[node] < expected:
            raise ValueError(
                f"{node}: tracked {spawns[node]} Go processes, expected at least {expected}"
            )
    if not records:
        raise ValueError("no Go scenario processes recorded")

    counters = scratch / "counters"
    metadata = list(counters.glob("covmeta.*"))
    match = META.fullmatch(metadata[0].name) if len(metadata) == 1 else None
    if not match or metadata[0].stat().st_size == 0:
        raise ValueError("expected one nonempty Go coverage metadata file")

    seen: set[int] = set()
    for path in counters.glob("covcounters.*"):
        counter = COUNTERS.fullmatch(path.name)
        if not counter or counter[1] != match[1] or path.stat().st_size == 0:
            raise ValueError(f"invalid or empty Go process coverage: {path}")
        pid = int(counter[2])
        if pid not in records or pid in seen:
            raise ValueError(f"unexpected or duplicate Go process coverage: {path}")
        seen.add(pid)
    if missing := records.keys() - seen:
        details = "\n".join(f"  pid {pid}: {records[pid]}" for pid in sorted(missing))
        raise ValueError(
            f"missing Go counters for {len(missing)} scenario processes:\n{details}"
        )
    return len(records)


def save_profile(raw: Path, output: Path) -> None:
    lines = raw.read_text(encoding="utf-8").splitlines(keepends=True)
    if not lines or lines[0] != "mode: atomic\n":
        raise ValueError("missing atomic Go coverage profile")
    hook = f"{GATEWAY_PACKAGE}/{HOOK_NAME}:"
    rows = [row for row in lines[1:] if not row.startswith(hook)]
    if not any(int(row.rsplit(maxsplit=1)[-1]) > 0 for row in rows):
        raise ValueError("Go scenario coverage contains no executed gateway blocks")
    clean = raw.with_name("coverage-go.out")
    clean.write_text("".join([lines[0], *rows]), encoding="utf-8")
    clean.replace(output)


def convert_profile(scratch: Path, output: Path) -> None:
    profile = scratch / "combined.out"
    result = subprocess.run(
        ["go", "tool", "covdata", "textfmt", "-i=../counters", f"-o={profile}"],
        cwd=scratch / "gateway",
        env=go_env(),
        stderr=subprocess.PIPE,
        text=True,
        check=False,
    )
    if result.returncode or result.stderr:
        raise ValueError(
            f"go tool covdata textfmt failed: {result.stderr.strip() or result.returncode}"
        )
    save_profile(profile, output)


def collect(tree: Path, out: Path, scratch: Path, workers: int) -> None:
    python = tree / ".venv" / "bin" / "python"
    if not python.is_file() or not os.access(python, os.X_OK):
        raise ValueError(f"missing tree Python: {python} (run uv sync in the tree)")
    out_profile = out / "coverage-go.out"
    report = out / "probe-go-execution.json"
    module = prepare_module(tree / "gateway", scratch)
    version = os.environ.get("GO_GATEWAY_VERSION")
    if version is None:
        version = subprocess.check_output(
            ["git", "describe", "--tags", "--always"], cwd=tree, text=True
        ).strip()
    commit = os.environ.get("GO_GATEWAY_COMMIT")
    if commit is None:
        commit = subprocess.check_output(
            ["git", "rev-parse", "HEAD"], cwd=tree, text=True
        ).strip()[:7]
    subprocess.run(["make", "build-probe-wing"], cwd=tree, check=True)
    wing = executable("WING_BIN", tree / "target" / "debug" / "wing")
    binary = scratch / "wing-gateway"
    build_gateway(module, binary, commit, version=version)
    (scratch / "counters").mkdir()
    (scratch / "spawns").mkdir()
    subprocess.run(
        [
            python,
            HERE / "go_probe.py",
            "go",
            "--tree",
            tree,
            "--binary",
            binary,
            "--execution-report",
            report,
            "--coverage-dir",
            scratch,
            "--",
            "--timeout=120",
            "--basetemp",
            scratch / "pytest",
            *(["--dist", "loadfile", "-n", str(workers)] if workers > 1 else []),
        ],
        cwd=tree,
        env=dict(os.environ, WING_BIN=str(wing)),
        check=True,
    )
    count = verify_counters(scratch, report)
    convert_profile(scratch, out_profile)
    print(f"Verified Go coverage from {count} scenario processes: {out_profile}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tree", type=Path, required=True)
    parser.add_argument("--out-dir", type=Path, required=True)
    args = parser.parse_args()
    if not args.tree.is_absolute() or not args.out_dir.is_absolute():
        parser.error("--tree and --out-dir must be absolute paths")
    tree, out = args.tree.resolve(), args.out_dir.resolve()
    scratch = None
    try:
        workers = int(os.environ.get("PROBE_WORKERS", "2"))
        if workers < 1:
            raise ValueError("PROBE_WORKERS must be a positive integer")
        out.mkdir(parents=True, exist_ok=True)
        for name in ("coverage-go.out", "probe-go-execution.json"):
            (out / name).unlink(missing_ok=True)
        scratch = Path(tempfile.mkdtemp(prefix="go-probe-", dir=out))
        collect(tree, out, scratch, workers)
    except (OSError, ValueError, subprocess.CalledProcessError, SystemExit) as error:
        print(f"Go probe coverage failed: {error}", file=sys.stderr)
        if scratch:
            print(f"Go probe coverage diagnostics: {scratch}", file=sys.stderr)
        return 1
    shutil.rmtree(scratch)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
