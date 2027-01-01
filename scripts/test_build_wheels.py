"""Release builder checks using only the Python standard library."""

from __future__ import annotations

import base64
import csv
import hashlib
import struct
import tempfile
import tomllib
import unittest
from email.parser import BytesParser
from pathlib import Path
from zipfile import ZipFile

from build_wheels import linux_tag, macos_tag, write_wheel
from sync_version import ROOT, pep440_to_semver, sync


class ReleaseTests(unittest.TestCase):
    def test_release_checkout(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "crates/wing").mkdir(parents=True)
            (root / "LICENSE").write_bytes(b"example\n")
            cargo = root / "Cargo.toml"
            cargo.write_bytes((ROOT / "Cargo.toml").read_bytes())
            for suffix, semver in (
                ("", ""),
                ("a0", "-alpha.0"),
                ("b2", "-beta.2"),
                ("rc3", "-rc.3"),
                (".dev4", "-dev.4"),
            ):
                sync(root, f"0.11.0{suffix}")
                package = tomllib.loads(cargo.read_text())["workspace"]["package"]
                self.assertEqual(package["version"], f"0.11.0{semver}")
            self.assertEqual((root / "crates/wing/LICENSE").read_bytes(), b"example\n")

    def test_invalid_versions(self) -> None:
        for version in (
            "0.0.0",
            "v1.2.3",
            "1.2",
            "01.2.3",
            "1.2.3RC1",
            "1.2.3rc01",
            "1.2.3+local",
            "1.2.3.dev",
            "1.2.3-rc.1",
            "1.2.3a1.dev2",
            "1.2.3\n",
            "1.2.3rc１",
            "1.2.3.post1",
            f"{2**64}.1.2",
        ):
            with self.subTest(version=version), self.assertRaises(ValueError):
                pep440_to_semver(version)

    def test_macos_deployment_target(self) -> None:
        header = struct.pack("<8I", 0xFEEDFACF, 0x0100000C, 0, 2, 2, 32, 0, 0)
        prefix = header + struct.pack("<II", 0x1B, 8)
        for major in (11, 13, 26):
            command = struct.pack("<6I", 0x32, 24, 1, major << 16, 26 << 16, 0)
            self.assertEqual(macos_tag(prefix + command), f"macosx_{major}_0_arm64")
        for platform, version in ((2, 13 << 16), (1, 0), (1, 0x0D0100)):
            with self.assertRaises(ValueError):
                macos_tag(
                    prefix + struct.pack("<6I", 0x32, 24, platform, version, 0, 0)
                )

    def test_dynamic_elf_is_not_manylinux(self) -> None:
        binary = bytearray(120)
        binary[:6] = b"\x7fELF\x02\x01"
        struct.pack_into("<HH", binary, 16, 2, 62)
        struct.pack_into("<Q", binary, 32, 64)
        struct.pack_into("<HH", binary, 54, 56, 1)
        for segment in (2, 3):
            struct.pack_into("<I", binary, 64, segment)
            with self.assertRaises(ValueError):
                linux_tag(bytes(binary))

    def test_gateway_includes_webfetch_notices(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = write_wheel(
                Path(tmp), "0.11.0", gateway=b"example", platform="macosx_13_0_arm64"
            )
            with ZipFile(path) as archive:
                metadata = BytesParser().parsebytes(
                    archive.read("wing_gateway-0.11.0.dist-info/METADATA")
                )
                self.assertEqual(
                    metadata.get_all("License-File"), ["LICENSE", "WEBFETCH-NOTICES"]
                )
                self.assertEqual(
                    archive.read(
                        "wing_gateway-0.11.0.dist-info/licenses/WEBFETCH-NOTICES"
                    ),
                    (ROOT / "gateway/WEBFETCH-NOTICES").read_bytes(),
                )

    def test_reproducible_meta_wheel(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            version = "0.11.0rc1"
            path = write_wheel(Path(tmp), version)
            first = path.read_bytes()
            self.assertEqual(first, write_wheel(Path(tmp), version).read_bytes())
            info = f"wing_agent-{version}.dist-info"
            with ZipFile(path) as archive:
                self.assertTrue(
                    all(n.startswith(f"{info}/") for n in archive.namelist())
                )
                metadata = BytesParser().parsebytes(archive.read(f"{info}/METADATA"))
                self.assertEqual(
                    metadata.get_all("Requires-Dist"),
                    [f"wing-cli=={version}", f"wing-gateway=={version}"],
                )
                self.assertEqual(
                    archive.read(f"{info}/licenses/LICENSE"),
                    (ROOT / "LICENSE").read_bytes(),
                )
                record = f"{info}/RECORD"
                rows = list(csv.reader(archive.read(record).decode().splitlines()))
                self.assertCountEqual([row[0] for row in rows], archive.namelist())
                self.assertEqual(rows[-1], [record, "", ""])
                for name, digest, size in rows[:-1]:
                    data = archive.read(name)
                    expected = (
                        base64.urlsafe_b64encode(hashlib.sha256(data).digest())
                        .decode()
                        .rstrip("=")
                    )
                    self.assertEqual(
                        (digest, size), (f"sha256={expected}", str(len(data)))
                    )


if __name__ == "__main__":
    unittest.main()
