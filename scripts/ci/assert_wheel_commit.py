#!/usr/bin/env python3
"""Check release wheels against this checkout (Python 3.12, Linux readelf).

--job linux/macos checks three native wheels after installation smoke and
records their digests. Only Linux ships the meta wheel. --job verify checks
those outputs against the two downloaded artifacts. For local cross-builds,
--job local reads both triples from DIST/{linux,macos} without executing them.
"""

from __future__ import annotations

import argparse
import base64
import csv
import hashlib
import io
import json
import os
import platform
import re
import stat
import struct
import subprocess
import sys
import tempfile
import zipfile
from email.message import Message
from email.parser import BytesParser
from pathlib import Path
from typing import Literal

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from scripts.sync_version import pep440_to_semver as semver

Mode = Literal["native", "verify", "local"]

PLATFORMS = {"linux": "x86_64-unknown-linux-gnu", "macos": "aarch64-apple-darwin"}
COMMANDS = {"wing_cli": "wing", "wing_gateway": "wing-gateway"}


def require(valid: bool, message: str) -> None:
    if not valid:
        raise ValueError(message)


def git(*args: str) -> str:
    return subprocess.check_output(["git", *args], text=True).strip()


def sha256(path: Path) -> str:
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def unique_object(pairs: list[tuple[str, object]]) -> dict[str, object]:
    result = dict(pairs)
    require(len(result) == len(pairs), "duplicate JSON keys")
    return result


def check_macos(binary: bytes, tag: str) -> None:
    magic, cpu, _, kind, count, size = struct.unpack_from("<6I", binary)
    require((magic, cpu, kind) == (0xFEEDFACF, 0x100000C, 2), "expected arm64 Mach-O")
    offset = 32
    versions = []
    for _ in range(count):
        command, length = struct.unpack_from("<II", binary, offset)
        require(8 <= length <= len(binary) - offset, "bad Mach-O load command")
        if command == 0x32:  # LC_BUILD_VERSION
            system, minimum = struct.unpack_from("<II", binary, offset + 8)
            require(system == 1 and length >= 24, "expected macOS build version")
            versions.append((minimum >> 16, minimum >> 8 & 255))
        offset += length
    require(offset == size + 32 and len(versions) == 1, "invalid Mach-O build version")
    major, minor = versions[0]
    require(
        major >= 11 and tag == f"macosx_{major}_{minor}_arm64",
        f"wrong macOS tag {tag} for {versions}",
    )


def check_linux(binary: bytes, tag: str, path: Path) -> None:
    kind, machine = struct.unpack_from("<HH", binary, 16)
    require(
        binary.startswith(b"\x7fELF\x02\x01\x01") and machine == 62 and kind in (2, 3),
        "expected x86_64 ELF",
    )
    info = subprocess.check_output(
        ["readelf", "-V", str(path)], text=True, env={**os.environ, "LC_ALL": "C"}
    )
    required = max(
        (int(n) for n in re.findall(r"Name: GLIBC_2\.([0-9]+)", info)), default=0
    )
    for part in tag.split("."):
        match = re.fullmatch(r"manylinux_2_([1-9][0-9]*)_x86_64", part)
        limit = int(match[1]) if match else {"manylinux2014_x86_64": 17}.get(part, 0)
        require(
            0 < limit <= 28 and required <= limit,
            f"wrong manylinux tag {tag} for GLIBC_2.{required}",
        )


def check_binary(
    binary: bytes,
    project: str,
    job: str,
    tag: str,
    version: str,
    commit: str,
    mode: Mode,
) -> None:
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / COMMANDS[project]
        path.write_bytes(binary)
        if job == "linux":
            check_linux(binary, tag, path)
        else:
            check_macos(binary, tag)
        if project == "wing_gateway":
            # Native installed health is checked by smoke_wheels.py on both runners.
            for value in (
                b"CGO_ENABLED=0",
                (version + "\0").encode(),
                (commit + "\0").encode(),
            ):
                require(value in binary, f"missing gateway build value {value!r}")
            return
        prefix = f"{semver(version)} ({commit}) built "
        target = f"[{PLATFORMS[job]}]"
        require(
            prefix.encode() in binary and target.encode() in binary,
            "wrong CLI build identity",
        )
        if mode == "native":
            path.chmod(0o755)
            line = subprocess.check_output(
                [str(path), "--version"], text=True, timeout=30
            ).strip()
            require(
                line.startswith(f"wing {prefix}") and line.endswith(target),
                f"wrong CLI --version: {line}",
            )
            print(line)


def headers(data: bytes, expected: dict[str, str]) -> Message:
    fields = BytesParser().parsebytes(data)
    require(not fields.defects, f"invalid wheel headers: {fields.defects}")
    for key, value in expected.items():
        require(fields.get_all(key) == [value], f"expected {key}: {value}")
    return fields


def check_record(files: dict[str, bytes], record: str) -> None:
    rows = list(csv.reader(io.StringIO(files[record].decode())))
    require(
        len(rows) == len(files) and {row[0] for row in rows} == files.keys(),
        "wrong RECORD file list",
    )
    for name, digest, length in rows:
        data = files[name]
        encoded = (
            base64.urlsafe_b64encode(hashlib.sha256(data).digest())
            .rstrip(b"=")
            .decode()
        )
        expected = ("", "") if name == record else ("sha256=" + encoded, str(len(data)))
        require((digest, length) == expected, f"RECORD mismatch: {name}")


def check_wheel(path: Path, job: str, version: str, head: str, mode: Mode) -> None:
    project, wheel_version, python, abi, tag = path.name.removesuffix(".whl").split("-")
    require(
        path.suffix == ".whl"
        and (wheel_version, python, abi) == (version, "py3", "none"),
        f"wrong wheel name {path.name}",
    )
    meta = project == "wing_agent"
    require(not meta or tag == "any", "meta wheel must be universal")
    stem = f"{project}-{version}"
    info = stem + ".dist-info/"
    script = "" if meta else f"{stem}.data/scripts/{COMMANDS[project]}"
    with zipfile.ZipFile(path) as archive:
        names = archive.namelist()
        require(len(names) == len(set(names)), "duplicate wheel member")
        for member in archive.infolist():
            permissions = member.external_attr >> 16
            require(
                stat.S_IFMT(permissions) in (0, stat.S_IFREG)
                and permissions & 0o7000 == 0,
                f"unsafe wheel member {member.filename}",
            )
            if member.filename == script:
                require(
                    permissions & 0o777 == 0o755, f"wrong executable mode: {script}"
                )
        files = {name: archive.read(name) for name in names}
    require(
        files.get(info + "licenses/LICENSE") == Path("LICENSE").read_bytes(),
        "wrong or missing LICENSE",
    )
    expected = {
        info + name for name in ("WHEEL", "METADATA", "RECORD", "licenses/LICENSE")
    }
    if script:
        expected.add(script)
    if project == "wing_gateway":
        notices = info + "licenses/WEBFETCH-NOTICES"
        require(
            files.get(notices) == Path("gateway/WEBFETCH-NOTICES").read_bytes(),
            "wrong or missing WebFetch notices",
        )
        expected.add(notices)
    # Recent maturin versions include the Rust dependency inventory by default.
    sbom = info + "sboms/wing.cyclonedx.json"
    if project == "wing_cli" and sbom in files:
        require(json.loads(files[sbom])["bomFormat"] == "CycloneDX", "invalid CLI SBOM")
        expected.add(sbom)
    require(
        files.keys() == expected, f"wrong wheel contents: {files.keys() ^ expected}"
    )
    check_record(files, info + "RECORD")
    metadata = headers(
        files[info + "METADATA"],
        {
            "Name": project.replace("_", "-"),
            "Version": version,
            "Requires-Python": ">=3.12",
            "License-Expression": "Apache-2.0",
        },
    )
    license_files = ["LICENSE"]
    if project == "wing_gateway":
        license_files.append("WEBFETCH-NOTICES")
    require(
        sorted(metadata.get_all("License-File", [])) == license_files,
        "wrong License-File headers",
    )
    require("License" not in metadata, "conflicting License header")
    metadata_versions = metadata.get_all("Metadata-Version", [])
    require(
        len(metadata_versions) == 1
        and re.fullmatch(r"2\.(?:[4-9]|[1-9][0-9]+)", metadata_versions[0]) is not None,
        "invalid Metadata-Version",
    )
    requirements = sorted(
        re.sub(r"\s+", "", dep) for dep in metadata.get_all("Requires-Dist", [])
    )
    pins = [f"{name.replace('_', '-')}=={version}" for name in COMMANDS] if meta else []
    require(requirements == pins, f"unexpected dependencies: {requirements}")
    wheel = headers(
        files[info + "WHEEL"],
        {"Wheel-Version": "1.0", "Root-Is-Purelib": str(meta).lower()},
    )
    tags = [f"py3-none-{part}" for part in tag.split(".")]
    require(
        len(tags) == len(set(tags))
        and sorted(wheel.get_all("Tag", [])) == sorted(tags),
        f"wrong WHEEL tags: {tags}",
    )
    if script:
        check_binary(files[script], project, job, tag, version, head[:7], mode)


def check_directory(
    directory: Path,
    job: str,
    version: str,
    head: str,
    *,
    mode: Mode,
) -> dict[str, str]:
    require(
        directory.is_dir() and not directory.is_symlink(),
        f"missing or unsafe directory {directory}",
    )
    if mode == "native":
        expected = ("Linux", "x86_64") if job == "linux" else ("Darwin", "arm64")
        require(
            (platform.system(), platform.machine()) == expected,
            f"requires native {job} runner",
        )
    paths = sorted(directory.iterdir())
    projects = list(COMMANDS)
    if job == "linux" or mode != "verify":
        projects.append("wing_agent")
    require(
        sorted(p.name.split("-")[0] for p in paths) == sorted(projects),
        f"wrong {job} wheel set: {paths}",
    )
    for path in paths:
        require(path.is_file() and not path.is_symlink(), f"unsafe wheel {path}")
        print(f"Checking {job} {path.name}")
        check_wheel(path, job, version, head, mode)
    return {path.name: sha256(path) for path in paths}


def manifest(head: str, version: str, files: dict[str, str]) -> dict[str, object]:
    return {"head": head, "version": version, "files": files}


def verify(dist: Path, version: str, *, local: bool) -> dict[Path, str]:
    semver(version)
    head = git("rev-parse", "HEAD")
    require(
        {p.name for p in dist.iterdir()} == PLATFORMS.keys(),
        "expected linux and macos directories",
    )
    result = {}
    meta = f"wing_agent-{version}-py3-none-any.whl"
    for job in PLATFORMS:
        directory = dist / job
        files = check_directory(
            directory, job, version, head, mode="local" if local else "verify"
        )
        if job == "macos" and local:
            require(
                files.pop(meta) == result[dist / "linux" / meta], "meta wheels differ"
            )
        result.update({directory / name: digest for name, digest in files.items()})
        if not local:
            # macOS tested the same reproducible meta wheel, shipped once by Linux.
            files[meta] = result[dist / "linux" / meta]
            recorded = json.loads(
                os.environ[f"{job.upper()}_WHEELS"], object_pairs_hook=unique_object
            )
            require(
                recorded == manifest(head, version, files),
                f"{job} HEAD/version/file/SHA-256 manifest mismatch",
            )
    ordered = dict(
        sorted(result.items(), key=lambda pair: (pair[0].name == meta, pair[0].name))
    )
    print(json.dumps(manifest(head, version, {p.name: d for p, d in ordered.items()})))
    return ordered


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dist", type=Path, nargs="?")
    parser.add_argument("--version")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--job", choices=[*PLATFORMS, "verify", "local"])
    mode.add_argument("--selftest", action="store_true")
    args = parser.parse_args()
    if args.selftest:
        subprocess.run(
            [sys.executable, str(Path(__file__).with_name("release_selftest.py"))],
            check=True,
        )
        return
    if not args.dist or not args.version:
        parser.error("--job requires dist and --version")
    if args.job in ("verify", "local"):
        verify(args.dist, args.version, local=args.job == "local")
        return
    semver(args.version)
    head = git("rev-parse", "HEAD")
    files = check_directory(args.dist, args.job, args.version, head, mode="native")
    output = f"{args.job}=" + json.dumps(
        manifest(head, args.version, files), separators=(",", ":")
    )
    print(output)
    if output_path := os.environ.get("GITHUB_OUTPUT"):
        with Path(output_path).open("a") as stream:
            print(output, file=stream)


if __name__ == "__main__":
    main()
