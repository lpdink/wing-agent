"""Public command line entry point for wing-mvs."""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from scripts.evals.runner import repository_root, run_suite
from scripts.evals.selftest import run_selftest, validate_selftest


def main() -> int:
    parser = argparse.ArgumentParser(prog="scripts/evals/run.py")
    subcommands = parser.add_subparsers(dest="command", required=True)
    selftest = subcommands.add_parser("selftest")
    selftest.add_argument("--root", type=Path, default=None)
    run = subcommands.add_parser("run")
    run.add_argument("--model", required=True)
    run.add_argument(
        "--wing",
        type=Path,
        default=Path(__file__).resolve().parents[2] / "target/debug/wing",
    )
    run.add_argument("--output", type=Path, default=Path("target/evals"))
    run.add_argument("--repeats", type=int, default=3)
    args = parser.parse_args()
    if args.command == "selftest":
        cases = run_selftest(args.root)
        validate_selftest(cases)
        for case in cases:
            print(f"{case.name}: {case.status} {case.detail}")
        return 0
    root = repository_root()
    results = run_suite(
        root=root,
        output=args.output,
        wing=args.wing,
        model=args.model,
        repeats=args.repeats,
    )
    print(f"wrote {len(results)} samples to {args.output}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
