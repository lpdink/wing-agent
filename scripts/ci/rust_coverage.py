"""Run instrumented Cargo test targets concurrently after one workspace clean."""

import json
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor


def test_groups() -> dict[str, list[str]]:
    metadata = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--no-deps", "--format-version=1"]
        )
    )
    names = set()
    for package in metadata["packages"]:
        for target in package["targets"]:
            # Use Cargo's default --tests selection for feature-gated targets or
            # nonstandard test flags (e.g. a bench opting into tests).
            kind = target["kind"]
            selected = kind in (["lib"], ["bin"], ["test"])
            if target.get("required-features") or target["test"] != selected:
                return {"workspace": []}
            if kind == ["test"]:
                # --workspace --test NAME runs every package's target with that name.
                names.add(target["name"])

    # Keep the large lib suite busy alongside two groups of subprocess/PTY tests.
    groups = {"unit": ["--lib", "--bins"]}
    for index, name in enumerate(sorted(names)):
        group = groups.setdefault(f"integration-{index % 2 + 1}", [])
        group.extend(["--test", name])
    return groups


def run_group(label: str, targets: list[str]) -> int:
    command = ["cargo", "llvm-cov", "--workspace", "--no-report", *targets]
    with subprocess.Popen(
        command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT
    ) as p:
        assert p.stdout is not None
        prefix = f"[{label}] ".encode()
        for line in p.stdout:
            sys.stdout.buffer.write(prefix + line)
            sys.stdout.buffer.flush()
        return p.wait()


def main() -> None:
    # --no-report implies --no-clean. All groups keep LLVM's per-process profiles
    # until the last Cargo process exits, including when another group fails.
    subprocess.run(["cargo", "llvm-cov", "clean", "--workspace"], check=True)
    groups = test_groups()
    failed = False
    with ThreadPoolExecutor(max_workers=len(groups)) as pool:
        jobs = {
            name: pool.submit(run_group, name, args) for name, args in groups.items()
        }
        for label, job in jobs.items():
            if code := job.result():
                print(f"[{label}] cargo llvm-cov failed ({code})", file=sys.stderr)
                failed = True
    if failed:
        sys.exit(1)


if __name__ == "__main__":
    main()
