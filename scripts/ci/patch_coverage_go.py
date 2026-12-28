"""Match Linux Go coverage blocks to changed source lines."""

from __future__ import annotations

import json
import os
import re
import subprocess
from bisect import bisect_left, bisect_right
from collections.abc import Collection
from pathlib import Path

Position = tuple[int, int]
Span = tuple[Position, Position]

_PROFILE_ROW = re.compile(
    r"(.+):([0-9]+)\.([0-9]+),([0-9]+)\.([0-9]+) ([0-9]+) ([0-9]+)"
)
_COVER_TABLES = re.compile(
    r"^\s*Pos: \[3 \* ([0-9]+)\]uint32\{\n(.*?)^\s*\},\n"
    r"^\s*NumStmt: \[([0-9]+)\]uint16\{\n(.*?)^\s*\},\n\}\s*\Z",
    re.MULTILINE | re.DOTALL,
)
# Only distinguish comments, literals and brace-only lines within compiler-defined spans.
_GO_TOKEN = re.compile(
    rb'(?P<comment>//[^\n]*|/\*.*?\*/)|`[^`]*`|"(?:\\.|[^"\\\n])*"|'
    rb"'(?:\\.|[^'\\\n])*'|[^ \t\r\n{};/`\"']+|/",
    re.DOTALL,
)


def has_gateway(root: Path, revision: str) -> bool:
    """A missing module is distinct from a failed Git lookup."""
    return bool(
        subprocess.check_output(
            ["git", "-C", str(root), "ls-tree", revision, "--", "gateway/go.mod"]
        )
    )


def _go(module: Path, *args: str) -> str:
    proc = subprocess.run(
        ["go", "-C", str(module), *args],
        env={**os.environ, "GOOS": "linux"},
        capture_output=True,
        text=True,
    )
    if proc.returncode:
        detail = proc.stderr.strip() or f"exit status {proc.returncode}"
        raise ValueError(f"go {args[0]} failed: {detail}")
    return proc.stdout


def _build_files(root: Path) -> dict[str, str]:
    """Use the same package pattern and build settings as go test in the gateway."""
    stream = _go(
        root / "gateway",
        "list",
        "-mod=readonly",
        "-json=Dir,ImportPath,GoFiles,CgoFiles",
        "./...",
    ).lstrip()
    decoder = json.JSONDecoder()
    names: dict[str, str] = {}
    while stream:
        package, end = decoder.raw_decode(stream)
        stream = stream[end:].lstrip()
        directory = Path(package["Dir"])
        for name in package.get("GoFiles", []) + package.get("CgoFiles", []):
            absolute = directory / name
            relative = absolute.relative_to(root / "gateway")
            path = (Path("gateway") / relative).as_posix()
            names[f"{package['ImportPath']}/{name}"] = path
            names[absolute.as_posix()] = path
    return names


def _parse_profile(
    profile: Path, names: dict[str, str]
) -> dict[str, dict[Span, tuple[int, int]]]:
    text = profile.read_text(encoding="utf-8")
    rows = text.splitlines()
    if not rows or rows[0] not in {"mode: set", "mode: count", "mode: atomic"}:
        raise ValueError(f"{profile}: invalid Go coverage mode header")
    if not text.endswith("\n"):
        raise ValueError(f"{profile}: truncated Go coverage profile")
    blocks: dict[str, dict[Span, tuple[int, int]]] = {}
    for line, raw in enumerate(rows[1:], 2):
        match = _PROFILE_ROW.fullmatch(raw)
        if not match:
            raise ValueError(f"{profile}:{line}: malformed Go coverage block")
        name = match[1]
        if name not in names:
            raise ValueError(
                f"{profile}:{line}: cannot map {name!r} to a Linux Go build file"
            )
        first, left, last, right, statements, count = map(int, match.groups()[1:])
        start, end = (first, left), (last, right)
        if (
            min(first, left, last, right) < 1
            or end < start
            or (rows[0] == "mode: set" and count > 1)
        ):
            raise ValueError(f"{profile}:{line}: invalid Go coverage block {raw!r}")
        file_blocks = blocks.setdefault(names[name], {})
        prior = file_blocks.get((start, end))
        if prior is not None:
            if prior[0] != statements:
                raise ValueError(
                    f"{profile}:{line}: conflicting statement counts for {raw!r}"
                )
            count = max(count, prior[1])
        file_blocks[start, end] = statements, count
    return blocks


def _expected_blocks(root: Path, path: str) -> dict[Span, int]:
    """Read cover's own block table to detect missing rows, including whole files."""
    output = _go(
        root / "gateway",
        "tool",
        "cover",
        "-mode=set",
        "-var=WingPatchCoverage",
        str(root / path),
    )
    _, _, tables = output.rpartition("\nvar WingPatchCoverage = struct {")
    match = _COVER_TABLES.search(tables)
    if not match:
        raise ValueError(f"{path}: cannot read go tool cover block table")
    positions = match[2].splitlines()
    statements = match[4].splitlines()
    if (
        len(positions) != len(statements)
        or len(positions) != int(match[1])
        or len(statements) != int(match[3])
    ):
        raise ValueError(f"{path}: inconsistent go tool cover block table")
    blocks: dict[Span, int] = {}
    for raw_position, raw_statements in zip(positions, statements, strict=True):
        first, last, columns = (
            int(value, 0) for value in raw_position.split(",", 3)[:3]
        )
        start = first, columns & 0xFFFF
        end = last, columns >> 16
        blocks[start, end] = int(raw_statements.split(",", 1)[0])
    return blocks


class _Source:
    def __init__(self, source: bytes) -> None:
        self.data = source
        self.line_starts = [0, *(m.end() for m in re.finditer(b"\n", source))]

    def offset(self, path: str, position: Position) -> int:
        line, column = position
        if 1 <= line <= len(self.line_starts) and column >= 1:
            start = self.line_starts[line - 1] + column - 1
            next_line = (
                self.line_starts[line]
                if line < len(self.line_starts)
                else len(self.data) + 1
            )
            if start < next_line:
                return start
        raise ValueError(
            f"{path}: coverage position {line}.{column} is outside the source"
        )

    def changed_counts(
        self, path: str, changed: Collection[int], blocks: dict[Span, tuple[int, int]]
    ) -> dict[int, int]:
        tokens = [
            match.span()
            for match in _GO_TOKEN.finditer(self.data)
            if match.lastgroup != "comment"
        ]
        starts = [start for start, _ in tokens]
        ends = [end for _, end in tokens]
        # The profile uses byte columns and excludes the end position.
        lines = sorted(changed)
        counts: dict[int, int] = {}
        for (start, end), (statements, count) in blocks.items():
            if not statements:
                continue
            first = bisect_left(lines, start[0])
            last = bisect_right(lines, end[0])
            if first == last:
                continue
            block_start = self.offset(path, start)
            block_end = self.offset(path, end)
            for line in lines[first:last]:
                left = max(block_start, self.line_starts[line - 1])
                right = min(
                    block_end,
                    self.line_starts[line]
                    if line < len(self.line_starts)
                    else len(self.data),
                )
                token = bisect_right(ends, left)
                if left < right and token < len(starts) and starts[token] < right:
                    counts[line] = min(count, counts.get(line, count))
        return counts


def changed_line_counts(
    root: Path,
    profile: Path,
    added: dict[str, set[int]],
) -> dict[str, dict[int, int]]:
    """Require every instrumented block touching code on a changed line to hit."""
    names = _build_files(root)
    measured = _parse_profile(profile, names)
    changed = added.keys() & names.values()
    counts: dict[str, dict[int, int]] = {}
    for path in sorted(measured.keys() | changed):
        source = _Source((root / path).read_bytes())
        blocks = measured.get(path, {})
        for start, end in blocks:
            source.offset(path, start)
            source.offset(path, end)
        if path not in changed:
            continue
        _check_blocks(root, profile, path, blocks)
        counts[path] = source.changed_counts(path, added[path], blocks)
    return counts


def _check_blocks(
    root: Path, profile: Path, path: str, blocks: dict[Span, tuple[int, int]]
) -> None:
    expected = _expected_blocks(root, path)
    actual = {span: statements for span, (statements, _) in blocks.items()}
    if expected != actual:
        for issue, spans in (
            ("missing", expected.keys() - actual.keys()),
            ("unexpected", actual.keys() - expected.keys()),
            (
                "changed statement count in",
                {
                    span
                    for span in expected.keys() & actual.keys()
                    if expected[span] != actual[span]
                },
            ),
        ):
            if spans:
                (first, left), (last, right) = min(spans)
                raise ValueError(
                    f"{profile}: {path}: {issue} coverage block {first}.{left},{last}.{right} "
                    f"({len(spans)} blocks)"
                )


def _profile_line_counts(
    root: Path, profile: Path, *, require_all_files: bool
) -> dict[str, dict[int, int]]:
    root = root.resolve()
    names = _build_files(root)
    measured = _parse_profile(profile, names)
    if not measured:
        raise ValueError(f"{profile}: empty Go coverage profile")
    paths = set(names.values()) if require_all_files else measured.keys()
    counts: dict[str, dict[int, int]] = {}
    for path in sorted(paths):
        source = _Source((root / path).read_bytes())
        blocks = measured.get(path, {})
        _check_blocks(root, profile, path, blocks)
        lines = source.changed_counts(
            path, range(1, len(source.line_starts) + 1), blocks
        )
        if lines:
            counts[path] = lines
    if not counts:
        raise ValueError(f"{profile}: Go coverage has no executable lines")
    return counts


def profile_line_counts(root: Path, profile: Path) -> dict[str, dict[int, int]]:
    """Return measured gateway files and 1-based line counts using the patch gate's rule.

    A line uses the minimum hit count of all statement-bearing blocks touching its code.
    Files outside the instrumented binary (e.g. unlinked packages) may be absent.
    """
    return _profile_line_counts(root, profile, require_all_files=False)


def unit_profile_line_counts(root: Path, profile: Path) -> dict[str, dict[int, int]]:
    """Validate a go test ./... profile, including entirely absent coverage files."""
    return _profile_line_counts(root, profile, require_all_files=True)
