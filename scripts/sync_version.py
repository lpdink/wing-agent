#!/usr/bin/env python3
"""Prepare a release checkout for maturin, before building either platform.

Run `python scripts/sync_version.py VERSION` at the repository root. Use the
canonical PyPI version without a leading v, e.g. 0.11.0 or 0.11.0rc1. This
updates Cargo.toml and stages the workspace license under crates/wing.
"""

from __future__ import annotations

import argparse
import re
import shutil
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
NUMBER = r"(0|[1-9][0-9]*)"
RELEASE = re.compile(rf"{NUMBER}\.{NUMBER}\.{NUMBER}(?:(a|b|rc|\.dev){NUMBER})?")
SUFFIXES = {"a": "alpha", "b": "beta", "rc": "rc", ".dev": "dev"}


def pep440_to_semver(version: str) -> str:
    """Validate the shared PyPI/Cargo release subset and map it to SemVer."""
    match = RELEASE.fullmatch(version)
    if not match or version == "0.0.0":
        raise ValueError(f"invalid release version: {version!r}")
    major, minor, patch, suffix, serial = match.groups()
    if any(int(n) >= 2**64 for n in (major, minor, patch, serial or "0")):
        raise ValueError(f"release component exceeds u64: {version!r}")
    if suffix:
        return f"{major}.{minor}.{patch}-{SUFFIXES[suffix]}.{serial}"
    return version


def sync(root: Path, version: str) -> None:
    semver = pep440_to_semver(version)
    manifest = root / "Cargo.toml"
    text = manifest.read_text(encoding="utf-8")
    updated = re.sub(
        r'(?m)^(\[workspace\.package\]\nversion\s*=\s*)"[^"]*"',
        rf'\1"{semver}"',
        text,
        count=1,
    )
    if tomllib.loads(updated)["workspace"]["package"]["version"] != semver:
        raise ValueError("could not inject [workspace.package] version in Cargo.toml")
    # PEP 639 forbids parent paths such as ../../LICENSE in license-files.
    shutil.copyfile(root / "LICENSE", root / "crates/wing/LICENSE")
    manifest.write_text(updated, encoding="utf-8")
    print(f"PyPI {version} -> Cargo {semver}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version", metavar="VERSION")
    args = parser.parse_args()
    try:
        sync(ROOT, args.version)
    except ValueError as exc:
        parser.error(str(exc))


if __name__ == "__main__":
    main()
