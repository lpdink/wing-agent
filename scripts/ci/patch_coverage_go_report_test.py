"""Exercise CI coverage output, revision selection and baseline failure handling."""

from __future__ import annotations

import contextlib
import io
import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import coverage_report
from patch_coverage_go_unit import measure, resolve_merge_base


class ReportTest(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.go = {
            "current_sha": "merge",
            "merge_base": "fork",
            "current": {"covered": 13, "total": 20},
            "baseline": {"covered": 6, "total": 10},
        }
        self.gate = {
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

    def report(
        self,
        target: str,
        *,
        unit_result: str = "success",
        gate_result: str = "failure",
        merge_base: str = "fork",
    ) -> str:
        for name, data in (
            ("go", self.go),
            ("gate", self.gate),
            ("python", {"totals": {"percent_covered": 71}}),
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
                    "--base-ref",
                    target,
                    "--go-json",
                    str(self.root / "go"),
                    "--patch-go",
                    str(self.root / "gate"),
                    "--python-json",
                    str(self.root / "python"),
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

    def test_targets_keep_rust_and_use_their_own_gate(self) -> None:
        legacy = self.report("develop")
        self.assertIn("Python", legacy)
        self.assertIn("71.0%", legacy)
        self.assertIn("87.00%", legacy)
        self.assertNotIn("Go 单测", legacy)
        current = self.report("develop-v2")
        self.assertTrue(current.startswith("<!-- wing-coverage -->\n"))
        self.assertIn("87.00%", current)
        self.assertNotIn("Python", current)
        self.assertIn("50.0% | 1 / 2 | ≥ 90.0% | ❌", current)
        self.assertIn("gateway/file.go</code> | 1 / 2 | 42", current)
        self.assertIn("6 / 10（60.00%） | 13 / 20（65.00%） | +5.00 pp", current)
        for sha in ("fork", "merge", "head", "base"):
            self.assertIn(f"`{sha}`", current)

    def test_missing_artifacts_and_failed_tests_are_visible(self) -> None:
        self.go = self.gate = None
        current = self.report(
            "develop-v2", unit_result="skipped", gate_result="skipped"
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
        current = self.report("develop-v2")
        self.assertIn("❌ 判定失败", current)
        self.assertIn("missing coverage block", current)
        self.assertIn("本轮覆盖率剖面缺失、为空或不完整", current)
        self.assertNotIn("无改动行", current)

    def test_baseline_failure_preserves_current_and_withholds_delta(self) -> None:
        self.go["baseline"] = {"error": "基线测试未通过"}
        self.gate.update(covered=0, total=0, percent=None, files=[], ok=True)
        current = self.report("develop-v2", gate_result="success")
        self.assertIn("0 / 0 | ≥ 90.0% | ✅ 无改动行", current)
        self.assertIn("| — | 13 / 20（65.00%） | — |", current)
        self.assertIn("基线测试未通过", current)

    def test_unresolved_merge_base_preserves_patch_and_current_total(self) -> None:
        self.go.update(
            merge_base="", baseline={"error": "无法解析本轮 PR 的 merge-base"}
        )
        current = self.report("develop-v2", merge_base="")
        self.assertIn("50.0% | 1 / 2 | ≥ 90.0% | ❌", current)
        self.assertIn("| — | 13 / 20（65.00%） | — |", current)
        self.assertIn("无法解析本轮 PR 的 merge-base", current)

    def test_mismatched_artifact_shas_are_rejected(self) -> None:
        self.go["current_sha"] = "other"
        self.gate["merge_base"] = "other"
        current = self.report("develop-v2")
        self.assertIn("缺少与本轮 SHA 匹配的单测总量产物", current)
        self.assertIn("缺少有效的增量门禁产物", current)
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

    def test_same_gateway_tree_reuses_current_totals(self) -> None:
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

    def test_failing_baseline_has_no_totals(self) -> None:
        (self.root / "gateway/go.mod").write_text(
            "module example.invalid/other\n", encoding="utf-8"
        )
        self.git("add", "gateway/go.mod")
        tree = self.git("write-tree")
        baseline = self.git("commit-tree", tree, "-m", "different gateway")
        numbers = {"total": 100, "covered": 60}
        with (
            patch("patch_coverage_go_unit._totals", return_value=numbers),
            patch(
                "patch_coverage_go_unit._baseline",
                side_effect=subprocess.CalledProcessError(1, "make"),
            ),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            report = measure(self.root, self.root / "profile", baseline)
        self.assertEqual(report["current"], numbers)
        self.assertIn("基线测试未通过", report["baseline"]["error"])
        self.assertNotIn("total", report["baseline"])


if __name__ == "__main__":
    unittest.main()
