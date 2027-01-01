"""Offline release regression tests. No remote clients are invoked."""

from __future__ import annotations

import base64
import hashlib
import io
import json
import os
import struct
import subprocess
import sys
import tempfile
import unittest
import zipfile
from email.message import Message
from pathlib import Path
from unittest.mock import call, patch
from urllib.error import HTTPError

import assert_wheel_commit as gate
import publish_wheels as ship

VERSION = "0.11.0rc1"
HEAD = gate.git("rev-parse", "HEAD")
TAG = f"refs/tags/v{VERSION}"
PROJECTS = ("wing_cli", "wing_gateway", "wing_agent")


def fixture(directory: Path, project: str, defect: str = "") -> Path:
    job = directory.name
    meta = project == "wing_agent"
    stem = f"{project}-{VERSION}"
    info = stem + ".dist-info/"
    tag = "manylinux_2_28_x86_64" if job == "linux" else "macosx_14_0_arm64"
    if meta:
        tag = "any"
    if defect == "platform":
        tag = "macosx_11_0_arm64" if job == "macos" else "linux_x86_64"
    if defect == "glibc-limit":
        tag = "manylinux_2_29_x86_64"
    path = directory / f"{stem}-py3-none-{tag}.whl"
    metadata = f"Metadata-Version: 2.4\nName: {project.replace('_', '-')}\nVersion: {VERSION}\nRequires-Python: >=3.12\n"
    metadata += "License-Expression: Apache-2.0\nLicense-File: LICENSE\n"
    if project == "wing_gateway" and defect != "notices-header":
        metadata += "License-File: WEBFETCH-NOTICES\n"
    if defect == "expression":
        metadata = metadata.replace("Apache-2.0", "MIT")
    if defect == "missing-expression":
        metadata = metadata.replace("License-Expression: Apache-2.0\n", "")
    if defect == "missing-file":
        metadata = metadata.replace("License-File: LICENSE\n", "")
    if defect == "file":
        metadata = metadata.replace(
            "License-File: LICENSE", "License-File: LICENSE.txt"
        )
    if defect == "duplicate-file":
        metadata += "License-File: LICENSE\n"
    if defect == "legacy-license":
        metadata += "License: MIT\n"
    if defect == "old-metadata":
        metadata = metadata.replace("Metadata-Version: 2.4", "Metadata-Version: 2.3")
    if meta:
        metadata += f"Requires-Dist: wing-cli=={VERSION}\nRequires-Dist: wing-gateway=={VERSION}\n"
    if defect == "pins":
        metadata = metadata.replace("==", ">=")
    if defect == "version":
        metadata += "Version: 42\n"
    wheel = f"Wheel-Version: 1.0\nRoot-Is-Purelib: {str(meta).lower()}\nTag: py3-none-{tag}\n"
    if defect == "tag":
        wheel += "Tag: py3-none-any\n"
    files = {
        info + "licenses/LICENSE": b"wrong"
        if defect == "license"
        else Path("LICENSE").read_bytes(),
        info + "METADATA": metadata.encode(),
        info + "WHEEL": wheel.encode(),
    }
    if project == "wing_gateway" and defect != "notices":
        files[info + "licenses/WEBFETCH-NOTICES"] = Path(
            "gateway/WEBFETCH-NOTICES"
        ).read_bytes()
    if defect == "module":
        files["wing_agent/__init__.py"] = b""
    if not meta:
        if job == "linux":
            header = struct.pack(
                "<16sHHIQQQIHHHHHH",
                b"\x7fELF\x02\x01\x01",
                2,
                62,
                1,
                0,
                0,
                0,
                0,
                64,
                0,
                0,
                0,
                0,
                0,
            )
        else:
            header = struct.pack(
                "<14I",
                0xFEEDFACF,
                0x100000C,
                0,
                2,
                1,
                24,
                0,
                0,
                0x32,
                24,
                1,
                14 << 16,
                0,
                0,
            )
        commit = "unknown" if defect == "commit" else HEAD[:7]
        identity = (
            f"{gate.semver(VERSION)} ({commit}) built now [{gate.PLATFORMS[job]}]"
            if project == "wing_cli"
            else f"CGO_ENABLED=0\0{VERSION}\0{commit}\0"
        )
        if defect == "binary-version":
            identity = identity.replace("0.11.0", "0.0.0")
        data = header + identity.encode()
        files[stem + ".data/scripts/" + gate.COMMANDS[project]] = (
            b"!" + data[1:] if defect == "architecture" else data
        )
    record = ""
    for name, data in files.items():
        digest = (
            base64.urlsafe_b64encode(hashlib.sha256(data).digest()).decode().strip("=")
        )
        record += f"{name},sha256={digest},{len(data)}\n"
    files[info + "RECORD"] = (record + info + "RECORD,,\n").encode()
    if defect == "record":
        files[info + "METADATA"] += b"\n"
    with zipfile.ZipFile(path, "w") as archive:
        for name, data in files.items():
            member = zipfile.ZipInfo(name)
            mode = 0o755 if ".data/scripts/" in name and defect != "mode" else 0o644
            member.external_attr = (0o100000 | mode) << 16
            archive.writestr(member, data)
    return path


class WheelTests(unittest.TestCase):
    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.dist = Path(temp.name)
        self.outputs = {}
        for job in gate.PLATFORMS:
            directory = self.dist / job
            directory.mkdir()
            wheels = [fixture(directory, project) for project in PROJECTS]
            files = {path.name: gate.sha256(path) for path in wheels}
            self.outputs[job.upper() + "_WHEELS"] = json.dumps(
                gate.manifest(HEAD, VERSION, files)
            )

    def test_dry_run_cli_and_native_manifest_verification(self) -> None:
        script = Path(ship.__file__)
        env = {
            "PATH": os.environ["PATH"],
            "HOME": str(self.dist),
            "PYTHONDONTWRITEBYTECODE": "1",
        }
        if sys.platform == "linux":
            # setup-python can link the interpreter against libpython in its prefix.
            env["LD_LIBRARY_PATH"] = str(Path(sys.base_prefix) / "lib")
        result = subprocess.check_output(
            [
                sys.executable,
                str(script),
                "dry-run",
                str(self.dist),
                "--version",
                VERSION,
            ],
            env=env,
            text=True,
        )
        planned = [
            line.split()[2]
            for line in result.splitlines()
            if line.startswith("Would publish")
        ]
        self.assertEqual(len(set(planned)), 5)
        self.assertTrue(planned[-1].startswith("wing_agent-"))
        with patch.dict(os.environ, self.outputs):
            with self.assertRaisesRegex(ValueError, "wheel set"):
                gate.verify(self.dist, VERSION, local=False)
            meta = next((self.dist / "macos").glob("wing_agent*"))
            with zipfile.ZipFile(meta, "a") as archive:
                archive.comment = b"different bytes"
            with self.assertRaisesRegex(ValueError, "meta wheels differ"):
                gate.verify(self.dist, VERSION, local=True)
            meta.unlink()
            files = gate.verify(self.dist, VERSION, local=False)
            self.assertEqual(planned, [path.name for path in files])
            self.assertEqual(gate.sha256(next(iter(files))), next(iter(files.values())))
            original = self.outputs["MACOS_WHEELS"]
            for bad in (
                original.replace(HEAD, HEAD[:7]),
                original.replace(VERSION, "0.11.0"),
                original.replace('"head":', '"head":null,"head":'),
                "{}",
                "",
            ):
                os.environ["MACOS_WHEELS"] = bad
                with self.assertRaises(ValueError):
                    gate.verify(self.dist, VERSION, local=False)
            os.environ.update(self.outputs)
            with zipfile.ZipFile(next(iter(files)), "a") as archive:
                archive.comment = b"repacked"
            with self.assertRaisesRegex(ValueError, "SHA-256"):
                gate.verify(self.dist, VERSION, local=False)

    def test_verify_requires_five_wheels_at_the_same_full_head(self) -> None:
        macos = self.dist / "macos"
        next(macos.glob("wing_agent-*.whl")).unlink()
        other = HEAD[:-1] + ("0" if HEAD[-1] != "0" else "1")
        with patch.dict(os.environ, self.outputs):
            for key, value in self.outputs.items():
                with (
                    patch.dict(os.environ, {key: value.replace(HEAD, other)}),
                    self.assertRaisesRegex(ValueError, "HEAD"),
                ):
                    gate.verify(self.dist, VERSION, local=False)
            next(macos.glob("wing_gateway-*.whl")).unlink()
            with self.assertRaisesRegex(ValueError, "wheel set"):
                gate.verify(self.dist, VERSION, local=False)

    def test_offline_retry(self) -> None:
        wheels = gate.verify(self.dist, VERSION, local=True)
        with tempfile.TemporaryDirectory() as tmp:
            existing = Path(tmp) / "existing.json"
            argv = [
                "ship",
                "dry-run",
                str(self.dist),
                "--version",
                VERSION,
                "--existing",
                str(existing),
            ]
            with (
                patch.object(sys, "argv", argv),
                patch("urllib.request.urlopen") as http,
                patch.object(ship, "gh") as gh,
            ):
                inventory = {
                    path.name: digest for path, digest in list(wheels.items())[:-1]
                }
                existing.write_text(json.dumps(inventory))
                with patch.object(sys, "stdout", new_callable=io.StringIO) as output:
                    ship.main()
                    self.assertEqual(output.getvalue().count("Would publish"), 1)
                    self.assertIn("Would publish wing_agent-", output.getvalue())
                existing.write_text(json.dumps(inventory | {"extra": "unwanted"}))
                with self.assertRaisesRegex(ValueError, "unexpected remote file"):
                    ship.main()
                http.assert_not_called()
                gh.assert_not_called()

    def test_invalid_wheels(self) -> None:
        for job in gate.PLATFORMS:
            for project in PROJECTS:
                cases = {
                    "record": "RECORD mismatch",
                    "tag": "WHEEL tags",
                    "version": "expected Version",
                    "license": "LICENSE",
                    "expression": "License-Expression",
                    "missing-expression": "License-Expression",
                    "file": "License-File",
                    "missing-file": "License-File",
                    "duplicate-file": "License-File",
                    "legacy-license": "conflicting License",
                    "old-metadata": "Metadata-Version",
                }
                if project == "wing_agent":
                    cases.update({"pins": "dependencies", "module": "wheel contents"})
                else:
                    cases.update(
                        {
                            "mode": "executable",
                            "architecture": "ELF|Mach-O",
                            "platform": "tag",
                            "commit": "build",
                            "binary-version": "build",
                        }
                    )
                if project == "wing_gateway":
                    cases["notices"] = "WebFetch notices"
                    cases["notices-header"] = "License-File"
                for defect, message in cases.items():
                    with self.subTest(job=job, project=project, defect=defect):
                        path = fixture(self.dist / job, project, defect)
                        with self.assertRaisesRegex(ValueError, message):
                            gate.check_wheel(path, job, VERSION, HEAD, "verify")

    def test_manylinux_ceiling(self) -> None:
        directory = self.dist / "linux"
        next(directory.glob("wing_cli-*.whl")).unlink()
        path = fixture(directory, "wing_cli", "glibc-limit")
        for mode in ("local", "native", "verify"):
            with (
                self.subTest(mode=mode),
                self.assertRaisesRegex(ValueError, "manylinux_2_29"),
            ):
                gate.check_wheel(path, "linux", VERSION, HEAD, mode)
        argv = ["ship", "dry-run", str(self.dist), "--version", VERSION]
        with (
            patch.object(sys, "argv", argv),
            self.assertRaisesRegex(ValueError, "manylinux_2_29"),
        ):
            ship.main()

    def test_native_cli(self) -> None:
        path = next((self.dist / "linux").glob("wing_cli-*.whl"))
        expected = f"wing 0.11.0-rc.1 ({HEAD[:7]}) built now [x86_64-unknown-linux-gnu]"
        with patch.object(
            subprocess, "check_output", side_effect=["", expected]
        ) as run:
            gate.check_wheel(path, "linux", VERSION, HEAD, "native")
            self.assertEqual(run.call_args.args[0][-1], "--version")
        with (
            patch.object(subprocess, "check_output", side_effect=["", "wing 0.0.0"]),
            self.assertRaisesRegex(ValueError, "--version"),
        ):
            gate.check_wheel(path, "linux", VERSION, HEAD, "native")
        with (
            patch.object(subprocess, "check_output", return_value="Name: GLIBC_2.34"),
            self.assertRaisesRegex(ValueError, "GLIBC"),
        ):
            gate.check_wheel(path, "linux", VERSION, HEAD, "verify")

    def test_layout(self) -> None:
        extra = self.dist / "extra"
        extra.mkdir()
        with self.assertRaisesRegex(ValueError, "directories"):
            gate.verify(self.dist, VERSION, local=True)
        extra.rmdir()
        wheel = next((self.dist / "linux").iterdir())
        wheel.unlink()
        with self.assertRaisesRegex(ValueError, "wheel set"):
            gate.verify(self.dist, VERSION, local=True)
        wheel.symlink_to(Path("LICENSE").resolve())
        with self.assertRaisesRegex(ValueError, "unsafe wheel"):
            gate.verify(self.dist, VERSION, local=True)


class EventTests(unittest.TestCase):
    def test_versions(self) -> None:
        for suffix, cargo in (
            ("", ""),
            ("a1", "-alpha.1"),
            ("b2", "-beta.2"),
            ("rc0", "-rc.0"),
            (".dev3", "-dev.3"),
        ):
            self.assertEqual(gate.semver("0.11.0" + suffix), "0.11.0" + cargo)
        for invalid in (
            "",
            "0.0.0",
            "1.2",
            "01.2.3",
            "0.1.0rc01",
            "0.11.0+dev",
            "0.11.0\nx=y",
            "0.11.0;false",
            f"{2**64}.0.1",
            f"0.11.0rc{2**64}",
        ):
            with self.assertRaises(ValueError):
                gate.semver(invalid)

    @patch.dict(
        os.environ,
        GITHUB_EVENT_NAME="workflow_dispatch",
        GITHUB_REF=TAG,
        INPUT_VERSION="0.11.0",
    )
    def test_manual_even_on_tag(self) -> None:
        self.assertEqual(ship.resolve(), ("testpypi", "0.11.0"))
        for target in ("github", "pypi"):
            with (
                patch.object(
                    sys, "argv", ["ship", target, "dist", "--version", "0.11.0"]
                ),
                self.assertRaisesRegex(ValueError, "event"),
            ):
                ship.main()

    @patch.dict(
        os.environ,
        GITHUB_EVENT_NAME="pull_request",
        GITHUB_REF=TAG,
        INPUT_VERSION=VERSION,
    )
    def test_pr_cannot_publish_even_with_tag_and_manual_input(self) -> None:
        for command in ("pypi", "testpypi", "github"):
            with (
                self.subTest(command=command),
                patch.object(
                    sys, "argv", ["ship", command, "dist", "--version", VERSION]
                ),
                patch.object(ship, "verify") as verify,
                patch.object(ship, "publish_index") as index,
                patch.object(ship, "publish_release") as release,
                self.assertRaisesRegex(ValueError, "expected a v"),
            ):
                ship.main()
            verify.assert_not_called()
            index.assert_not_called()
            release.assert_not_called()

    @patch.dict(os.environ, GITHUB_EVENT_NAME="push", GITHUB_REF=TAG, GITHUB_SHA=HEAD)
    def test_tag_and_ancestry(self) -> None:
        with patch.object(ship, "git", side_effect=[HEAD, HEAD, HEAD, ""]) as git:
            self.assertEqual(ship.resolve(), ("pypi", VERSION))
            git.assert_has_calls(
                [
                    call("rev-parse", "HEAD"),
                    call("rev-parse", "--verify", TAG + "^{commit}"),
                    call("rev-parse", "--verify", HEAD + "^{commit}"),
                    call(
                        "merge-base",
                        "--is-ancestor",
                        HEAD,
                        "refs/remotes/origin/develop",
                    ),
                ]
            )
        with (
            patch.object(ship, "git", side_effect=[HEAD, "other"]),
            self.assertRaisesRegex(ValueError, "tag"),
        ):
            ship.resolve()
        with (
            patch.object(ship, "git", side_effect=[HEAD, HEAD, "other"]),
            self.assertRaisesRegex(ValueError, "pushed commit"),
        ):
            ship.resolve()
        with (
            patch.object(
                ship,
                "git",
                side_effect=[HEAD, HEAD, HEAD, subprocess.CalledProcessError(1, "git")],
            ),
            self.assertRaises(subprocess.CalledProcessError),
        ):
            ship.resolve()
        for event, ref in (
            ("release", TAG),
            ("push", "refs/heads/v0.11.0"),
            ("push", "refs/tags/v0.11.0-rc1"),
        ):
            with (
                patch.dict(os.environ, GITHUB_EVENT_NAME=event, GITHUB_REF=ref),
                self.assertRaises(ValueError),
            ):
                ship.resolve()


class RecoveryTests(unittest.TestCase):
    def setUp(self) -> None:
        self.paths = [
            Path(f"{project}-{VERSION}-py3-none-{tag}.whl")
            for project in PROJECTS[:2]
            for tag in ("manylinux_2_28_x86_64", "macosx_14_0_arm64")
        ]
        self.paths.append(Path(f"wing_agent-{VERSION}-py3-none-any.whl"))
        self.wheels = {
            p: hashlib.sha256(p.name.encode()).hexdigest() for p in self.paths
        }
        self.files = {p.name: digest for p, digest in self.wheels.items()}

    def test_index_http(self) -> None:
        for code in (404, 403, 500):
            error = HTTPError("", code, "error", Message(), None)
            with patch("urllib.request.urlopen", side_effect=error):
                if code == 404:
                    self.assertEqual(ship.index_files("", "wing-cli", VERSION), {})
                else:
                    with self.assertRaises(HTTPError):
                        ship.index_files("", "wing-cli", VERSION)
        file = self.paths[0]
        data = {
            "info": {"name": "wing-cli", "version": VERSION},
            "urls": [
                {
                    "filename": file.name,
                    "digests": {"sha256": self.wheels[file]},
                    "yanked": False,
                }
            ],
        }
        with patch(
            "urllib.request.urlopen", return_value=io.BytesIO(json.dumps(data).encode())
        ):
            self.assertEqual(
                ship.index_files("", "wing-cli", VERSION),
                {file.name: self.wheels[file]},
            )

    def test_index_recovery(self) -> None:
        for target, (index, endpoint) in ship.INDEXES.items():
            for count in range(6):
                existing = dict(list(self.files.items())[:count])
                with (
                    patch.object(
                        ship, "index_files", side_effect=[existing, {}, {}]
                    ) as read,
                    patch("subprocess.run") as run,
                ):
                    ship.publish_index(target, VERSION, self.wheels)
                    self.assertEqual(read.call_count, 3)
                    self.assertEqual(read.call_args.args[0], index)
                    self.assertEqual(
                        [args.args[0][-2:] for args in run.call_args_list],
                        [[endpoint, str(path)] for path in self.paths[count:]],
                    )
        for invalid in ({"extra.whl": ""}, {self.paths[-1].name: "changed"}):
            with (
                patch.object(ship, "index_files", side_effect=[{}, {}, invalid]),
                patch("subprocess.run") as run,
                self.assertRaises(ValueError),
            ):
                ship.publish_index("pypi", VERSION, self.wheels)
            run.assert_not_called()
        with (
            patch.object(ship, "index_files", return_value={}),
            patch(
                "subprocess.run", side_effect=subprocess.CalledProcessError(1, "twine")
            ) as run,
            self.assertRaises(subprocess.CalledProcessError),
        ):
            ship.publish_index("pypi", VERSION, self.wheels)
        self.assertEqual(run.call_count, 1)

    def test_github_recovery(self) -> None:
        draft = {
            "tag_name": f"v{VERSION}",
            "prerelease": True,
            "draft": True,
            "id": 123,
        }
        assets = [
            {"name": name, "digest": f"sha256:{digest}", "state": "uploaded"}
            for name, digest in self.files.items()
        ]
        with (
            patch.object(ship, "pages", side_effect=[[], [draft], [], assets]),
            patch.object(ship, "gh") as gh,
        ):
            ship.publish_release(VERSION, self.wheels)
            self.assertIn("--verify-tag", gh.call_args_list[0].args)
            self.assertIn("--draft", gh.call_args_list[0].args)
            self.assertIn("--prerelease=true", gh.call_args_list[0].args)
            self.assertEqual(gh.call_args_list[-1].args[-1], "draft=false")
        with (
            patch.object(ship, "pages", side_effect=[[draft], assets[:2], assets]),
            patch.object(ship, "gh") as gh,
        ):
            ship.publish_release(VERSION, self.wheels)
            self.assertEqual(
                gh.call_args_list[:-1],
                [
                    call("release", "upload", f"v{VERSION}", str(path))
                    for path in self.paths[2:]
                ],
            )
            self.assertIn("PATCH", gh.call_args.args)
        with (
            patch.object(
                ship, "pages", side_effect=[[draft | {"draft": False}], assets]
            ),
            patch.object(ship, "gh") as gh,
        ):
            ship.publish_release(VERSION, self.wheels)
            gh.assert_not_called()
        for invalid in (
            {"digest": None},
            {"digest": "sha256:changed"},
            {"state": "starter"},
            {"name": "extra.whl"},
        ):
            with (
                patch.object(
                    ship, "pages", side_effect=[[draft], [assets[-1] | invalid]]
                ),
                patch.object(ship, "gh") as gh,
                self.assertRaises(ValueError),
            ):
                ship.publish_release(VERSION, self.wheels)
            gh.assert_not_called()
        with (
            patch.object(ship, "pages", side_effect=[[draft], assets[:4], assets[:4]]),
            patch.object(ship, "gh") as gh,
            self.assertRaisesRegex(ValueError, "incomplete"),
        ):
            ship.publish_release(VERSION, self.wheels)
        gh.assert_called_once_with(
            "release", "upload", f"v{VERSION}", self.paths[-1].name
        )


if __name__ == "__main__":
    unittest.main(verbosity=2, buffer=True)
