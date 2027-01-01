#!/usr/bin/env python3
"""Build the wing-gateway and wing-agent wheels with Python 3.12 and Go.

From a release checkout, run `python scripts/sync_version.py VERSION`,
then `maturin build --release --out ../../dist` in crates/wing (inside
manylinux_2_28 on Linux, with git rev-parse HEAD in crates/wing/build_commit).
Back at the root, run this script with VERSION --platform linux|macos --out dist.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import os
import re
import struct
import subprocess
import tempfile
import tomllib
from pathlib import Path
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

from sync_version import ROOT, pep440_to_semver

TARGETS = {"linux": ("linux", "amd64"), "macos": ("darwin", "arm64")}


def macos_tag(binary: bytes) -> str:
    """Read LC_BUILD_VERSION from a thin, little-endian arm64 executable."""
    magic, cpu, _, kind, count, size = struct.unpack_from("<6I", binary)
    if (magic, cpu, kind) != (0xFEEDFACF, 0x0100000C, 2):
        raise ValueError("expected a macOS arm64 executable")
    offset = 32  # mach_header_64
    end = offset + size
    for _ in range(count):
        cmd, length = struct.unpack_from("<II", binary, offset)
        if length < 8 or offset + length > end or end > len(binary):
            raise ValueError("invalid Mach-O load command")
        if cmd == 0x32:  # LC_BUILD_VERSION
            platform, minimum = struct.unpack_from("<II", binary, offset + 8)
            if length < 24 or platform != 1 or minimum >> 16 < 11:
                raise ValueError("invalid macOS deployment target")
            if minimum & 0xFFFF:
                # pip generates only major.0 tags for macOS 11 and newer.
                raise ValueError("set a whole-major macOS deployment target")
            return f"macosx_{minimum >> 16}_0_arm64"
        offset += length
    raise ValueError("missing Mach-O LC_BUILD_VERSION")


def linux_tag(binary: bytes) -> str:
    """A static Go ELF has no dynamic loader or glibc symbol requirements."""
    kind, machine = struct.unpack_from("<HH", binary, 16)
    if not binary.startswith(b"\x7fELF\x02\x01") or (kind, machine) != (2, 62):
        raise ValueError("expected a Linux x86_64 executable")
    offset = struct.unpack_from("<Q", binary, 32)[0]
    size, count = struct.unpack_from("<HH", binary, 54)
    if size != 56 or not count or offset + size * count > len(binary):
        raise ValueError("invalid ELF program header table")
    for index in range(count):
        segment = struct.unpack_from("<I", binary, offset + size * index)[0]
        if segment in (2, 3):  # PT_DYNAMIC, PT_INTERP
            raise ValueError("expected a static gateway for manylinux")
    return "manylinux_2_28_x86_64"


def build_gateway(version: str, platform: str) -> bytes:
    commit = subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=ROOT, text=True
    ).strip()
    if not re.fullmatch("[a-f0-9]{40}", commit):
        raise ValueError(f"invalid HEAD: {commit!r}")
    goos, arch = TARGETS[platform]
    with tempfile.TemporaryDirectory() as tmp:
        binary = Path(tmp) / "wing-gateway"
        subprocess.run(
            [
                "go",
                "build",
                "-mod=readonly",
                "-trimpath",
                "-buildvcs=false",
                "-ldflags",
                f"-s -w -X main.version={version} -X main.commit={commit[:7]}",
                "-o",
                str(binary),
                "./cmd/wing-gateway",
            ],
            cwd=ROOT / "gateway",
            env=dict(os.environ, CGO_ENABLED="0", GOOS=goos, GOARCH=arch, GOWORK="off"),
            check=True,
        )
        return binary.read_bytes()


def write_wheel(
    out: Path, version: str, gateway: bytes | None = None, platform: str = "any"
) -> Path:
    meta = gateway is None
    name = "wing-agent" if meta else "wing-gateway"
    summary = (
        "Wing coding agent with the Rust CLI and Go gateway"
        if meta
        else "Native Go gateway for the Wing coding agent"
    )
    stem = f"{name.replace('-', '_')}-{version}"
    info = f"{stem}.dist-info"
    tag = f"py3-none-{platform}"
    metadata = (
        f"Metadata-Version: 2.4\nName: {name}\nVersion: {version}\nSummary: {summary}\n"
        "Requires-Python: >=3.12\nLicense-Expression: Apache-2.0\nLicense-File: LICENSE\n"
        "Project-URL: Repository, https://github.com/lpdink/wing-agent\n"
        "Description-Content-Type: text/markdown\n"
    )
    if meta:
        metadata += f"Requires-Dist: wing-cli=={version}\nRequires-Dist: wing-gateway=={version}\n"
    else:
        metadata += "License-File: WEBFETCH-NOTICES\n"
    wheel = (
        "Wheel-Version: 1.0\nGenerator: build_wheels.py\n"
        f"Root-Is-Purelib: {str(meta).lower()}\nTag: {tag}\n"
    )
    path = out / f"{stem}-{tag}.whl"
    records: list[str] = []
    with ZipFile(path, "w") as archive:

        def add(member: str, data: bytes, *, executable: bool = False) -> None:
            # Fixed timestamp and stored metadata keep the meta wheel identical across hosts.
            entry = ZipInfo(member)
            entry.create_system = 3
            entry.external_attr = (0o100755 if executable else 0o100644) << 16
            if executable:
                entry.compress_type = ZIP_DEFLATED
            archive.writestr(entry, data)
            if member != f"{info}/RECORD":
                digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(
                    b"="
                )
                records.append(f"{member},sha256={digest.decode()},{len(data)}\n")

        if gateway is not None:
            add(f"{stem}.data/scripts/wing-gateway", gateway, executable=True)
            add(
                f"{info}/licenses/WEBFETCH-NOTICES",
                (ROOT / "gateway/WEBFETCH-NOTICES").read_bytes(),
            )
        add(f"{info}/METADATA", f"{metadata}\n{summary}.\n".encode())
        add(f"{info}/WHEEL", wheel.encode())
        add(f"{info}/licenses/LICENSE", (ROOT / "LICENSE").read_bytes())
        records.append(f"{info}/RECORD,,\n")
        add(f"{info}/RECORD", "".join(records).encode())
    return path


def build(version: str, platform: str, out: Path) -> None:
    semver = pep440_to_semver(version)
    with (ROOT / "Cargo.toml").open("rb") as manifest:
        if tomllib.load(manifest)["workspace"]["package"]["version"] != semver:
            raise ValueError(f"run scripts/sync_version.py {version} before building")
    if platform == "macos":
        for path in out.glob("wing_cli-*.whl"):
            if not path.name.startswith(f"wing_cli-{version}-"):
                raise ValueError(f"unexpected CLI version in {path.name}")
            with ZipFile(path) as archive:
                tag = macos_tag(archive.read(f"wing_cli-{version}.data/scripts/wing"))
            if path.name != f"wing_cli-{version}-py3-none-{tag}.whl":
                raise ValueError(f"{path.name} does not match the CLI target {tag}")
    gateway = build_gateway(version, platform)
    tag = macos_tag(gateway) if platform == "macos" else linux_tag(gateway)
    out.mkdir(parents=True, exist_ok=True)
    print(write_wheel(out, version, gateway, tag))
    print(write_wheel(out, version))


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version", metavar="VERSION")
    parser.add_argument("--platform", choices=TARGETS, required=True)
    parser.add_argument("--out", type=Path, default=Path("dist"))
    args = parser.parse_args()
    try:
        build(args.version, args.platform, args.out)
    except ValueError as exc:
        parser.error(str(exc))


if __name__ == "__main__":
    main()
