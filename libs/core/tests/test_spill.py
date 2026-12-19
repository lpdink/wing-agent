"""溢写文件（``$WING_HOME/core/tmp/wing_truncated_*.txt``）的落盘契约（``wing.spill``）。

三个写入点（``agent/tool_executor``、``tools/builtin/bash``、
``wing_hooks/truncate_tool_result``）共用这一份契约；保留策略（留多久 / 怎么清）在
``wing.background.spill_retention``，见 ``tests/test_spill_retention.py``。

这里守的边界：

- **目录与名字只有这一处定义**：``spill_dir(wing_home) == <wing_home>/tmp``，前缀 + 随机段
  + 后缀；
- **落盘语义**：0600、内容往返、目录自动建、字节上限 ``SPILL_CAP_BYTES``；
- **写盘失败只降级不抛**：路径不给、``note()`` 改成「存不下来」，并留一条 warning；
- **一次性路径**：``truncate_with_spill`` 未超限原样返回，超限才落盘 + 只留头尾。
"""

from __future__ import annotations

import random
import stat
from pathlib import Path
from typing import IO, cast

from wing.common.logger import RETENTION_DAYS as LOG_RETENTION_DAYS
from wing.common.truncate import (
    MARKER_PREFIX,
    _ENVELOPE_CHARS,
    already_truncated,
)
from wing.spill import (
    SPILL_CAP_BYTES,
    SPILL_PREFIX,
    SPILL_SUBDIR,
    SPILL_SUFFIX,
    SpillWriter,
    spill_dir,
    truncate_with_spill,
)


def test_contract_constants_are_defined_once() -> None:
    """目录 / 命名 / 字节上限都只在这里定义（调用方不拼字面量）。"""
    assert SPILL_SUBDIR == "tmp"
    assert (SPILL_PREFIX, SPILL_SUFFIX) == ("wing_truncated_", ".txt")
    assert SPILL_CAP_BYTES == 64 * 1024 * 1024
    assert spill_dir(Path("/wing-home")) == Path("/wing-home/tmp")
    # 保留期与日志同一个数字（策略常量在 wing.background.spill_retention）。
    assert LOG_RETENTION_DAYS == 7


# ── 落盘契约：目录 / 命名 / 上限 / 失败降级各只有一处定义 ──────


def _write(tmp_path: Path, text: str, **kwargs: int) -> SpillWriter:
    """用契约自己的写入器落一份，返回写入器（断言读它的 ``path`` / ``note()``）。"""
    spill = SpillWriter(spill_dir(tmp_path), **kwargs)
    spill.write(text)
    spill.close()
    return spill


def test_already_truncated_matches_line_start_semantics() -> None:
    marker = f"{MARKER_PREFIX}10 chars, saved]"
    keep_chars = 20
    exact_budget = len(marker) + 2 * keep_chars + _ENVELOPE_CHARS * 2

    assert already_truncated(marker, keep_chars=keep_chars)
    assert already_truncated(marker + "\r\n", keep_chars=keep_chars)
    assert not already_truncated("prefix\r" + marker, keep_chars=keep_chars)
    assert already_truncated(
        "prefix\n" + marker + "\n" + "x" * (exact_budget - len(marker) - 8),
        keep_chars=keep_chars,
    )
    assert not already_truncated(
        marker + "\n" + "x" * (exact_budget - len(marker)), keep_chars=keep_chars
    )
    assert not already_truncated(
        "the text " + MARKER_PREFIX + "10 chars, saved]", keep_chars=keep_chars
    )


def _already_truncated_reference(result: str, keep_chars: int) -> bool:
    lines = [line for line in result.split("\n") if line.startswith(MARKER_PREFIX)]
    if not lines:
        return False
    budget = sum(len(line) + 2 * keep_chars + _ENVELOPE_CHARS for line in lines)
    return len(result) <= budget + _ENVELOPE_CHARS


def test_already_truncated_matches_reference_on_random_inputs() -> None:
    randomizer = random.Random(103)
    fragments = (
        "",
        "text",
        "\n",
        "\r",
        "\r\n",
        MARKER_PREFIX,
        "10 chars, saved]",
        "prefix",
    )
    keep_values = (0, 1, 20, 100, 200)

    for _ in range(4_000):
        result = "".join(
            randomizer.choice(fragments) for _ in range(randomizer.randrange(10))
        )
        keep_chars = randomizer.choice(keep_values)
        assert already_truncated(result, keep_chars=keep_chars) == (
            _already_truncated_reference(result, keep_chars)
        )


def test_spill_writer_stops_at_utf8_boundary_across_chunks(tmp_path: Path) -> None:
    spill = SpillWriter(spill_dir(tmp_path), cap_bytes=65_537)
    spill.write("a" * 65_536 + "z🙂tail")

    assert spill.path is not None
    assert spill._capped
    spill.write("")
    path = spill.path
    assert path is not None
    spill.close()
    assert path.read_bytes() == b"a" * 65_536 + b"z"


def test_spill_writer_distinguishes_exact_fill_from_following_input(
    tmp_path: Path,
) -> None:
    spill = SpillWriter(spill_dir(tmp_path), cap_bytes=3)
    spill.write("abc")
    spill.write("")

    assert spill.path is not None
    assert not spill._capped

    spill.write("d")
    assert spill._capped
    path = spill.path
    assert path is not None
    spill.close()
    assert path.read_bytes() == b"abc"


class _FailingSpillHandle:
    def __init__(self, handle, fail_on: int, *, fail_close: bool = False) -> None:
        self._handle = handle
        self._fail_on = fail_on
        self._writes = 0
        self._fail_close = fail_close

    def write(self, data: bytes) -> None:
        self._writes += 1
        if self._writes == self._fail_on:
            raise OSError("injected spill write failure")
        self._handle.write(data)

    def close(self) -> None:
        self._handle.close()
        if self._fail_close:
            raise OSError("injected spill close failure")


def test_spill_writer_removes_file_after_a_later_write_failure(
    tmp_path: Path, wing_warnings: list[str]
) -> None:
    spill = SpillWriter(spill_dir(tmp_path))
    assert spill._file is not None and spill.path is not None
    path = spill.path
    spill._file = cast(IO[bytes], _FailingSpillHandle(spill._file, 2))

    spill.write("a" * 65_537)

    assert spill.path is None
    assert not path.exists()
    assert any("to a spill file" in message for message in wing_warnings)


def test_spill_writer_removes_file_after_close_failure(
    tmp_path: Path, wing_warnings: list[str]
) -> None:
    spill = SpillWriter(spill_dir(tmp_path))
    assert spill._file is not None and spill.path is not None
    path = spill.path
    spill._file = cast(IO[bytes], _FailingSpillHandle(spill._file, 2, fail_close=True))
    spill.write("content")

    spill.close()

    assert spill.path is None
    assert not path.exists()
    assert any("to a spill file" in message for message in wing_warnings)


def test_spill_writer_round_trips_with_private_permissions(tmp_path: Path) -> None:
    """落盘：名字由前缀 / 后缀决定、内容逐字往返、权限 0600（只本人可读）。"""
    spill = _write(tmp_path, "hello 溢写")

    path = spill.path
    assert path is not None
    assert path.parent == spill_dir(tmp_path)
    assert path.name.startswith(SPILL_PREFIX) and path.name.endswith(SPILL_SUFFIX)
    assert path.read_text(encoding="utf-8") == "hello 溢写"
    assert stat.S_IMODE(path.stat().st_mode) == 0o600
    assert spill.note() == f"full result saved to: {path}. Use Read tool to view it."


def test_spill_writer_creates_the_missing_tmp_dir(tmp_path: Path) -> None:
    """目录不存在就建——三个写入点因此不必各自 ``mkdir``。"""
    spill = _write(tmp_path, "x")

    assert spill.path is not None
    assert spill.path.parent == spill_dir(tmp_path) and spill.path.is_file()


def test_spill_writer_degrades_when_the_tmp_dir_is_occupied(
    tmp_path: Path, wing_warnings: list[str]
) -> None:
    """落盘失败只降级不抛：路径不给、提示改成「存不下来」，并留一条 warning。"""
    occupied = spill_dir(tmp_path)
    occupied.parent.mkdir(parents=True, exist_ok=True)
    occupied.write_text("not a directory", encoding="utf-8")

    spill = _write(tmp_path, "x")

    assert spill.path is None
    assert spill.note() == "full result could not be saved to disk."
    assert any("to a spill file" in message for message in wing_warnings)
    assert occupied.is_file()


def test_spill_writer_caps_the_bytes_it_puts_on_disk(tmp_path: Path) -> None:
    """上限是硬限：越过就不再把字节写进文件，标记里说明已封顶。"""
    spill = _write(tmp_path, "x" * 500, cap_bytes=64)

    assert spill.path is not None and spill.path.stat().st_size == 64
    assert "capped at the 64 bytes spill cap" in spill.note()


def test_spill_writer_discard_removes_the_half_written_file(tmp_path: Path) -> None:
    """路径不会交给任何人时（被打断的那次调用）落盘文件一并删掉，不留孤儿。"""
    spill = _write(tmp_path, "x" * 10)
    assert spill.path is not None
    path = spill.path

    spill.discard()

    assert not path.exists()
    assert spill.note() == "full result could not be saved to disk."


def test_truncate_with_spill_leaves_short_results_untouched(tmp_path: Path) -> None:
    """未超限的结果原样返回：不落盘、不加标记。"""
    assert (
        truncate_with_spill("short", max_length=50, keep_chars=5, wing_home=tmp_path)
        == "short"
    )
    assert not spill_dir(tmp_path).exists()


def test_truncate_with_spill_writes_the_full_result_beside_the_marker(
    tmp_path: Path,
) -> None:
    """超限的结果：整份进溢写文件，返回头 + 标记 + 尾（标记里给出那个路径）。"""
    result = "HEAD" + "X" * 500 + "TAIL"

    truncated = truncate_with_spill(
        result, max_length=50, keep_chars=5, wing_home=tmp_path
    )

    assert truncated.startswith("HEAD") and truncated.endswith("TAIL")
    assert f"original length: {len(result)} chars" in truncated
    written = list(spill_dir(tmp_path).glob(f"{SPILL_PREFIX}*{SPILL_SUFFIX}"))
    assert len(written) == 1 and written[0].read_text(encoding="utf-8") == result
    assert str(written[0]) in truncated
