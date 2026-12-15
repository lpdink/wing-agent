"""原子写的并发回归 + 失败清理。

背景：tmp 名曾只按 pid 唯一（`<name>.tmp.<pid>`）——同进程多线程并发写同一
路径时两个线程共用同一个 tmp，先到者 `os.replace` 改名后，后到者找不到源
文件抛 `FileNotFoundError`。修复后 tmp 名 = pid + 线程 id（见 `common/fs.py`
的 `_tmp_path`）。本文件用 Barrier 对齐的线程池把该竞态钉成回归测试。

失败语义：写在替换之前失败（磁盘满 / 权限等）时目标原样不动，且 tmp 被
丢弃——不在目标目录留下 `.tmp.<pid>.<tid>` 垃圾（与 Edit 的失败清理一致）。"""

from __future__ import annotations

import errno
import hashlib
import os
import stat
import threading
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pytest

from wing.common.fs import (
    OutOfSpaceError,
    atomic_write_bytes,
    atomic_write_text,
    out_of_space_error,
)
from wing.store import FileSessionStore


def _race(workers: int, fn: Callable[[], None]) -> list[Exception]:
    """Barrier 对齐后并发执行 fn，收集全部异常。"""
    barrier = threading.Barrier(workers)

    def run() -> None:
        barrier.wait()
        fn()

    errors: list[Exception] = []
    with ThreadPoolExecutor(max_workers=workers) as pool:
        futures = [pool.submit(run) for _ in range(workers)]
        for future in futures:
            try:
                future.result()
            except Exception as e:  # noqa: BLE001 - 收集所有失败供断言
                errors.append(e)
    return errors


class TestConcurrentAtomicWrite:
    def test_atomic_write_bytes_same_path(self, tmp_path: Path):
        target = tmp_path / "blob.bin"
        errors = _race(8, lambda: atomic_write_bytes(target, b"payload"))
        assert errors == []
        assert target.read_bytes() == b"payload"
        assert sorted(p.name for p in tmp_path.iterdir()) == ["blob.bin"]

    def test_atomic_write_text_same_path(self, tmp_path: Path):
        target = tmp_path / "metadata.json"
        errors = _race(8, lambda: atomic_write_text(target, "{}"))
        assert errors == []
        assert target.read_text(encoding="utf-8") == "{}"
        assert sorted(p.name for p in tmp_path.iterdir()) == ["metadata.json"]

    def test_store_write_media_same_id(self, tmp_path: Path):
        """真实调用路径：并发对同一文件写同一 media id（内容寻址 → 同内容）。"""
        store = FileSessionStore(tmp_path / "sessions")
        sid = "20250101-000000-aaaaaaaa"
        data = b"img-bytes"
        mid = hashlib.sha256(data).hexdigest()
        errors = _race(8, lambda: store.write_media(sid, mid, data))
        assert errors == []
        assert store.read_media(sid, mid) == data
        media_dir = tmp_path / "sessions" / sid / "media"
        assert sorted(p.name for p in media_dir.iterdir()) == [mid]


class TestFailureCleanup:
    """替换之前失败：目标不动、tmp 不残留。"""

    def test_text_replace_failure(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        target = tmp_path / "metadata.json"
        target.write_text("original", encoding="utf-8")

        def boom(src, dst):
            raise OSError(errno.ENOSPC, "No space left on device")

        monkeypatch.setattr(os, "replace", boom)

        with pytest.raises(OSError, match="No space left on device"):
            atomic_write_text(target, "half-written")

        assert target.read_text(encoding="utf-8") == "original"
        assert sorted(p.name for p in tmp_path.iterdir()) == ["metadata.json"]

    def test_bytes_fsync_failure(self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
        target = tmp_path / "blob.bin"
        target.write_bytes(b"original")

        def boom(_fd):
            raise OSError(errno.ENOSPC, "No space left on device")

        monkeypatch.setattr(os, "fsync", boom)

        with pytest.raises(OSError, match="No space left on device"):
            atomic_write_bytes(target, b"half-written")

        assert target.read_bytes() == b"original"
        assert sorted(p.name for p in tmp_path.iterdir()) == ["blob.bin"]


class TestOutOfSpace:
    """写不进去（ENOSPC / EDQUOT）翻成 OutOfSpaceError；别的 OSError 不翻。

    这一处翻译覆盖所有原子写的调用方（metadata / config / media / runtime…）：
    网关边界据此回 507 `error="disk_full"`，客户端读得出「重试不会好」。
    """

    @pytest.mark.parametrize("code", [errno.ENOSPC, errno.EDQUOT])
    def test_out_of_space_is_translated(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, code: int
    ):
        target = tmp_path / "metadata.json"
        target.write_text("original", encoding="utf-8")

        def boom(src, dst):
            raise OSError(code, os.strerror(code))

        monkeypatch.setattr(os, "replace", boom)

        with pytest.raises(OutOfSpaceError) as caught:
            atomic_write_text(target, "half-written")

        exc = caught.value
        assert exc.errno == code
        assert exc.strerror == os.strerror(code)
        # filename 是**目标**路径：tmp 紧接着被 _discard_tmp 删掉，报 tmp 名
        # 等于让用户去看一个已经不存在的文件（事故日志里就是 tmp.<pid>.<tid>）。
        assert exc.filename == str(target)
        assert ".tmp." not in str(exc.filename)
        # 失败路径的其它语义逐字不变：目标原样不动、tmp 不残留。
        assert target.read_text(encoding="utf-8") == "original"
        assert sorted(p.name for p in tmp_path.iterdir()) == ["metadata.json"]

    def test_bytes_fsync_out_of_space_is_translated(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """写在 fsync 处失败（不只 replace）：同一个翻译、同一份清理。"""
        target = tmp_path / "blob.bin"
        target.write_bytes(b"original")

        def boom(_fd):
            raise OSError(errno.ENOSPC, "No space left on device")

        monkeypatch.setattr(os, "fsync", boom)

        with pytest.raises(OutOfSpaceError) as caught:
            atomic_write_bytes(target, b"half-written")

        assert caught.value.filename == str(target)
        assert target.read_bytes() == b"original"
        assert sorted(p.name for p in tmp_path.iterdir()) == ["blob.bin"]

    def test_missing_parent_directory_out_of_space_is_translated(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """建目录本身也会写满（新会话第一次落盘先建 `<root>/<sid>/`）。

        这条路径不在原来的 try 里（逃出去就是纯文本 500），所以单独钉一次。
        """
        target = tmp_path / "sessions" / "sid-1" / "metadata.json"

        def boom(self, *_args, **_kwargs):
            raise OSError(errno.ENOSPC, os.strerror(errno.ENOSPC), str(self))

        monkeypatch.setattr(Path, "mkdir", boom)

        with pytest.raises(OutOfSpaceError) as caught:
            atomic_write_text(target, "x")

        # 目标路径（不是 tmp 名：tmp 还没建出来）
        assert caught.value.filename == str(target)
        assert caught.value.errno == errno.ENOSPC
        assert not target.parent.exists()

    def test_missing_parent_directory_other_oserror_is_not_translated(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """建目录失败的别的 errno（只读挂载 / 权限）不冒充磁盘满。"""
        target = tmp_path / "sessions" / "sid-1" / "metadata.json"

        def boom(self, *_args, **_kwargs):
            raise OSError(errno.EACCES, os.strerror(errno.EACCES), str(self))

        monkeypatch.setattr(Path, "mkdir", boom)

        with pytest.raises(OSError) as caught:
            atomic_write_text(target, "x")

        assert not isinstance(caught.value, OutOfSpaceError)
        assert caught.value.errno == errno.EACCES

    @pytest.mark.parametrize(
        "raw", [OSError(errno.ENOSPC), OSError(errno.ENOSPC, None)], ids=str
    )
    def test_missing_errno_and_strerror_are_filled(self, tmp_path: Path, raw: OSError):
        """`OSError(28)` 的 errno / strerror 都是 None（`OSError(28, None)` 只缺后者）——
        原样进 detail 会变成 "[Errno None]" 或 "None 写不进去"。"""
        exc = out_of_space_error(raw, tmp_path / "x.json")

        assert exc.errno == errno.ENOSPC
        assert exc.strerror == os.strerror(errno.ENOSPC)
        assert exc.filename == str(tmp_path / "x.json")

    def test_other_oserror_is_not_translated(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """别的问题不冒充磁盘满（EACCES 也不是 507），tmp 照样丢弃。"""
        target = tmp_path / "config.yaml"
        target.write_text("original", encoding="utf-8")

        def boom(src, dst):
            raise OSError(errno.EACCES, os.strerror(errno.EACCES), str(dst))

        monkeypatch.setattr(os, "replace", boom)

        with pytest.raises(OSError) as caught:
            atomic_write_text(target, "half-written")

        assert not isinstance(caught.value, OutOfSpaceError)
        assert caught.value.errno == errno.EACCES
        assert target.read_text(encoding="utf-8") == "original"
        assert sorted(p.name for p in tmp_path.iterdir()) == ["config.yaml"]


class TestModePreservation:
    """覆盖既有文件保留其权限位；新建沿用 umask（与就地写一致）。"""

    def test_text_overwrite_preserves_mode(self, tmp_path: Path):
        target = tmp_path / "metadata.json"
        target.write_text("{}", encoding="utf-8")
        target.chmod(0o600)

        atomic_write_text(target, "{}")

        assert stat.S_IMODE(target.stat().st_mode) == 0o600

    def test_bytes_overwrite_preserves_mode(self, tmp_path: Path):
        target = tmp_path / "blob.bin"
        target.write_bytes(b"x")
        target.chmod(0o640)

        atomic_write_bytes(target, b"y")

        assert stat.S_IMODE(target.stat().st_mode) == 0o640

    def test_new_file_mode_matches_in_place_open(self, tmp_path: Path):
        """新建文件（无既有目标）：落地权限 = open(path, "w") 的 umask 默认。"""
        control = tmp_path / "control.txt"
        with open(control, "w", encoding="utf-8"):
            pass

        target = tmp_path / "new.txt"
        atomic_write_text(target, "x")

        assert stat.S_IMODE(target.stat().st_mode) == stat.S_IMODE(
            control.stat().st_mode
        )
