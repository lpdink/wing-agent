#!/usr/bin/env python3
"""核对发布 wheel 的构建提交号、文件集合和下载后的 SHA-256。

构建任务使用 --job cli-linux、cli-macos 或 python，按 JOB_WHEELS 检查 dist。
Linux manylinux 容器从宿主写入的 build_commit 取值，macOS 与网关由环境注入。
两个 CLI 在原生 runner 执行 --version，网关读取 Hatch 生成的 _build_info.py。
三份自报值都与本机 HEAD 的前七位比较。元包只参与文件集合和摘要校验。

每个构建写一行 wheels={"head": "<完整 HEAD>", "files": {"<wheel>": "<SHA-256>"}}
到 GITHUB_OUTPUT。--job verify 读取 CLI_LINUX_WHEELS、CLI_MACOS_WHEELS 与
PYTHON_WHEELS，分别核对 dist/wheels-cli-linux、dist/wheels-cli-macos 和
dist/wheels-python 的文件集合及摘要，并核对三个完整 HEAD 与本机 checkout。
新增平台时要同步发布工作流中的构建、artifact 和下载核对配置。

原生 wheel 校验需要发布工具链和 runner。--selftest 用轻量夹具复测入口与下载布局。
"""

from __future__ import annotations

import argparse
import ast
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path
from typing import NoReturn

#: `wing 0.7.0 (a7e7126) built ... [target]` —— 长 `--version` 才带 commit（`-V` 不带）。
VERSION_LINE = re.compile(r"^wing (\S+) \(([^)]+)\)")
PLACEHOLDER_VERSION = "0.0.0"
CLI_TAGS = r"wing_cli-[\w.+!]+(?:-[0-9]\w*)?-[\w.]+-[\w.]+-"
MANYLINUX = r"manylinux(?:_[0-9]+_[0-9]+|1|201[04])_x86_64"
MACOS = r"macosx_[0-9]+_[0-9]+_arm64"
JOB_WHEELS = {
    "cli-linux": (rf"{CLI_TAGS}{MANYLINUX}(?:\.{MANYLINUX})*\.whl",),
    "cli-macos": (rf"{CLI_TAGS}{MACOS}(?:\.{MACOS})*\.whl",),
    "python": (
        r"wing_gateway-[\w.+!]+(?:-[0-9]\w*)?-py3-none-any\.whl",
        r"wing_agent-[\w.+!]+(?:-[0-9]\w*)?-py3-none-any\.whl",
    ),
}


def fail(message: str) -> NoReturn:
    print(f"::error::{message}", file=sys.stderr)
    raise SystemExit(1)


def expected_head() -> str:
    # Annotated tag 触发时，$GITHUB_SHA 可能与 checkout 后的 HEAD 不同。
    result = subprocess.run(
        ["git", "rev-parse", "HEAD"], capture_output=True, text=True, check=False
    )
    if result.returncode != 0:
        fail(f"git rev-parse HEAD failed: {result.stderr.strip()}")
    return result.stdout.strip()


def check_cli(wheel: Path, want: str) -> None:
    with tempfile.TemporaryDirectory() as tmp:
        with zipfile.ZipFile(wheel) as archive:
            members = [
                n for n in archive.namelist() if n.endswith(".data/scripts/wing")
            ]
        if len(members) != 1:
            fail(f"{wheel.name}: expected one .data/scripts/wing, got {members}")

        result = subprocess.run(
            ["unzip", "-o", "-q", str(wheel), members[0], "-d", tmp],
            capture_output=True,
            text=True,
            check=False,
        )
        if result.returncode != 0:
            fail(f"{wheel.name}: unzip failed: {result.stderr.strip()}")

        binary = Path(tmp) / members[0]
        binary.chmod(0o755)
        version = subprocess.run(
            [str(binary), "--version"], capture_output=True, text=True, check=False
        )
        if version.returncode != 0:
            fail(f"{wheel.name}: --version exited {version.returncode}")
        line = version.stdout.strip()
        print(f"{wheel.name}: {line}")

        match = VERSION_LINE.match(line)
        if match is None:
            fail(f"{wheel.name}: unparsable --version line: {line!r}")
        version_field, commit_field = match.groups()
        if version_field == PLACEHOLDER_VERSION:
            fail(f"{wheel.name}: version not injected ({version_field})")
        if commit_field != want:
            fail(f"{wheel.name}: commit is {commit_field!r}, expected {want!r}")


def check_gateway(wheel: Path, want: str) -> None:
    with zipfile.ZipFile(wheel) as archive:
        member = "wing/_build_info.py"
        copies = archive.namelist().count(member)
        if copies == 0:
            fail(f"{wheel.name}: {member} missing")
        if copies != 1:
            fail(f"{wheel.name}: duplicate {member}")
        try:
            build_info = ast.parse(archive.read(member).decode())
        except (SyntaxError, UnicodeError) as exc:
            fail(f"{wheel.name}: invalid _build_info.py: {exc}")

    annotations = {"version": "str", "commit": "str | None"}
    values: dict[str, ast.expr] = {}
    for node in build_info.body:
        if not isinstance(node, ast.AnnAssign) or not isinstance(node.target, ast.Name):
            fail(
                f"{wheel.name}: expected only annotated version and commit assignments in _build_info.py"
            )
        name = node.target.id
        if name in values:
            fail(f"{wheel.name}: duplicate {name} assignments in _build_info.py")
        if node.value is None or ast.unparse(node.annotation) != annotations.get(name):
            fail(f"{wheel.name}: invalid {name} assignment in _build_info.py")
        values[name] = node.value
    for name in annotations:
        if name not in values:
            fail(f"{wheel.name}: no {name} field in _build_info.py")

    # 运行时同时导入 version 和 commit，缺任一字段都会丢失自报提交号。
    version = values["version"]
    if (
        not isinstance(version, ast.Constant)
        or not isinstance(version.value, str)
        or not version.value
    ):
        fail(
            f"{wheel.name}: invalid version literal {ast.unparse(version)!r} in _build_info.py"
        )
    try:
        commit = ast.literal_eval(values["commit"])
    except (SyntaxError, ValueError):
        fail(
            f"{wheel.name}: invalid commit literal {ast.unparse(values['commit'])!r}, expected {want!r}"
        )
    if commit is None or commit == "":
        fail(f"{wheel.name}: commit not injected ({commit!r}), expected {want!r}")
    if not isinstance(commit, str) or commit != want:
        fail(f"{wheel.name}: commit is {commit!r}, expected {want!r}")
    print(f"{wheel.name}: commit={commit}")


def check_names(job: str, names: list[str]) -> None:
    patterns = JOB_WHEELS[job]
    if len(names) != len(patterns) or any(
        sum(re.fullmatch(pattern, name, re.ASCII) is not None for name in names) != 1
        for pattern in patterns
    ):
        fail(
            f"{job}: wheel set mismatch: expected one of each {patterns}, got {sorted(names)}"
        )


def sha256(wheel: Path) -> str:
    with wheel.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def check_build(dist: Path, job: str, head: str) -> None:
    wheels = sorted(dist.glob("*.whl"))
    check_names(job, [wheel.name for wheel in wheels])
    want = head[:7]
    print(f"expected commit: {want}")
    for wheel in wheels:
        if not wheel.is_file() or wheel.is_symlink():
            fail(f"{job}: expected a regular wheel file: {wheel.name}")
        if job.startswith("cli-"):
            check_cli(wheel, want)
        elif wheel.name.startswith("wing_gateway-"):
            check_gateway(wheel, want)

    files = {wheel.name: sha256(wheel) for wheel in wheels}
    output = "wheels=" + json.dumps(
        {"head": head, "files": files}, separators=(",", ":")
    )
    if output_path := os.environ.get("GITHUB_OUTPUT"):
        with Path(output_path).open("a", encoding="utf-8") as stream:
            stream.write(output + "\n")
    print(output)


def manifest_env(job: str) -> str:
    return job.upper().replace("-", "_") + "_WHEELS"


def unique_object(pairs: list[tuple[str, object]]) -> dict[str, object]:
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("duplicate JSON keys")
    return result


def read_manifest(job: str, head: str) -> dict[str, str]:
    variable = manifest_env(job)
    try:
        manifest = json.loads(
            os.environ.get(variable, ""), object_pairs_hook=unique_object
        )
    except ValueError as exc:
        fail(f"{job}: missing or invalid {variable} output: {exc}")
    if not isinstance(manifest, dict) or manifest.keys() != {"head", "files"}:
        fail(f"{job}: expected head and files in {variable} output")
    recorded_head = manifest["head"]
    if not isinstance(recorded_head, str) or not re.fullmatch(
        r"[0-9a-f]{40}", recorded_head
    ):
        fail(f"{job}: invalid full HEAD in {variable} output: {recorded_head!r}")
    if recorded_head != head:
        fail(f"{job}: HEAD is {recorded_head}, expected {head}")
    files = manifest["files"]
    if not isinstance(files, dict):
        fail(
            f"{job}: expected a map of wheel names to SHA-256 digests in {variable} output"
        )
    check_names(job, list(files))
    for name, digest in files.items():
        if not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest):
            fail(f"{job}: invalid SHA-256 for {name}: {digest!r}")
    return files


def verify_download(dist: Path, head: str) -> None:
    expected = {f"wheels-{job}": job for job in JOB_WHEELS}
    entries = {entry.name: entry for entry in dist.iterdir()}
    if entries.keys() != expected.keys():
        fail(
            f"{dist}: artifact set mismatch: expected {sorted(expected)}, got {sorted(entries)}"
        )
    for directory, job in expected.items():
        artifact = entries[directory]
        if not artifact.is_dir() or artifact.is_symlink():
            fail(f"{job}: expected an artifact directory: {artifact}")
        files = read_manifest(job, head)
        wheels = {wheel.name: wheel for wheel in artifact.iterdir()}
        if wheels.keys() != files.keys():
            fail(
                f"{job}: file set mismatch: expected {sorted(files)}, got {sorted(wheels)}"
            )
        for name, wheel in wheels.items():
            if not wheel.is_file() or wheel.is_symlink():
                fail(f"{job}: expected a regular wheel file: {name}")
            actual = sha256(wheel)
            if actual != files[name]:
                fail(
                    f"{job}: SHA-256 mismatch for {name}: expected {files[name]}, got {actual}"
                )
    wheel_count = sum(map(len, JOB_WHEELS.values()))
    print(
        f"Verified {wheel_count} downloaded wheels against build HEAD {head} and SHA-256 digests"
    )


def run_gate(
    dist: Path, job: str, env: dict[str, str]
) -> subprocess.CompletedProcess[str]:
    script = Path(__file__).resolve()
    return subprocess.run(
        [sys.executable, str(script), str(dist), "--job", job],
        cwd=script.parents[2],
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )


def selftest_builds(root: Path, env: dict[str, str], head: str) -> dict[str, str]:
    want = head[:7]
    wrong = ("1" if want.startswith("0") else "0") + want[1:]
    linux = "wing_cli-0.9.0-py3-none-manylinux_2_28_x86_64.whl"
    linux_multi = (
        "wing_cli-0.9.0-py3-none-manylinux_2_17_x86_64.manylinux2014_x86_64.whl"
    )
    macos = "wing_cli-0.9.0-py3-none-macosx_11_0_arm64.whl"
    newer_macos = "wing_cli-0.9.0-py3-none-macosx_14_0_arm64.whl"
    gateway = "wing_gateway-0.9.0-py3-none-any.whl"
    duplicate_gateway = gateway.replace("0.9.0", "0.9.1")
    meta = "wing_agent-0.9.0-py3-none-any.whl"
    unknown = "other-0.9.0-py3-none-any.whl"
    version = "version: str = '0.9.0'\n"
    good = f"commit: str | None = {want!r}\n"
    bad = f"commit: str | None = {wrong!r}\n"

    def cli(commit: str) -> str:
        return (
            '#!/bin/sh\n[ "$1" = --version ] || exit 2\n'
            'echo "$0" >> "$SELFTEST_CLI_LOG"\n'
            f"echo 'wing 0.9.0 ({commit}) built sample [target]'\n"
        )

    g, a = (gateway, good), (meta, "version = '0.9.0'\n")
    linux_wheel, macos_wheel = (linux, cli(want)), (macos, cli(want))
    cases: list[tuple[str, list[tuple[str, str | None]], str]] = [
        ("cli-linux", [linux_wheel], ""),
        ("cli-macos", [macos_wheel], ""),
        ("python", [g, a], ""),
        ("cli-linux", [(linux_multi, cli(want))], ""),
        ("cli-macos", [(newer_macos, cli(want))], ""),
        ("python", [(gateway, f'commit: str | None = "{want}"\n'), a], ""),
        ("python", [], "wheel set mismatch"),
        ("python", [a], "wheel set mismatch"),
        ("python", [(unknown, "")], "wheel set mismatch"),
        ("python", [g], "wheel set mismatch"),
        ("python", [a, linux_wheel], "wheel set mismatch"),
        ("cli-linux", [g], "wheel set mismatch"),
        ("cli-macos", [linux_wheel], "wheel set mismatch"),
        ("python", [g, a, (unknown, "")], "wheel set mismatch"),
        ("python", [g, a, linux_wheel], "wheel set mismatch"),
        ("python", [(gateway, bad), a, linux_wheel], "wheel set mismatch"),
        ("python", [g, (duplicate_gateway, bad)], "wheel set mismatch"),
        (
            "python",
            [g, a, (duplicate_gateway, "commit: str | None = None\n")],
            "wheel set mismatch",
        ),
        ("cli-linux", [linux_wheel, (macos, cli(wrong))], "wheel set mismatch"),
        ("cli-linux", [(linux, cli(wrong))], f"commit is {wrong!r}, expected {want!r}"),
        ("cli-macos", [(macos, cli(wrong))], f"commit is {wrong!r}, expected {want!r}"),
    ]
    cases.extend(
        ("python", [(gateway, content), a], error)
        for content, error in [
            (None, "wing/_build_info.py missing"),
            ("", "no commit field"),
            ("commit: str | None = None\n", "commit not injected"),
            ("commit: str | None = ''\n", "commit not injected"),
            (bad, f"commit is {wrong!r}, expected {want!r}"),
            ("commit: str | None = 'unknown'\n", "commit is 'unknown'"),
            ("commit: str | None = abcdef0\n", "invalid commit literal"),
            (f"commit: str | None = '{want}\n", "invalid _build_info.py"),
            ("commit: str | None = 1234567\n", "commit is 1234567"),
            (good + bad, "duplicate commit assignments"),
            (good + f"commit = {wrong!r}\n", "expected only annotated"),
        ]
    )
    cases.append(("python", [(gateway, good), a], "no version field"))
    manifests: dict[str, str] = {}
    publish = root / "publish" / "dist"
    for index, (job, wheels, error) in enumerate(cases):
        case = root / str(index)
        dist = case / "dist"
        dist.mkdir(parents=True)
        (dist / ".gitignore").touch()
        for name, content in wheels:
            if name.startswith("wing_cli-"):
                member = "wing_cli-0.9.0.data/scripts/wing"
            elif name.startswith("wing_gateway-"):
                member = "wing/_build_info.py"
            else:
                member = "wing_agent/_version.py"
            with zipfile.ZipFile(dist / name, "w") as archive:
                if content is not None:
                    if member == "wing/_build_info.py" and error != "no version field":
                        content = version + content
                    archive.writestr(member, content)
        output, cli_log = case / "output", case / "cli.log"
        result = run_gate(
            dist,
            job,
            env | {"GITHUB_OUTPUT": str(output), "SELFTEST_CLI_LOG": str(cli_log)},
        )
        assert result.returncode == bool(error), (job, wheels, result)
        calls_cli = (
            len(wheels) == 1
            and job.startswith("cli-")
            and error != "wheel set mismatch"
        )
        assert (
            cli_log.read_text().count("\n") if cli_log.exists() else 0
        ) == calls_cli, result
        if error:
            assert error in result.stderr and not output.exists(), result
            continue
        line = output.read_text().strip()
        files = {
            name: hashlib.sha256((dist / name).read_bytes()).hexdigest()
            for name, _ in wheels
        }
        assert line.startswith("wheels=") and json.loads(
            line.removeprefix("wheels=")
        ) == {
            "head": head,
            "files": files,
        }, result
        if job not in manifests:
            artifact = publish / f"wheels-{job}"
            artifact.mkdir(parents=True)
            for name in files:
                shutil.copyfile(dist / name, artifact / name)
            manifests[job] = line.removeprefix("wheels=")
    return manifests


def selftest_downloads(
    root: Path, env: dict[str, str], manifests: dict[str, str]
) -> None:
    publish = root / "publish" / "dist"
    env = env | {manifest_env(job): manifest for job, manifest in manifests.items()}
    python_dir = "wheels-python"
    gateway = next((publish / python_dir).glob("wing_gateway-*.whl")).name
    meta = next((publish / python_dir).glob("wing_agent-*.whl")).name
    other_head = json.loads(manifests["cli-macos"])["head"]
    other_head = other_head[:-1] + ("1" if other_head.endswith("0") else "0")
    macos_manifest = json.loads(manifests["cli-macos"])
    macos_manifest["head"] = other_head
    cases = [
        (
            "missing-gateway",
            lambda dist: (dist / python_dir / gateway).unlink(),
            "file set mismatch",
        ),
        (
            "missing-artifact",
            lambda dist: shutil.rmtree(dist / "wheels-cli-macos"),
            "artifact set mismatch",
        ),
        (
            "extra-file",
            lambda dist: (dist / python_dir / "notes.txt").touch(),
            "file set mismatch",
        ),
        (
            "extra-directory",
            lambda dist: (dist / "wheels-other").mkdir(),
            "artifact set mismatch",
        ),
        (
            "replaced-meta",
            lambda dist: (dist / python_dir / meta).write_bytes(b"other"),
            "SHA-256 mismatch",
        ),
    ]
    for name, alter, error in cases:
        dist = root / name / "dist"
        shutil.copytree(publish, dist)
        alter(dist)
        result = run_gate(dist, "verify", env)
        assert result.returncode == 1 and error in result.stderr, (name, result)

    valid_macos_manifest = json.loads(manifests["cli-macos"])
    for value, error in [
        (json.dumps(macos_manifest), "HEAD is"),
        (json.dumps(valid_macos_manifest | {"files": []}), "expected a map"),
        (json.dumps(valid_macos_manifest | {"files": {}}), "wheel set mismatch"),
        (
            json.dumps(
                valid_macos_manifest
                | {"files": dict.fromkeys(valid_macos_manifest["files"], 42)}
            ),
            "invalid SHA-256",
        ),
        ("", "missing or invalid CLI_MACOS_WHEELS"),
        ("{", "missing or invalid CLI_MACOS_WHEELS"),
        ("{}", "expected head and files"),
        (json.dumps({"head": other_head[:7], "files": {}}), "invalid full HEAD"),
        (
            manifests["cli-macos"].replace('"files":{', '"files":null,"files":{'),
            "duplicate JSON keys",
        ),
    ]:
        result = run_gate(publish, "verify", env | {"CLI_MACOS_WHEELS": value})
        assert result.returncode == 1 and error in result.stderr, result

    release = root / "release" / "dist"
    shutil.copytree(publish, release)
    expected = sorted(
        f"dist/wheels-{job}/{name}"
        for job, data in manifests.items()
        for name in json.loads(data)["files"]
    )
    for dist in (publish, release):
        result = run_gate(dist, "verify", env)
        assert result.returncode == 0, result
        expanded = subprocess.check_output(
            ["bash", "-c", "printf '%s\\n' dist/*/*.whl"], cwd=dist.parent, text=True
        )
        assert len(expected) == 4 and sorted(expanded.splitlines()) == expected, (
            expanded
        )

    (release / python_dir / gateway).write_bytes(b"other")
    first = run_gate(publish, "verify", env)
    second = run_gate(release, "verify", env)
    assert first.returncode == 0, first
    assert (
        second.returncode == 1 and f"SHA-256 mismatch for {gateway}" in second.stderr
    ), second


def selftest() -> None:
    script = Path(__file__).resolve()
    repo = script.parents[2]
    env = os.environ.copy()
    env.pop("GITHUB_OUTPUT", None)
    head = subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=repo, text=True
    ).strip()
    env["WING_COMMIT_HASH"] = "ignored-by-gate"
    for job in JOB_WHEELS:
        env.pop(manifest_env(job), None)

    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        manifests = selftest_builds(root, env, head)
        selftest_downloads(root, env, manifests)
    print("Wheel gate selftest passed")


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument(
        "dist", type=Path, nargs="?", help="wheel or artifact directory"
    )
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument(
        "--job",
        choices=[*JOB_WHEELS, "verify"],
        help="check one build or verify a download",
    )
    mode.add_argument(
        "--selftest", action="store_true", help="exercise the gate with local fixtures"
    )
    args = parser.parse_args()
    if args.selftest:
        if not __debug__:
            fail("--selftest requires Python assertions to be enabled")
        selftest()
        return 0
    if args.dist is None:
        parser.error("dist is required with --job")
    if not args.dist.is_dir():
        fail(f"{args.job}: directory missing: {args.dist}")
    head = expected_head()
    try:
        if args.job == "verify":
            verify_download(args.dist, head)
        else:
            check_build(args.dist, args.job, head)
    except (OSError, zipfile.BadZipFile) as exc:
        fail(f"{args.job}: {exc}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
