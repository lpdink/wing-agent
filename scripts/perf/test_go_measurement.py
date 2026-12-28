"""Exercise the suite matrix against local Git history without building the product."""

import json
import subprocess
import sys
from pathlib import Path
from unittest.mock import patch

import ab
import pytest
import report
from common import gateway_problem


@pytest.mark.parametrize("has_go", [False, True])
def test_comparison_matrix(tmp_path: Path, has_go: bool) -> None:
    repo = tmp_path / "repo"
    _, old = ab._init_scratch_repo(repo)
    (repo / "gateway").mkdir()
    (repo / "gateway/go.mod").write_text("module example.invalid/gateway\n")
    ab.git(repo, "add", "gateway/go.mod")
    ab._git_commit(repo, "add Go")
    base = ab.git(repo, "rev-parse", "HEAD") if has_go else old
    ab._git_commit(repo, "update head", allow_empty=True)
    head = ab.git(repo, "rev-parse", "HEAD")
    harness = ab._copy_harness(tmp_path / "harness")
    for suite in ab.SUITE_NAMES:
        ab._write_stub(harness, "ok", suite)
    work = tmp_path / "measure"
    result = subprocess.run(
        [
            sys.executable,
            str(harness / "ab.py"),
            "--repo",
            str(repo),
            "--workdir",
            str(work),
            "--base-ref",
            base,
            "--rounds",
            "2",
            "--no-prepare",
        ],
        text=True,
        capture_output=True,
        check=True,
    )
    assert ab._parse_order(result.stdout) == [
        (suite, side, number)
        for suite in ab.SUITE_NAMES
        for number in (1, 2)
        for side in ("base", "head")
        if side == "head" or has_go or suite == "rust"
    ]
    path = work / "ab.json"
    payload = json.loads(path.read_text())
    assert payload["base_sha"] == base and payload["head_sha"] == head
    assert payload["meta"]["head_only"] == ([] if has_go else ["tui", "gateway"])
    assert len(payload["comparisons"]) == 18
    for entry in payload["comparisons"]:
        assert len(entry["head"]) == 2
        if has_go or entry["suite"] == "rust":
            assert len(entry["base"]) == 2 and entry["delta_pct"] is not None
        else:
            assert entry["base"] == [] and entry["delta_pct"] is None
            assert entry["verdict"] == "n/a"
    body = report.render_comment(report.merge_reports([payload]))
    assert ("不可比，仅测 head" in body) == (not has_go)
    assert ("轮交错 A/B" in body) == has_go
    for option in ("--base-sha", "--head-sha"):
        assert report.main(["--json", str(path), option, "0" * 40]) == 2


def test_gateway_build_failure_is_visible(tmp_path: Path) -> None:
    repo = tmp_path / "repo"
    base, _ = ab._init_scratch_repo(repo)
    (repo / "Makefile").write_text("build-go:\n\t@echo failed-to-build; exit 1\n")
    work = tmp_path / "measure"
    assert (
        ab.main(
            [
                "--repo",
                str(repo),
                "--base-ref",
                base,
                "--workdir",
                str(work),
                "--suites",
                "gateway",
            ]
        )
        == 1
    )
    payload = json.loads((work / "ab.json").read_text())
    (failure,) = payload["failures"]
    assert failure["side"] == "head" and "failed-to-build" in failure["log_tail"]
    assert not payload["comparisons"] and not (work / "base").exists()
    assert "套件失败" in (work / "comment.md").read_text()


def test_gateway_must_belong_to_side(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    repo = tmp_path / "repo"
    base, head = ab._init_scratch_repo(repo)
    side = ab.side_for("head", repo, tmp_path)
    monkeypatch.setenv("CARGO_TARGET_DIR", str(tmp_path / "shared"))
    monkeypatch.setenv("WING_GATEWAY_BIN", "/wrong")
    env = ab.side_env(side)
    assert (
        env["WING_GATEWAY_BIN"]
        == env["WING_GATEWAY_CMD"]
        == str(repo / "target/go/wing-gateway")
    )
    assert env["CARGO_TARGET_DIR"] == str(repo / "target")
    assert env["WING_BIN"] == str(repo / "target/release/wing")
    assert gateway_problem(repo, side.gateway_bin)
    side.gateway_bin.parent.mkdir(parents=True)
    side.gateway_bin.touch(mode=0o755)
    monkeypatch.syspath_prepend(str(ab.REPO_ROOT / "scripts/ci"))
    from go_probe import GATEWAY_PACKAGE

    with (
        patch("subprocess.check_output", return_value=head),
        patch("subprocess.run") as run,
    ):
        for revision in (base, head):
            run.return_value = subprocess.CompletedProcess(
                [], 0, f"\tpath\t{GATEWAY_PACKAGE}\n\tbuild\tvcs.revision={revision}\n"
            )
            assert (gateway_problem(repo, side.gateway_bin) is None) == (
                revision == head
            )
            assert run.call_args.args[0] == ["go", "version", "-m", side.gateway_bin]
