"""Exercise CI coverage output, revision selection and baseline failure handling."""

from __future__ import annotations

import contextlib
import io
import json
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from typing import Any
from unittest.mock import patch

import coverage_report
from patch_coverage_go_unit import _baseline, _can_reuse, measure, resolve_merge_base


class ReportTest(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.go: dict[str, Any] = {
            "current_sha": "merge",
            "merge_base": "fork",
            "current": {"covered": 13, "total": 20},
            "baseline": {"covered": 6, "total": 10},
        }
        self.gate: dict[str, Any] = {
            "lang": "go",
            "base": "base",
            "merge_base": "base",
            "min": 90.0,
            "ok": False,
            "percent": 50.0,
            "covered": 1,
            "total": 2,
            "files": [
                {"path": "gateway/file.go", "covered": 1, "total": 2, "missing": [42]}
            ],
        }

        self.rust_gate = {
            **self.gate,
            "lang": "rust",
            "files": [{"path": "src/lib.rs", "covered": 1, "total": 2, "missing": [3]}],
        }

    def report(
        self,
        *,
        unit_result: str = "success",
        gate_result: str = "failure",
        merge_base: str = "fork",
        missing: bool = False,
    ) -> str:
        for name, data in (
            ("go", None if missing else self.go),
            ("gate", None if missing else self.gate),
            ("patch-rust", None if missing else self.rust_gate),
            (
                "rust",
                {
                    "data": [
                        {
                            "totals": {
                                "lines": {"percent": 87},
                                "regions": {"percent": 80},
                            }
                        }
                    ]
                },
            ),
        ):
            if data is not None:
                (self.root / name).write_text(json.dumps(data), encoding="utf-8")
        output = self.root / "comment.md"
        with (
            contextlib.redirect_stdout(io.StringIO()),
            contextlib.redirect_stderr(io.StringIO()),
        ):
            coverage_report.main(
                [
                    "--go-json",
                    str(self.root / "go"),
                    "--patch-go",
                    str(self.root / "gate"),
                    "--patch-rust",
                    str(self.root / "patch-rust"),
                    "--rust-json",
                    str(self.root / "rust"),
                    "--out-md",
                    str(output),
                    "--merge-base",
                    merge_base,
                    "--current-sha",
                    "merge",
                    "--pr-head-sha",
                    "head",
                    "--base-sha",
                    "base",
                    "--go-unit-result",
                    unit_result,
                    "--go-gate-result",
                    gate_result,
                    "--go-result",
                    "failure",
                ]
            )
        return output.read_text(encoding="utf-8")

    def test_go_and_rust_use_their_own_gate(self) -> None:
        current = self.report()
        self.assertTrue(current.startswith("<!-- wing-coverage -->\n"))
        self.assertIn("87.00%", current)
        self.assertNotIn("Python", current)
        self.assertIn("Rust（行） | 50.0% | 1 / 2 | ≥ 90.0% | ❌", current)
        self.assertIn("`src/lib.rs` | 3", current)
        self.assertIn("Go 单测（行） | 50.0% | 1 / 2 | ≥ 90.0% | ❌", current)
        self.assertIn("gateway/file.go</code> | 1 / 2 | 42", current)
        self.assertIn("6 / 10（60.00%） | 13 / 20（65.00%） | +5.00 pp", current)
        for sha in ("fork", "merge", "head", "base"):
            self.assertIn(f"`{sha}`", current)

    def test_no_gateway_shows_current_without_verdict_or_delta(self) -> None:
        self.go["baseline"] = {"error": "基线没有 Go 网关，总量不可比"}
        self.gate.update(ok=True, skipped="基线没有 Go 网关，增量不可比")
        current = self.report(gate_result="success")
        self.assertIn("50.0% | 1 / 2 | — | ⏭️ 增量不可比", current)
        self.assertIn("基线没有 Go 网关，总量不可比", current)
        self.assertIn("| — | 13 / 20（65.00%） | — |", current)
        self.assertNotIn("无改动行", current)
        self.assertNotIn("改动行覆盖率低于门禁", current)

    def test_small_delta_keeps_exact_counts_and_gate_verdict(self) -> None:
        self.go.update(
            baseline={"covered": 18404, "total": 23489},
            current={"covered": 18396, "total": 23489},
        )
        body = self.report()
        self.assertIn("-0.03 pp", body)
        self.assertIn("18396 / 23489", body)
        self.assertIn("测量噪声", body)
        self.assertIn("50.0% | 1 / 2 | ≥ 90.0% | ❌", body)
        self.go["baseline"] = {**self.go["current"], "reused": True}
        reused = self.report()
        self.assertIn("复用本轮", reused)
        self.assertIn("+0.00 pp", reused)
        self.assertNotIn("测量噪声", reused)

    def test_missing_artifacts_and_failed_tests_are_visible(self) -> None:
        current = self.report(
            unit_result="skipped", gate_result="skipped", missing=True
        )
        self.assertIn("缺少有效的增量门禁产物", current)
        self.assertIn("本轮单测步骤 `skipped`，总量不可用", current)
        self.assertNotIn("无改动行", current)

    def test_incomplete_profile_is_a_gate_error(self) -> None:
        self.gate.update(
            covered=0, total=0, percent=None, files=[], error="missing coverage block"
        )
        self.go.update(
            current={"error": "missing coverage block"}, baseline={"error": "基线跳过"}
        )
        current = self.report()
        self.assertIn("❌ 判定失败", current)
        self.assertIn("missing coverage block", current)
        self.assertIn("本轮覆盖率剖面缺失、为空或不完整", current)
        self.assertNotIn("无改动行", current)

    def test_baseline_failure_preserves_current_and_withholds_delta(self) -> None:
        self.go["baseline"] = {"error": "基线测试未通过"}
        self.gate.update(covered=0, total=0, percent=None, files=[], ok=True)
        current = self.report(gate_result="success")
        self.assertIn("0 / 0 | ≥ 90.0% | ✅ 无改动行", current)
        self.assertIn("| — | 13 / 20（65.00%） | — |", current)
        self.assertIn("基线测试未通过", current)

    def test_unresolved_merge_base_preserves_patch_and_current_total(self) -> None:
        self.go.update(
            merge_base="", baseline={"error": "无法解析本轮 PR 的 merge-base"}
        )
        current = self.report(merge_base="")
        self.assertIn("Go 单测（行） | 50.0% | 1 / 2 | ≥ 90.0% | ❌", current)
        self.assertIn("| — | 13 / 20（65.00%） | — |", current)
        self.assertIn("无法解析本轮 PR 的 merge-base", current)

    def test_mismatched_artifact_shas_are_rejected(self) -> None:
        self.go["current_sha"] = "other"
        self.gate["merge_base"] = "other"
        self.rust_gate["merge_base"] = "other"
        current = self.report()
        self.assertIn("缺少与本轮 SHA 匹配的单测总量产物", current)
        self.assertIn("缺少有效的增量门禁产物", current)
        self.assertIn("缺少匹配的 patch 产物", current)
        self.assertNotIn("65.00%", current)
        self.assertNotIn("50.0%", current)


class RevisionTest(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.git("init", "-q")
        (self.root / "gateway").mkdir()
        (self.root / "gateway/go.mod").write_text(
            "module example.invalid/unit\n", encoding="utf-8"
        )
        self.git("add", "gateway/go.mod")
        tree = self.git("write-tree")
        self.fork = self.git("commit-tree", tree, "-m", "fork")
        self.base = self.git("commit-tree", tree, "-p", self.fork, "-m", "PR base")
        self.head = self.git("commit-tree", tree, "-p", self.fork, "-m", "PR head")
        self.merge = self.git(
            "commit-tree", tree, "-p", self.base, "-p", self.head, "-m", "PR merge"
        )
        self.git("update-ref", "HEAD", self.merge)

    def git(self, *args: str) -> str:
        return subprocess.check_output(
            [
                "git",
                "-c",
                "user.name=selftest",
                "-c",
                "user.email=selftest@invalid",
                *args,
            ],
            cwd=self.root,
            text=True,
        ).strip()

    def test_fork_point_uses_pr_head_instead_of_merge_commit(self) -> None:
        self.assertEqual(self.git("merge-base", self.base, self.merge), self.base)
        self.assertEqual(
            resolve_merge_base(self.root, self.base, self.head, self.merge), self.fork
        )
        with self.assertRaises(ValueError):
            resolve_merge_base(self.root, self.base, self.head, self.head)

    def test_only_readme_or_unchanged_gateway_reuses_current_totals(self) -> None:
        (self.root / "gateway/README.md").write_text("docs\n")
        self.git("add", "gateway")
        docs = self.git("commit-tree", self.git("write-tree"), "-m", "docs")
        self.assertTrue(_can_reuse(self.root, self.fork, self.merge))
        self.git("update-ref", "HEAD", docs)
        numbers = {"total": 100, "covered": 60}
        with patch("patch_coverage_go_unit._totals", return_value=numbers) as totals:
            report = measure(self.root, self.root / "profile", self.fork)
        self.assertEqual(report["current"], numbers)
        self.assertEqual(report["baseline"], {**numbers, "reused": True})
        totals.assert_called_once()

    def test_unresolved_merge_base_skips_baseline_test(self) -> None:
        numbers = {"total": 100, "covered": 60}
        with (
            patch("patch_coverage_go_unit._totals", return_value=numbers),
            patch("patch_coverage_go_unit._baseline") as baseline,
        ):
            report = measure(self.root, self.root / "profile", "")
        baseline.assert_not_called()
        self.assertEqual(report["current"], numbers)
        self.assertEqual(report["merge_base"], "")
        self.assertIn("无法解析本轮 PR 的 merge-base", report["baseline"]["error"])

    def test_no_gateway_in_merge_base_skips_only_the_baseline(self) -> None:
        self.git("read-tree", "--empty")
        old = self.git("commit-tree", self.git("write-tree"), "-m", "pre-gateway")
        numbers = {"total": 100, "covered": 60}
        with (
            patch("patch_coverage_go_unit._totals", return_value=numbers),
            patch("patch_coverage_go_unit._baseline") as baseline,
        ):
            report = measure(self.root, self.root / "profile", old)
        baseline.assert_not_called()
        self.assertEqual(report["current"], numbers)
        self.assertIn("基线没有 Go 网关，总量不可比", report["baseline"]["error"])

    def test_non_documentation_inputs_force_baseline(self) -> None:
        for name in (
            "go.mod",
            "go.sum",
            "code.go",
            "code_test.go",
            "v1.sql",
            "testdata/x.json",
        ):
            with self.subTest(name=name):
                self.git("read-tree", self.fork)
                path = self.root / "gateway" / name
                path.parent.mkdir(exist_ok=True)
                path.write_text("changed\n")
                self.git("add", str(path))
                sha = self.git("commit-tree", self.git("write-tree"), "-m", name)
                self.assertFalse(_can_reuse(self.root, self.fork, sha))

    def test_real_archive_make_and_linked_fixture(self) -> None:
        repo = Path(__file__).resolve().parents[2]
        shutil.copyfile(repo / "Makefile", self.root / "Makefile")
        app = self.root / "gateway/internal/app"
        link = app / "testdata/http_wire_api"
        link.parent.mkdir(parents=True)
        link.symlink_to("../../../../crates/wing-api-client/tests/fixtures")
        fixture = self.root / "crates/wing-api-client/tests/fixtures/value.txt"
        fixture.parent.mkdir(parents=True)
        (app / "code.go").write_text(
            'package app\nfunc Read(value string) string {\n if value == "old" {\n'
            '  value = "ok"\n }\n return value\n}\n'
        )
        (app / "code_test.go").write_text(
            'package app\nimport ("os"; "testing")\nfunc TestRead(t *testing.T) {\n'
            ' data, err := os.ReadFile("testdata/http_wire_api/value.txt")\n'
            ' if err != nil || Read(string(data)) != "ok" { t.Fatal(err, string(data)) }\n}\n'
        )
        revisions = {}
        for value in ("old", "ok"):
            fixture.write_text(value)
            self.git("add", "gateway", "crates")
            revisions[value] = self.git(
                "commit-tree", self.git("write-tree"), "-m", value
            )
        self.git("update-ref", "HEAD", revisions["ok"])
        profile = self.root / "current.out"
        subprocess.run(
            ["go", "test", "-count=1", f"-coverprofile={profile}", "./..."],
            cwd=self.root / "gateway",
            check=True,
        )
        with self.subTest("fixture-only change invalidates reuse"):
            self.assertFalse(_can_reuse(self.root, revisions["old"], revisions["ok"]))
        with self.subTest("archived Go tests see the old fixture"):
            report = measure(self.root, profile, revisions["old"])
            self.assertNotIn("error", report["baseline"])
            self.assertNotIn("reused", report["baseline"])
            self.assertEqual(report["current"], {"covered": 2, "total": 3})
            self.assertEqual(report["baseline"], {"covered": 3, "total": 3})
        self.assertEqual(link.joinpath("value.txt").read_text(), "ok")

    def test_archive_rejects_link_outside_repository(self) -> None:
        (self.root / "outside").symlink_to("../external")
        self.git("add", "outside")
        sha = self.git("commit-tree", self.git("write-tree"), "-m", "outside")
        with self.assertRaises(tarfile.LinkOutsideDestinationError):
            _baseline(self.root, sha)

    def test_real_archive_make_and_embedded_readme(self) -> None:
        repo = Path(__file__).resolve().parents[2]
        shutil.copyfile(repo / "Makefile", self.root / "Makefile")
        gateway = self.root / "gateway"
        (gateway / "code.go").write_text(
            'package unit\nimport _ "embed"\n//go:embed *.md\nvar doc string\n'
            'func Read() string {\n if doc == "old" {\n  result := "ok"\n  return result\n }\n return doc\n}\n'
        )
        (gateway / "code_test.go").write_text(
            'package unit\nimport "testing"\n'
            'func TestRead(t *testing.T) { if Read() != "ok" { t.Fatal("bad doc") } }\n'
        )
        revisions = {}
        for content in ("old", "bad", "ok"):
            (gateway / "README.md").write_text(content)
            self.git("add", "gateway")
            revisions[content] = self.git(
                "commit-tree", self.git("write-tree"), "-m", content
            )
        self.git("update-ref", "HEAD", revisions["ok"])
        profile = self.root / "current.out"
        subprocess.run(
            ["go", "test", "-count=1", f"-coverprofile={profile}", "./..."],
            cwd=gateway,
            check=True,
        )
        for version in ("old", "bad"):
            output = self.root / "report.json"
            result = subprocess.run(
                [
                    sys.executable,
                    str(repo / "scripts/ci/patch_coverage_go_unit.py"),
                    "measure",
                    "--profile",
                    str(profile),
                    "--merge-base",
                    revisions[version],
                    "--out-json",
                    str(output),
                ],
                cwd=self.root,
                capture_output=True,
                text=True,
                check=True,
            )
            report = json.loads(output.read_text())
            self.assertGreater(report["current"]["covered"], 0)
            baseline = report["baseline"]
            if version == "old":
                self.assertNotIn("error", baseline, result.stdout + result.stderr)
                self.assertNotIn("reused", baseline)
                self.assertNotEqual(baseline["covered"], report["current"]["covered"])
            else:
                self.assertIn("bad doc", result.stdout)
                self.assertIn("基线测试未通过", baseline["error"])
                self.assertNotIn("total", baseline)


if __name__ == "__main__":
    unittest.main()
