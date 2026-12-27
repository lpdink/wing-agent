"""Exercise Edit with real FIFO peers, including output backpressure."""

import asyncio
import errno
import os
import select
import sys
from collections.abc import AsyncGenerator
from contextlib import asynccontextmanager
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock

import pytest

from wing.schema import ToolError
from wing.tools.builtin import edit
from wing.tools.builtin.edit import edit_file

pytestmark = [pytest.mark.asyncio, pytest.mark.timeout(8)]


@asynccontextmanager
async def _edit(
    pipe: Path, replacement: str = "new"
) -> AsyncGenerator[tuple[asyncio.Task[str], Mock], None]:
    os.mkfifo(pipe)
    ctx = Mock(session_id="test")
    async with asyncio.timeout(4):
        task = asyncio.create_task(edit_file(str(pipe), "old", replacement, ctx))
        try:
            # Let Edit open the read end and reach its first suspension point.
            await asyncio.sleep(0)
            yield task, ctx
        finally:
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)


def _feed(pipe: Path, data: bytes) -> None:
    writer = os.open(pipe, os.O_WRONLY | os.O_NONBLOCK)
    try:
        assert os.write(writer, data) == len(data)
    finally:
        os.close(writer)


async def _wait_for_reader_close(pipe: Path) -> None:
    while True:
        try:
            writer = os.open(pipe, os.O_WRONLY | os.O_NONBLOCK)
        except OSError as exc:
            if exc.errno == errno.ENXIO:
                return
            raise
        os.close(writer)
        await asyncio.sleep(0.01)


@pytest.fixture(params=["native", "libc-high-fd"])
def fifo_reader(
    request: pytest.FixtureRequest, monkeypatch: pytest.MonkeyPatch
) -> None:
    if request.param == "native":
        return
    import fcntl
    import resource

    if sys.platform == "linux":
        # This checks fd_set sizing with Linux readiness, not Darwin FIFO semantics.
        monkeypatch.setattr(edit, "sys", SimpleNamespace(platform="darwin"))
        monkeypatch.setattr(edit, "_DARWIN_SELECT", "select")
    soft, _ = resource.getrlimit(resource.RLIMIT_NOFILE)
    minimum = 1024 if soft == resource.RLIM_INFINITY or soft > 1024 else soft // 2

    def open_high(path, mode, *, encoding, opener):
        reader = opener(path, os.O_RDONLY)
        try:
            high = fcntl.fcntl(reader, fcntl.F_DUPFD_CLOEXEC, minimum)
        finally:
            os.close(reader)
        return open(high, mode, encoding=encoding)

    monkeypatch.setattr(edit, "open", open_high, raising=False)


@pytest.mark.usefixtures("fifo_reader")
async def test_cancel_before_any_writer_connects(tmp_path: Path) -> None:
    pipe = tmp_path / "changes"
    async with _edit(pipe) as (task, ctx):
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        with pytest.raises(OSError) as exc:
            _feed(pipe, b"old")
        assert exc.value.errno == errno.ENXIO
        ctx.emit.assert_not_called()


@pytest.mark.usefixtures("fifo_reader")
async def test_empty_writer_is_eof(tmp_path: Path) -> None:
    pipe = tmp_path / "changes"
    async with _edit(pipe) as (task, ctx):
        _feed(pipe, b"")
        with pytest.raises(ToolError, match="file is empty"):
            await task
        ctx.emit.assert_not_called()


async def test_cancel_after_read_before_eof(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    pipe = tmp_path / "changes"
    consumed = asyncio.Event()
    read = os.read

    def observe_read(fd: int, size: int) -> bytes:
        chunk = read(fd, size)
        if chunk == b"partial":
            consumed.set()
        return chunk

    async with _edit(pipe) as (task, ctx):
        monkeypatch.setattr(os, "read", observe_read)
        _feed(pipe, b"partial")
        # EOF is already available. Edit must yield before draining the next chunk.
        await consumed.wait()
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        with pytest.raises(OSError) as exc:
            _feed(pipe, b"late")
        assert exc.value.errno == errno.ENXIO
        ctx.emit.assert_not_called()


async def test_cancel_waiting_for_consumer(tmp_path: Path) -> None:
    pipe = tmp_path / "changes"
    async with _edit(pipe) as (task, ctx):
        _feed(pipe, b"old")
        await _wait_for_reader_close(pipe)
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        reader = os.open(pipe, os.O_RDONLY | os.O_NONBLOCK)
        try:
            assert os.read(reader, 1) == b""
        finally:
            os.close(reader)
        ctx.emit.assert_not_called()


async def _first_byte(reader: int) -> bytes:
    while True:
        try:
            if first := os.read(reader, 1):
                return first
        except BlockingIOError:
            pass
        await asyncio.sleep(0.01)


async def test_consumer_closes_during_write(tmp_path: Path) -> None:
    pipe = tmp_path / "changes"
    async with _edit(pipe, "x" * (2 << 20)) as (task, ctx):
        _feed(pipe, b"old")
        await _wait_for_reader_close(pipe)
        reader = os.open(pipe, os.O_RDONLY | os.O_NONBLOCK)
        try:
            assert await _first_byte(reader) == b"x"
        finally:
            os.close(reader)
        with pytest.raises(ToolError, match="edit: write failed") as exc:
            await task
        assert isinstance(exc.value.__context__, BrokenPipeError)
        assert exc.value.__context__.errno == errno.EPIPE
        reader = os.open(pipe, os.O_RDONLY | os.O_NONBLOCK)
        try:
            assert os.read(reader, 1) == b""
        finally:
            os.close(reader)
        ctx.emit.assert_not_called()


@pytest.mark.parametrize("cancel", [True, False])
async def test_full_fifo_closes_writer(tmp_path: Path, cancel: bool) -> None:
    pipe = tmp_path / "changes"
    replacement = "x" * (2 << 20)
    async with _edit(pipe, replacement) as (task, ctx):
        _feed(pipe, b"old")
        await _wait_for_reader_close(pipe)
        reader = os.open(pipe, os.O_RDONLY | os.O_NONBLOCK)
        try:
            first = await _first_byte(reader)
            assert first == b"x"
            if cancel:
                task.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await task
                # Only the prefix already in the pipe can survive cancellation, then EOF.
                remaining = os.read(reader, len(replacement))
                assert 0 < len(remaining) < len(replacement) - 1
                assert os.read(reader, 1) == b""
                ctx.emit.assert_not_called()
            else:
                received = bytearray(first)
                while True:
                    try:
                        chunk = os.read(reader, 64 * 1024)
                    except BlockingIOError:
                        await asyncio.sleep(0)
                        continue
                    if not chunk:
                        break
                    received.extend(chunk)
                assert (await task).startswith("edit: ok")
                assert received == replacement.encode()
                ctx.emit.assert_called_once()
        finally:
            os.close(reader)


@pytest.mark.usefixtures("fifo_reader")
async def test_fifo_edit_in_place_with_late_consumer(tmp_path: Path) -> None:
    pipe = tmp_path / "changes"
    async with _edit(pipe, "新") as (task, ctx):
        original = pipe.stat()
        writer = os.open(pipe, os.O_WRONLY | os.O_NONBLOCK)
        try:
            # Split CRLF across reads. A second reader observes when the prefix drains.
            prefix = "一\r".encode()
            assert os.write(writer, prefix) == len(prefix)
            observer = os.open(pipe, os.O_RDONLY | os.O_NONBLOCK)
            try:
                while select.select([observer], [], [], 0)[0]:
                    await asyncio.sleep(0.01)
            finally:
                os.close(observer)
            assert os.write(writer, b"\nold\r") == 5
        finally:
            os.close(writer)
        await _wait_for_reader_close(pipe)
        reader = os.open(pipe, os.O_RDONLY | os.O_NONBLOCK)
        try:
            assert (await task).startswith("edit: ok @ line 2\n")
            assert os.read(reader, 100) == "一\n新\n".encode()
            assert os.read(reader, 1) == b""
        finally:
            os.close(reader)
        assert pipe.is_fifo() and os.path.samestat(original, pipe.stat())
        ctx.emit.assert_called_once()
        (event,) = ctx.emit.call_args.args
        assert (event.path, event.old_text, event.new_text) == (
            str(pipe),
            "一\nold",
            "一\n新",
        )


@pytest.mark.parametrize("remove", [True, False])
async def test_fifo_path_changes_while_waiting(tmp_path: Path, remove: bool) -> None:
    pipe = tmp_path / "changes"
    async with _edit(pipe) as (task, ctx):
        _feed(pipe, b"old")
        await _wait_for_reader_close(pipe)
        if remove:
            pipe.unlink()
        else:
            replacement = tmp_path / "replacement"
            replacement.write_bytes(b"unrelated")
            replacement.replace(pipe)
        with pytest.raises(ToolError, match="edit: write failed"):
            await task
        if remove:
            assert not pipe.exists()
        else:
            assert pipe.read_bytes() == b"unrelated"
        ctx.emit.assert_not_called()


async def test_retry_does_not_disconnect_replacement_reader(tmp_path: Path) -> None:
    pipe = tmp_path / "changes"
    async with _edit(pipe) as (task, ctx):
        _feed(pipe, b"old")
        await _wait_for_reader_close(pipe)
        replacement = tmp_path / "replacement"
        os.mkfifo(replacement)
        reader = os.open(replacement, os.O_RDONLY | os.O_NONBLOCK)
        try:
            replacement.replace(pipe)
            with pytest.raises(ToolError, match="edit: write failed"):
                await task
            # Even a writer that sends no bytes would signal EOF to this reader.
            assert not select.select([reader], [], [], 0)[0]
            _feed(pipe, b"second")
            assert os.read(reader, 100) == b"second"
        finally:
            os.close(reader)
        ctx.emit.assert_not_called()


async def test_fifo_replaced_between_stat_and_open(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    pipe = tmp_path / "changes"
    replacement = tmp_path / "replacement"
    replacement.write_bytes(b"unrelated")
    real_open = os.open

    def replace_before_open(path, flags, *args, **kwargs):
        if path == pipe and flags & os.O_WRONLY:
            replacement.replace(pipe)
        return real_open(path, flags, *args, **kwargs)

    async with _edit(pipe) as (task, ctx):
        _feed(pipe, b"old")
        monkeypatch.setattr(os, "open", replace_before_open)
        with pytest.raises(ToolError, match="FIFO replaced"):
            await task
        assert pipe.read_bytes() == b"unrelated"
        ctx.emit.assert_not_called()


async def test_darwin_select_reports_invalid_descriptor(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    if sys.platform == "linux":
        monkeypatch.setattr(edit, "_DARWIN_SELECT", "select")
    pipe = tmp_path / "changes"
    os.mkfifo(pipe)
    reader = os.open(pipe, os.O_RDONLY | os.O_NONBLOCK)
    os.close(reader)
    with pytest.raises(OSError) as exc:
        await edit._wait_darwin_fifo(reader)
    assert exc.value.errno == errno.EBADF
