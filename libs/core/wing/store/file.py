"""
wing/store/file.py — 文件后端。

磁盘布局（事件系统变更后，newest.json 快照已移除——重放职责由
history.jsonl 的混合日志承担，遗留快照文件不读不写不删）：

    <root>/<session_id>/
    ├── metadata.json        SessionMetadata（exclude_none）
    ├── history.jsonl        append-only 混合记录（Message + 事件，每行一条 dict + ts）
    ├── media/<sha256>       session 私有媒体对象（内容寻址；会话自包含的唯一落点）
    ├── files/<name>         session 私有用户文件（按名寻址；同名异字节带 -N 后缀）
    ├── <aux-key>.json       aux kv（如 pending_compact.json）
    └── subagents/           遗留：旧子 agent 历史（写入方已删除；不再写入，现有数据不读不删）

    <root>/.archive/         归档区（点前缀 = 存储保留命名空间，不可寻址成会话）
    ├── index.json           归档索引（条目 = 归档时刻的事实快照；列表的唯一读取口）
    └── <session_id>/        被归档的会话目录（结构同 live 区）

归档区的冷存储压缩（后台 job 渐进做，`compress_archived`）：归档目录里的
`history.jsonl` 被压成 `history.jsonl.gz`，读路径透明认两种形态（**plain 优先**），
unarchive 时解压回原样（解压后字节与压缩前逐字节一致）。中间态一律叫
`history.jsonl.tmp`——绝不叫 `history.jsonl`（否则"plain 优先"会读到半份）。

"""

from __future__ import annotations

import gzip
import hashlib
import json
import os
import shutil
import stat
import threading
import zlib
from collections import OrderedDict
from collections.abc import Collection, Iterable, Set
from contextlib import contextmanager
from datetime import datetime
from pathlib import Path
from time import perf_counter
from typing import Any, BinaryIO, Generator, Iterator
from uuid import uuid4

from wing.common.fs import atomic_write_bytes, atomic_write_json
from wing.common.logger import log
from wing.common.prompt_fragments import (
    SystemPromptFragment,
    validate_fragment_budget,
)
from wing.common.utils import is_valid_session_id, validate_session_id
from wing.store.base import (
    ARCHIVE_COMPRESS_LIMIT,
    HistoryWriteUncertain,
    MessageLog,
    SessionDirMissing,
    SessionStore,
    UNREADABLE_HISTORY_ERRORS,
)
from wing.store.history import HistoryReader, history_file_key, parse_history_line
from wing.store.models import (
    ArchivedSession,
    FileRef,
    SessionMetadata,
    SessionSummary,
)
from wing.store.names import (
    disambiguated_file_name,
    validate_file_name,
    validate_media_content,
    validate_media_id,
)
from wing.store.records import first_user_title
from wing.telemetry.errors import record_error
from wing.telemetry.registry import registry

_store_append = registry.histogram(
    "wing_store_append_seconds", "Time to serialize and write a history append batch"
)
_store_written_bytes = registry.counter(
    "wing_store_written_bytes_total", "UTF-8 bytes committed to history logs"
)

#: 归档区压缩的两道门槛：小于这个大小的 history 压了不省（本机 1,397 个文件里
#: 只有 83 个 <8 KB / 0.3 MB），直接跳过；每轮压缩的**原始字节**预算（先到先停，
#: 与 `ARCHIVE_COMPRESS_LIMIT` 的文件数预算并集）只做粗粒度兜底。
_COMPRESS_MIN_BYTES = 8 * 1024
_COMPRESS_BYTE_BUDGET = 256 * 1024 * 1024
#: gzip 级别：与提案实测同档。L9 只多 0.6% 比例、慢 45%。
_COMPRESS_LEVEL = 6
_COPY_CHUNK_BYTES = 1 << 20

#: 「读不动 ``.gz``」的异常集：截断 ``EOFError``、头 / CRC 不对 ``BadGzipFile``、正文坏 ``zlib.error``——即
#: ``UNREADABLE_HISTORY_ERRORS`` **排除 I/O 失败**后那类。写侧 ``OSError``（ENOSPC / 权限）不是「档案坏了」，
#: 该原样抛给调用方，不该记成 ``archive_corrupt``。
_CORRUPT_HISTORY_ERRORS = (gzip.BadGzipFile, EOFError, zlib.error)


class ArchiveCorrupt(OSError):
    """归档区的 ``history.jsonl.gz`` 解压校验失败（解压不成就不动目录）。

    OSError 子类：调用方（``SessionManager.unarchive_session``）把 store 的
    OSError 折成「恢复失败」的结构化响应，不半恢复、也不 500。错误文案带
    归档目录的绝对路径与两条可行动出路：坏文件修不了就删掉它（会话可恢复、
    只是没有历史），有备份就从备份还原——其余部分原样留在归档区。
    """


def _history_file(session_dir: Path) -> Path | None:
    """会话目录里的 history（**只认两个精确名字**）：plain 优先，其次 ``.gz``。

    ``history.jsonl.tmp``（压缩 / 解压的中间态）不算——它随时可能被半途删掉，
    认它等于把一个内部临时文件当成会话内容。plain 优先是崩溃安全的那条规则：
    plain 还在 = 压缩尚未收尾，plain 是唯一事实源。
    """
    plain = session_dir / FileMessageLog._HISTORY
    if plain.exists():
        return plain
    gz = session_dir / FileMessageLog._HISTORY_GZ
    return gz if gz.exists() else None


def _iter_records(lines: Iterable[bytes]) -> Iterator[dict[str, Any]]:
    """把 JSONL 字节行流式解析成 dict 记录（坏行 / 非 dict 行跳过）。"""
    for line in lines:
        record, _ = parse_history_line(line)
        if record is not None:
            yield record


def _open_regular_history(path: Path) -> BinaryIO:
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            raise OSError("history is not a regular file")
        return os.fdopen(fd, "rb")
    except BaseException:
        os.close(fd)
        raise


def _iter_prefix(f: BinaryIO, remaining: int) -> Iterator[bytes]:
    """只读 ``f`` 的前 ``remaining`` 字节（按行产出；EOF 即停）。"""
    while remaining:
        line = f.readline(remaining)
        if not line:
            return
        remaining -= len(line)
        yield line


def _unpack_tmp(session_dir: Path) -> Path:
    """恢复方向的中间文件：``history.jsonl.tmp.<pid>.<tid>``。

    与压缩方向那个固定名 ``history.jsonl.tmp`` **刻意不同**：压缩在锁外写
    tmp，可能与 unarchive（锁内）同时操作同一个会话目录，同名会把彼此的
    中间文件截断。``pid + tid`` 的写法与 ``wing.common.fs`` 的 tmp 同一约定。
    """
    return session_dir / (
        f"{FileMessageLog._HISTORY_TMP}.{os.getpid()}.{threading.get_ident()}"
    )


def _decompressed_equals(gz: Path, plain: Path) -> bool:
    """``gz`` 解压后是否与 ``plain`` **逐字节相同**（崩溃残留自愈的判据）。

    两个流各自跑一遍 sha256（不把任何一份读进内存）；坏流照常抛
    ``UNREADABLE_HISTORY_ERRORS``。
    """
    digests = []
    with gzip.open(gz, "rb") as src, plain.open("rb") as dst:
        for source, hasher in ((src, hashlib.sha256()), (dst, hashlib.sha256())):
            while chunk := source.read(_COPY_CHUNK_BYTES):
                hasher.update(chunk)
            digests.append(hasher.digest())
    return digests[0] == digests[1]


def _write_gzip(target: Path, source: Path) -> None:
    """把 ``source`` 的字节 gzip 到 ``target`` 并 fsync（流式，不物化整份）。

    头里的 mtime 写 0、不写源文件名：同样的输入产出同样的字节（可复现）。
    """
    with open(source, "rb") as src, open(target, "wb") as dst:
        with gzip.GzipFile(
            filename="", mode="wb", fileobj=dst, compresslevel=_COMPRESS_LEVEL, mtime=0
        ) as gz:
            shutil.copyfileobj(src, gz, _COPY_CHUNK_BYTES)
        dst.flush()
        os.fsync(dst.fileno())


def _decompressed_size(path: Path) -> int:
    """完整解压 ``path`` 并返回解压后的字节数（**读到 EOF 才算校验**）。

    gzip 在流尾核对 CRC32 与长度（ISIZE）：坏流会抛
    ``UNREADABLE_HISTORY_ERRORS`` 里的某一个（截断 / 正文坏 / CRC 不符）。
    """
    total = 0
    with gzip.open(path, "rb") as f:
        while chunk := f.read(_COPY_CHUNK_BYTES):
            total += len(chunk)
    return total


def _fsync_dir(path: Path) -> None:
    """把目录项变更（rename / unlink）落盘；打不开目录（Windows）时不强求。"""
    try:
        fd = os.open(path, os.O_RDONLY)
    except OSError:
        return
    try:
        os.fsync(fd)
    except OSError:
        pass
    finally:
        os.close(fd)


def _discard(path: Path) -> None:
    """删除中间文件（尽力而为；不存在 / 删不掉都不影响事实源）。"""
    try:
        path.unlink()
    except OSError:
        pass


def _is_same_entry(candidate: Path, target: Path) -> bool:
    """两个路径是否指向同一个文件系统条目（同 inode）；任一侧不可达即 False。

    仅用于探测文件系统别名（大小写 / Unicode 归一化不敏感）：请求路径解析成功
    但目录项名字对不上时，逐个目录项与它比对。文件与目录都适用（``samefile``
    按 stat 判定）——目录别名（``_on_disk_name``）与文件名别名
    （``_on_disk_file_name``）共用同一判据。
    """
    try:
        return os.path.samefile(candidate, target)
    except OSError:
        return False


class _HistoryTails:
    """In-process append boundaries shared by the writer and cold readers."""

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.offsets: dict[Path, int] = {}
        # Only this store's successful appends can extend an observed file version.
        self.versions: OrderedDict[Path, tuple[str, str]] = OrderedDict()

    def observe(self, path: Path, key: str) -> str:
        known = self.versions.get(path)
        lineage = known[1] if known is not None and known[0] == key else uuid4().hex
        self.versions[path] = (key, lineage)
        self.versions.move_to_end(path)
        if len(self.versions) > 4096:
            self.versions.popitem(last=False)
        return lineage

    def append_lineage(self, path: Path, file: BinaryIO) -> str | None:
        known = self.versions.get(path)
        if known is not None:
            try:
                if known[0] == history_file_key(os.fstat(file.fileno())):
                    return known[1]
            except OSError:
                pass
            self.versions.pop(path, None)
        return None

    def appended(self, path: Path, file: BinaryIO, lineage: str | None) -> None:
        if lineage is not None:
            try:
                self.versions[path] = (
                    history_file_key(os.fstat(file.fileno())),
                    lineage,
                )
            except OSError:
                self.versions.pop(path, None)


class FileMessageLog(MessageLog):
    """文件消息日志，以追加和 fsync 持久化 history.jsonl。

    追加遇到 OSError 会尝试回截。回截失败时，同一存储实例的读端只暴露已确认的
    前缀，续写前先重试回截并同步。进程重启后此上界丢失，完整的尾部记录可能进入
    冷读，截断的尾行可能与下一次追加粘连。
    """

    _HISTORY = "history.jsonl"
    _HISTORY_GZ = "history.jsonl.gz"
    _HISTORY_TMP = "history.jsonl.tmp"

    def __init__(self, path: Path | str, tails: _HistoryTails | None = None) -> None:
        self._path = Path(path)
        self._sealed = False
        self._tails = tails if tails is not None else _HistoryTails()

    @property
    def path(self) -> Path:
        """日志目录（文件后端特有，不属于 MessageLog 接口）。"""
        return self._path

    def seal(self) -> None:
        """封住写口（见基类契约）：此后 append / write_aux / delete_aux 都是 no-op。"""
        self._sealed = True

    def _aux_path(self, key: str) -> Path:
        return self._path / f"{key}.json"

    # ── 记录 ──────────────────────────────────

    def iter_all(self) -> Iterator[dict[str, Any]]:
        """流式读取 history.jsonl（逐行解析，不物化整份文件）。

        形态二选一（**只认 ``history.jsonl`` 与 ``history.jsonl.gz`` 两个精确
        名字**）：**plain 在 → 读 plain**（归档区里 plain 还在 = 压缩尚未收尾，
        plain 是唯一事实源）；plain 不在、``.gz`` 在 → 流式读 ``.gz``。归档会话
        是冻结的、没有写者，``.gz`` 分支因此不参与 ``_HistoryTails`` 的偏移恢复
        契约（那条契约只服务 live 区的追加回卷）。

        只产出 dict 记录：无法解析的行、以及能解析但不是 dict 的行
        （``123`` / ``"abc"``）一律跳过——契约是"记录是 dict"，放行会让
        消费方（fork 切片 / 标题回退）在 ``record.get`` 上炸掉。
        """
        snapshot = self._open_plain()
        if snapshot is None:
            yield from self._iter_compressed()
            return
        f, upper, _, _ = snapshot
        with f:
            yield from _iter_records(_iter_prefix(f, upper))

    def _open_plain(
        self, *, incremental: bool = False, archived: bool = False
    ) -> tuple[BinaryIO, int, str, str | None] | None:
        hist = self._path / self._HISTORY
        with self._tails.lock:
            offset = self._tails.offsets.get(self._path)
            try:
                f = _open_regular_history(hist) if incremental else open(hist, "rb")
            except FileNotFoundError as exc:
                if offset is not None:
                    record_error("store", "write_uncertain")
                    raise HistoryWriteUncertain(
                        "history is missing during recovery"
                    ) from exc
                return None
            try:
                info = os.fstat(f.fileno())
                size = info.st_size
                if offset is not None and size < offset:
                    record_error("store", "write_uncertain")
                    raise HistoryWriteUncertain(
                        "history ends before its recovery offset"
                    )
                key = history_file_key(info) if incremental else ""
                lineage = (
                    self._tails.observe(self._path, key)
                    if incremental and not archived and offset is None
                    else None
                )
                return f, size if offset is None else offset, key, lineage
            except BaseException:
                f.close()
                raise

    def _open_history_reader(self, *, archived: bool) -> HistoryReader | None:
        """Open a confirmed plain snapshot or a forward-only compressed reader."""
        snapshot = self._open_plain(incremental=True, archived=archived)
        if snapshot is not None:
            f, upper, key, lineage = snapshot
            return HistoryReader(f, key, upper=upper, frozen=archived, lineage=lineage)
        try:
            f = _open_regular_history(self._path / self._HISTORY_GZ)
        except FileNotFoundError:
            return None
        try:
            info = os.fstat(f.fileno())
            if not info.st_size:
                raise gzip.BadGzipFile("empty compressed history")
            return HistoryReader(f, history_file_key(info), upper=None, frozen=True)
        except BaseException:
            f.close()
            raise

    def _iter_compressed(self) -> Iterator[dict[str, Any]]:
        """（内部）流式读压缩形态的 history；``.gz`` 也不在 → 空迭代。

        损坏由 gzip 自己抛（截断 ``EOFError`` / 头或 CRC 不对 ``BadGzipFile`` /
        deflate 正文坏 ``zlib.error``）——**不吞成"空历史"**：那会让一条坏
        ``.gz`` 静默变成无标题 / 无记录。降级与记账由调用方
        （``UNREADABLE_HISTORY_ERRORS`` 的捕获点）决定。
        """
        try:
            f = gzip.open(self._path / self._HISTORY_GZ, "rb")
        except FileNotFoundError:
            return
        with f:
            yield from _iter_records(f)

    def append(self, records: list[dict[str, Any]]) -> None:
        """追加记录：整批先序列化 + UTF-8 编码，再拼成一个 payload 一次写。

        （封盘后的追加被丢弃并留一行 WARNING——见 `seal`。）

        两件事都要保：

        - **不留半批**：序列化 / 编码失败（不可序列化的值、孤立代理字符）
          必须发生在任何写入之前——否则失败的批量追加会在盘上留下半个
          前缀，而 fork 的批量前缀追加失败会留下"有历史没 metadata"的
          幽灵会话（该目录此后会被 list 到）；
        - **整批落盘或整批不落**：一批记录拼成一个 payload、只发一次 ``write``
          ——进程死亡只发生在系统调用边界上。压缩换入的摘要节点是新根，
          批次被切开就断链（叶从盘上推导，半截保留区静默消失）。
          代价是这一批的 bytes 在内存里多一份**瞬时**拷贝（`join` 一次分配；
          fork/compact 的前缀动辄 MiB 级，上限是整份历史）。
          前提是内核不短写：本地文件系统上超过缓冲的 payload 由 ``write``
          一次提交；NFS / FUSE 那种短写会让 ``BufferedWriter`` 循环再发一次，
          窗口原样回来（无异常、无信号）。ENOSPC 仍由下面的 ``except OSError``
          走 ``_restore_tail`` 回滚，语义不变。
        """
        if self._sealed:
            record_error("store", "sealed_drop")
            log.warning(f"Message log sealed ('{self._path.name}'), dropping append")
            return
        if not records:
            return
        started = perf_counter()
        blobs = [json.dumps(r, ensure_ascii=False).encode("utf-8") for r in records]
        self._path.mkdir(parents=True, exist_ok=True)
        with open(self._path / self._HISTORY, "a+b") as f:
            with self._tails.lock:
                previous = self._tails.offsets.get(self._path)
                start = f.tell() if previous is None else previous
                # A restored archive can end at a confirmed record without a newline.
                needs_separator = (
                    start > 0 and os.pread(f.fileno(), 1, start - 1) != b"\n"
                )
                self._tails.offsets[self._path] = start
                lineage = self._tails.append_lineage(self._path, f)
            if previous is not None:
                try:
                    self._restore_tail(f, previous)
                except OSError as exc:
                    record_error("store", "write_uncertain")
                    raise HistoryWriteUncertain(
                        "history requires tail recovery"
                    ) from exc
            try:
                # Empty endpoints include the separators in the same write and rollback.
                if needs_separator:
                    blobs.insert(0, b"")
                blobs.append(b"")
                payload = b"\n".join(blobs)
                f.write(payload)
                f.flush()
                os.fsync(f.fileno())
            except OSError:
                try:
                    self._restore_tail(f, start)
                except OSError as rollback_error:
                    record_error("store", "write_uncertain")
                    raise HistoryWriteUncertain(
                        f"history append could not be rolled back at offset {start} "
                        "(write outcome unknown)"
                    ) from rollback_error
                with self._tails.lock:
                    self._tails.offsets.pop(self._path)
                raise
            with self._tails.lock:
                self._tails.appended(self._path, f, lineage)
                self._tails.offsets.pop(self._path)
        _store_append.observe(perf_counter() - started)
        _store_written_bytes.inc(len(payload))

    def requires_recovery(self) -> bool:
        """Return whether this store currently holds an in-process tail boundary."""
        with self._tails.lock:
            return self._path in self._tails.offsets

    @staticmethod
    def _restore_tail(f: BinaryIO, offset: int) -> None:
        f.flush()
        if os.fstat(f.fileno()).st_size < offset:
            raise OSError("history ends before its recovery offset")
        os.ftruncate(f.fileno(), offset)
        os.fsync(f.fileno())

    # ── aux kv ────────────────────────────────

    def read_aux(self, key: str) -> dict[str, Any] | None:
        path = self._aux_path(key)
        if not path.exists():
            return None
        try:
            return json.loads(path.read_text(encoding="utf-8"))
        except Exception as e:
            # 损坏的 aux 数据丢弃（删除后按"无值"处理）
            record_error("store", "aux_corrupt")
            log.warning(f"Corrupted aux '{key}' at {path}, deleting: {e}")
            self.delete_aux(key)
            return None

    def write_aux(self, key: str, data: dict[str, Any]) -> bool:
        if self._sealed:
            record_error("store", "sealed_drop")
            log.warning(f"Message log sealed ('{self._path.name}'), dropping write_aux")
            return False
        atomic_write_json(self._aux_path(key), data)
        return True

    def delete_aux(self, key: str) -> bool:
        if self._sealed:
            return False
        try:
            self._aux_path(key).unlink(missing_ok=True)
        except OSError:
            return False
        return True


class FileSessionStore(SessionStore):
    """文件后端：session 目录布局的唯一管理者。"""

    name = "file"
    archivable = True

    _METADATA = "metadata.json"
    _MEDIA_DIR = "media"
    _FILES_DIR = "files"
    _ARCHIVE_DIR = ".archive"
    _ARCHIVE_INDEX = "index.json"
    #: metadata 缓存条目数的硬上界（**在插入点**强制：只放不裁的读者——`read_summary`
    #: / `load_metadata` / `load_archived_metadata`——也受它约束；`list_summaries` 的
    #: 裁剪只按本轮扫到的目录清 live 命名空间，见 `_trim_metadata_cache`）。
    _METADATA_CACHE_MAX = 4096

    def __init__(self, root: Path | str) -> None:
        self._root = Path(root)
        self._history_tails = _HistoryTails()
        # 批量索引窗口（`index_batch`）：非 None 时索引操作按序攒在这里（``(kind, id, entry)``，kind ∈
        # {"upsert", "remove"}），窗口结束按序重放。**必须有序**：同一个 id 在窗口内可能 archive → unarchive → archive，
        # 集合式合并会丢掉「最后一次操作」或留下重复条目。
        self._deferred_index: list[tuple[str, str, ArchivedSession | None]] | None = (
            None
        )
        # 两把锁，锁序 `_file_lock` → `_archive_lock`。前者 = 会话目录写者互斥：
        # worker 的 write_file vs loop 的 archive/unarchive（#338 的 live+`.archive` 双存在），仅同进程同实例。
        # 后者 = 归档区 history 形态互斥（压缩 install / `_heal_dual_form` / 解压+rename）；压缩 tmp 写与校验在锁外。
        self._file_lock = threading.Lock()
        self._archive_lock = threading.Lock()
        # metadata 解析缓存（见 _load_metadata_at）：`会话目录 → (mtime_ns, size, ino, dict)`。专用锁只护 dict 操作
        # （锁内不做 I/O、不与 _file_lock 嵌套）——list_summaries 跑进 asyncio.to_thread 的 worker，
        # 而 save_metadata 的失效仍在事件循环线程。
        self._metadata_lock = threading.Lock()
        self._metadata_cache: dict[Path, tuple[int, int, int, dict[str, Any]]] = {}
        self._uncreated_claims: set[str] = set()

    @property
    def root(self) -> Path:
        """存储根目录（文件后端特有，不属于 SessionStore 接口）。"""
        return self._root

    def _session_dir(self, session_id: str) -> Path:
        """会话目录。**所有文件路径拼接的唯一入口**。

        拼接前先过 session id 闸门（``validate_session_id``）：id 是路径
        组件，不合规的值（``../`` / 绝对路径 / 控制字符 / 点开头 / 超长）
        必须在此失败——这是防路径穿越的最终防线（会话层的解析闸门是第一道；
        两道都过才可能触碰文件系统）。id 由会话层确定（默认后端自生成，
        编排方可经 create-or-adopt 指定），闸门只防穿越与卫生。
        """
        safe_id = validate_session_id(session_id)
        return self._root / safe_id

    # ── metadata ──────────────────────────────

    def load_metadata(self, session_id: str) -> SessionMetadata | None:
        return self._load_metadata_at(self._session_dir(session_id), session_id)

    def _load_metadata_at(
        self, session_dir: Path, session_id: str
    ) -> SessionMetadata | None:
        """按**目录**读取 metadata（live / 归档区共用；session_id 只用于日志）。

        解析结果按 ``(mtime_ns, size, ino)`` 键控缓存（**键 = 会话目录**，不是
        session id：live / 归档区共用本函数，同一个 id 可能在两个区）。metadata
        只在改名 / 打标 / 记收口等显式动作时被 ``save_metadata`` 原子重写，列表
        路径 99% 的调用在读与上一次逐字节相同的文件（351 个会话全量 list 里
        `read_text` + `json.loads` 是大头）。

        缓存里存的是 ``json.loads`` 出来的**纯 dict**，每次调用用
        ``model_validate`` 造一个新对象——调用方拿到的东西可以随意原地改
        （``Session._metadata`` 就是 load 回来的那个，之后 set_title /
        apply_tag_ops / _persist_model 都在改它），**写穿在结构上不可能**：
        缓存从不交出模型对象。

        ``st_ino`` 在个别文件系统上恒为 0（部分网络 FS）——三元组那时退化成
        ``mtime_ns + size``，仍覆盖覆盖写与原子替换两种改写。
        """
        path = session_dir / self._METADATA
        try:
            st = path.stat()
        except OSError:
            # 文件不存在 / 不可 stat：与旧的 ``path.exists()`` 同一条出口
            # （None，不打 warning）。目录被删 / 归档 rename 走了 → 顺手把
            # 旧条目丢掉（否则那个目录的条目要等下一次 list_summaries 裁剪）。
            self._forget_metadata(session_dir)
            return None
        key = (st.st_mtime_ns, st.st_size, st.st_ino)
        with self._metadata_lock:
            hit = self._metadata_cache.get(session_dir)
        if hit is None or hit[:3] != key:
            try:
                data = json.loads(path.read_text(encoding="utf-8"))
            except Exception as e:
                # 损坏 → **不入缓存**：每次请求重新解析并重新告警（与缓存之前
                # 逐字相同），不会变成「每进程只警告一次」。
                self._corrupt_metadata(session_dir, session_id, path, e)
                return SessionMetadata()
            hit = (*key, data)
            with self._metadata_lock:
                self._metadata_cache[session_dir] = hit
                excess = len(self._metadata_cache) - self._METADATA_CACHE_MAX
                if excess > 0:
                    # 上界在**插入点**兜：`_trim_metadata_cache` 只看得到 live 一轮扫到的目录，归档区 / 单条读取
                    # （`read_summary` / `load_metadata` / `load_archived_metadata`）这些「只放不裁」的读者只有这里能
                    # 约束。淘汰最早插入的（dict 保序），刚写入的条目在末尾不会被自己挤掉。
                    for key in list(self._metadata_cache)[:excess]:
                        self._metadata_cache.pop(key, None)
        try:
            return SessionMetadata.model_validate(hit[3])
        except Exception as e:
            raw = hit[3]
            if isinstance(raw, dict) and "system_prompt_fragments" in raw:
                recovered = dict(raw)
                recovered_fragments: list[SystemPromptFragment] = []
                seen: set[tuple[str, str]] = set()
                for item in raw.get("system_prompt_fragments") or []:
                    try:
                        fragment = SystemPromptFragment.from_dict(item)
                        if fragment.identity in seen:
                            raise ValueError("duplicate fragment key")
                        candidate = [*recovered_fragments, fragment]
                        validate_fragment_budget(candidate, changed=fragment)
                    except (TypeError, ValueError) as fragment_error:
                        log.warning(
                            f"Dropping invalid prompt fragment for session '{session_id}' "
                            f"at {path}: {fragment_error}"
                        )
                        continue
                    seen.add(fragment.identity)
                    recovered_fragments.append(fragment)
                recovered["system_prompt_fragments"] = recovered_fragments
                try:
                    return SessionMetadata.model_validate(recovered)
                except Exception:
                    pass
            self._corrupt_metadata(session_dir, session_id, path, e)
            return SessionMetadata()

    def _corrupt_metadata(
        self, session_dir: Path, session_id: str, path: Path, error: Exception
    ) -> None:
        """损坏的 metadata（JSON 解析失败 / schema 不符）统一降级。

        warning + 空对象；不抛——损坏数据不能把读取路径打挂（列表 / TUI /
        水合；一个坏目录不该噎死整个会话列表）；也不静默——下一次 save 会把它
        覆盖成当前状态（丢失的字段因此可见于日志）。同时清掉该目录的缓存条目。
        """
        log.warning(
            f"Corrupted metadata.json for session '{session_id}' at {path}: {error}. "
            "Treating as empty; next save will overwrite it."
        )
        self._forget_metadata(session_dir)

    def _forget_metadata(self, session_dir: Path) -> None:
        """丢弃某会话目录的 metadata 缓存条目（写路径失效 / 目录消失 / 损坏）。"""
        with self._metadata_lock:
            self._metadata_cache.pop(session_dir, None)

    def _trim_metadata_cache(self, seen: set[Path]) -> None:
        """按本轮扫到的目录裁剪 **live 命名空间**的缓存条目。

        只有 ``list_summaries`` 会调（其它读者——``read_summary`` /
        ``load_metadata`` / ``load_archived_metadata``——只往表里放条目，不触发
        裁剪）：live 条目因此以「扫到的会话目录」为上界，总数另由插入点的硬上界
        ``_METADATA_CACHE_MAX`` 兜住。

        只裁 live 命名空间（``key.parent == self._root``）：归档区条目（
        ``<root>/.archive/<id>``）永远不在 live 扫描的 ``seen`` 里，一刀切会把它们
        每轮清空——归档列表 / 启动回填（``backfill_catalog`` 逐条读归档 metadata）
        于是每次都要重读重解析。归档条目的上界同样交给插入点的硬上界。

        ``list(cache)`` 先快照再改：``list_summaries`` 会跑进 ``asyncio.to_thread``
        的 worker，另一个线程一次 ``pop`` 就能让「迭代 + 改」抛
        ``dictionary changed size during iteration``。
        """
        with self._metadata_lock:
            for key in list(self._metadata_cache):
                if key.parent == self._root and key not in seen:
                    self._metadata_cache.pop(key, None)

    def discard_uncreated_session(self, session_id: str) -> None:
        safe_id = validate_session_id(session_id)
        if safe_id not in self._uncreated_claims:
            return
        self._uncreated_claims.discard(safe_id)
        session_dir = self._session_dir(safe_id)
        if not (session_dir / self._METADATA).exists():
            shutil.rmtree(session_dir, ignore_errors=True)
            self._forget_metadata(session_dir)

    def save_metadata(self, session_id: str, metadata: SessionMetadata) -> None:
        data = metadata.model_dump(exclude_none=True)
        session_dir = self._session_dir(session_id)
        path = session_dir / self._METADATA
        # 空数据 + 无现存文件 = 不创造空记录（首次写入语义）；有现存文件则
        # 照写——"清空"必须可持久化（如移除最后一个标签后 metadata 变空，
        # 静默跳过会让删除在下次读取时"复活"）。
        if not data and not path.exists():
            return
        try:
            atomic_write_json(path, data)
            self._uncreated_claims.discard(session_id)
        finally:
            # 写路径显式失效：同进程「写后立刻读」不依赖文件系统时间戳精度。
            # 失败路径也失效——写失败 = 盘上内容未知。
            self._forget_metadata(session_dir)

    # ── log ───────────────────────────────────

    def open_log(self, session_id: str) -> FileMessageLog:
        return FileMessageLog(self._session_dir(session_id), self._history_tails)

    def history_directory_version(self, *, archived: bool) -> str | None:
        """Identify changes to the directory entries a history scan covers."""
        root = self._archive_root() if archived else self._root
        try:
            return history_file_key(root.stat())
        except FileNotFoundError:
            return None

    def iter_history_session_ids(
        self, *, archived: bool
    ) -> Generator[str | None, None, None]:
        """Discover one directory at a time. Resolve file type when opening the log."""
        root = self._archive_root() if archived else self._root
        try:
            entries = os.scandir(root)
        except FileNotFoundError:
            return
        with entries:
            for entry in entries:
                yield entry.name if is_valid_session_id(entry.name) else None

    def open_history_reader(self, session_id: str) -> HistoryReader | None:
        """Freeze a log snapshot against in-process append, archive and restore."""
        live = self._session_dir(session_id)
        archived = self._archive_root() / live.name
        with self._file_lock, self._archive_lock:
            for path in (live, archived):
                try:
                    mode = path.lstat().st_mode
                except FileNotFoundError:
                    continue
                if stat.S_ISDIR(mode):
                    return FileMessageLog(
                        path, self._history_tails
                    )._open_history_reader(archived=path == archived)
        return None

    # ── 媒体字节（内容寻址，session 私有）─────────

    def _media_path(self, session_id: str, media_id: str) -> Path:
        """会话私有媒体对象路径：<root>/<sid>/media/<id>。

        两道闸门都在拼接路径之前——session id 与 media id 都是路径组件，
        脏值即路径穿越（``_session_dir`` 先过 ``validate_session_id``，
        ``validate_media_id`` 校验 id 本身）。
        """
        return (
            self._session_dir(session_id)
            / self._MEDIA_DIR
            / validate_media_id(media_id)
        )

    def write_media(self, session_id: str, media_id: str, data: bytes) -> None:
        """原子写入会话媒体目录（幂等：内容寻址下已存在即同内容，跳过）。

        首写路径校验 id 与字节一致（内容寻址完整性）——已存在
        时跳过（对象内容在首写时已校验过，跳过省一次全量哈希）。
        """
        path = self._media_path(session_id, media_id)
        if path.exists():
            return
        validate_media_content(media_id, data)
        atomic_write_bytes(path, data)

    def read_media(self, session_id: str, media_id: str) -> bytes | None:
        """读取该会话的媒体字节（缺对象返回 None）。"""
        path = self._media_path(session_id, media_id)
        if not path.exists():
            return None
        try:
            return path.read_bytes()
        except OSError as e:
            # 损坏/权限问题按"读不到"降级（序列化侧转占位文本），不打断请求。
            log.warning(f"Failed to read media '{media_id}' at {path}: {e}")
            return None

    def media_exists(self, session_id: str, media_id: str) -> bool:
        """对象是否可寻址。纯查询。"""
        return self._media_path(session_id, media_id).exists()

    def media_path(self, session_id: str, media_id: str) -> str | None:
        """对象的本地绝对路径；不存在为 None。纯查询。"""
        path = self._media_path(session_id, media_id)
        return str(path) if path.exists() else None

    # ── 用户文件（按名寻址，session 私有）─────────

    @staticmethod
    def _absolute(rooted: Path) -> str:
        """把 store 内的路径转成**绝对形式**（相对 root 时按进程 cwd 前缀）。

        刻意**不做词法归一**（不用 ``abspath`` / ``normpath``）：路径里若出现 ``..``
        或符号链接，词法折叠会偏离内核解析（``link/../x`` 的内核目标是"链接目标的
        上一级 + x"，词法折叠却给出"链接所在目录的上一级 + x"）——那会让返回给 agent
        的路径不指向实际文件。原样保留、交给内核解析，才是文件真正所在。
        """
        return str(rooted if rooted.is_absolute() else Path.cwd() / rooted)

    @staticmethod
    def _list_file_names(directory: Path) -> dict[str, None]:
        """按枚举顺序保存目录项名称，供逐字查找与别名遍历。"""
        return dict.fromkeys(os.listdir(directory)) if directory.is_dir() else {}

    @staticmethod
    def _on_disk_file_name(
        directory: Path, name: str, entries: dict[str, None]
    ) -> str | None:
        """（内部）从有序目录清单解析 ``name`` 的**真实文件名**（逐字优先）；无文件返回 None。

        与目录版 :meth:`_on_disk_name` 同一精神：大小写 / Unicode 归一化不敏感的文件
        系统上（macOS APFS / Windows NTFS），请求名会解析到另一个目录项——按请求名做
        幂等 / 递增判定会把同一份文件看成两个名字，响应里的 ``name`` 也就不是实际落盘
        名（历史里同一物理文件挂两个名字）。逐字命中是常见情形（大小写敏感 FS 上唯一
        可能的情形），也是唯一不必探测别名的情形。

        目录名同名（如 ``files/notes.txt/`` 这种占位物）不算文件：返回 None，由调用方
        按"名字被占"处理。
        """
        target = directory / name
        if name in entries:
            return name if target.is_file() else None
        for entry_name in entries:
            entry = directory / entry_name
            if entry.is_file() and _is_same_entry(entry, target):
                return entry_name
        return None

    def write_file(self, session_id: str, filename: str, data: bytes) -> FileRef:
        """把用户文件写进 ``<root>/<sid>/files/``（见基类契约）。

        **磁盘真名先行**：每个候选名（含请求名本身）先经 :meth:`_on_disk_file_name`
        解析成磁盘上的真实目录项名，再以真名做幂等 / 递增判定——否则不敏感文件系统上
        的别名会让"同一份文件"拿到两个名字。候选名从原名人肉递增：命中且字节全等 →
        幂等返回（不重写，inode / mtime 不动）；命中但字节不同（或不是普通文件）→
        下一个 ``stem-N.ext``；不命中 → 原子写，写后**再对账一次真名**（文件系统可能
        按自己的归一化改写存储名）。返回的 ``path`` 一律是绝对形式（见 :meth:`_absolute`）。

        调用方可能来自线程池（路由用 ``asyncio.to_thread`` 卸载大文件 I/O）：扫描 +
        写入必须互斥，否则两个同名上传会双双看到"名字空闲"再互相覆盖（静默丢字节）。

        **不建会话目录**（契约收紧，见基类）：目录不存在 —— 已归档 / 刚被
        ``archive`` 在「解析 → 上锁」之间 rename 走 —— 抛
        :class:`SessionDirMissing`，不建目录、不写字节。否则
        ``atomic_write_bytes`` 的 ``mkdir(parents=True)`` 会把 live 目录重建出来，
        制造 live + ``.archive`` 双存在（不可自愈）。
        """
        safe = validate_file_name(filename)
        directory = self._session_dir(session_id) / self._FILES_DIR
        with self._file_lock:
            if not self._session_dir(session_id).is_dir():
                # 目录在「解析 → 上锁」之间被归档 rename 走了（worker 线程与 loop 线程的并发窗口，见那把锁）。
                # 目录的创建是 create_session 的职责：这里不建目录、不写字节。专用异常（而非裸 LookupError）：
                # 调用方能把「目录没了」与实现内部的 KeyError 分开，路由按 LookupError 折 404。
                raise SessionDirMissing(f"session not found: {session_id!r}")
            # 清单在 _file_lock 内读取，一致性只覆盖持这把锁的写者。
            entries = self._list_file_names(directory)
            candidate = safe
            index = 2
            while True:
                real = self._on_disk_file_name(directory, candidate, entries)
                if real is not None:
                    path = directory / real
                    if path.stat().st_size == len(data) and path.read_bytes() == data:
                        return FileRef(
                            name=real, path=self._absolute(path), bytes=len(data)
                        )
                    candidate = disambiguated_file_name(safe, index)
                    index += 1
                    continue
                if (directory / candidate).exists():
                    # 名字被占（目录 / 非常规文件）——不当文件用，换下一个候选名。
                    candidate = disambiguated_file_name(safe, index)
                    index += 1
                    continue
                path = directory / candidate
                # 旧清单在写入前释放，避免和写后的清单同时占用内存。
                del entries
                atomic_write_bytes(path, data)
                written = (
                    self._on_disk_file_name(
                        directory, candidate, self._list_file_names(directory)
                    )
                    or candidate
                )
                return FileRef(
                    name=written,
                    path=self._absolute(directory / written),
                    bytes=len(data),
                )

    # ── 查询 ──────────────────────────────────

    def exists(self, session_id: str) -> bool:
        """精确判断 session 是否存在（判据：metadata 或 history 的**两种形态**）。

        ``history.jsonl.tmp``（压缩 / 解压的中间态）**不算内容**——它随时可能
        被半途删掉，认它等于把一个内部临时文件当成会话。
        """
        session_dir = self._session_dir(session_id)
        if not session_dir.is_dir():
            return False
        return (session_dir / self._METADATA).exists() or (
            _history_file(session_dir) is not None
        )

    def has_archivable_content(self, session_id: str) -> bool:
        """检查会话是否有标题、历史或标签。"""
        try:
            session_dir = self._session_dir(session_id)
        except ValueError:
            return False
        metadata = self._load_metadata_at(session_dir, session_id)
        return self._has_session_content(session_dir, metadata)

    def resolve_stored_id(self, session_id: str) -> str | None:
        """该 id 在磁盘上对应的**目录名**；目录不存在返回 None。

        不能只 stat 请求路径：文件系统可能对**大小写**（macOS APFS 默认 /
        Windows NTFS）或 **Unicode 归一化**不敏感——``team-a`` 会解析到
        ``Team-A`` 的目录，名字却与请求值不同。只认请求字符串会让两个内存会话
        共用一份 history.jsonl（静默数据混合），因此这里**逐字比对目录项**并返回
        真实名字。大小写敏感的 FS（Linux ext4/btrfs）上没有别名，逐字命中即返回。

        判据是**目录存在**（不要求"是会话"）：目录已存在但还没有 metadata /
        history（失败的 create 残留、手工目录）时，新建也必须沿用真实目录名，
        否则同一个目录会被两个 id 写。
        """
        safe_id = validate_session_id(session_id)
        real = self._on_disk_name(self._root / safe_id, self._root)
        # 别名名同样要过闸门（否则会给内存索引塞进一个闸门拒绝的键）
        return real if real is not None and is_valid_session_id(real) else None

    def claim_session_id(self, session_id: str) -> str:
        """新建会话的键认领：``mkdir`` 的成败把"别名"变成确定事实（见接口说明）。

        - 目录已在（逐字或别名）→ **真实目录名**（别名在 mkdir 之前就被看见，
          不必靠 EEXIST 反推）；
        - 目录不在 → ``mkdir``：成功 ⇒ 这个名字在本文件系统上还是空闲的（Linux 的
          敏感 FS 上两个大小写变体是两个目录），逐字使用；``FileExistsError`` ⇒
          路径被别的东西占住（同名文件 / 竞态）→ 尽力取真实名字；
        - 其它 ``OSError``（只读挂载 / 权限）→ 退回逐字使用，让真正的写路径去报错
          （不把 create 打得过早死掉，错误面收在写盘处）。

        建出来的空目录是"会话正在被创建"的正常前奏：空目录不算会话（见
        ``exists``），但**必须存在**——后面来的大小写变体正是靠它才看得见别名。
        """
        safe_id = validate_session_id(session_id)
        existing = self.resolve_stored_id(safe_id)
        if existing is not None:
            return existing
        target = self._root / safe_id
        try:
            target.mkdir(parents=True, exist_ok=False)
        except FileExistsError:
            real = self._on_disk_name(target, self._root)
            return real if real is not None and is_valid_session_id(real) else safe_id
        except OSError as e:
            log.warning(f"session dir '{target}' not created here: {e}")
            return safe_id
        self._uncreated_claims.add(safe_id)
        return safe_id

    def _on_disk_name(
        self,
        target: Path,
        parent: Path,
        *,
        names: Collection[str] | None = None,
    ) -> str | None:
        """（内部）``target`` 在 ``parent`` 下解析到的**真实目录名**，逐字优先；
        不是目录返回 None。

        逐字命中是常见情形（大小写敏感的 FS 上唯一可能的情形），也是唯一不必
        探测别名的情形；逐字目录项不在时用 ``samefile`` 找别名——别名即"请求路径
        能被解析、但磁盘上的名字是另一个"（大小写 / Unicode 归一化不敏感）。
        live 区与归档区共用本函数（各自传自己的父目录）。

        ``names`` 是调用方**预读**的 ``parent`` 条目（批量解析同一父目录时只列一次
        目录）；不给就现列——单条解析的语义与成本不变。
        """
        if not target.is_dir():
            return None
        entries = os.listdir(parent) if names is None else names
        name = target.name
        if name in entries:
            return name
        for candidate in entries:
            if _is_same_entry(parent / candidate, target):
                return candidate
        return None

    def _iter_session_dir_ids(self) -> Iterator[str]:
        if self._root.exists():
            for directory in self._root.iterdir():
                if is_valid_session_id(directory.name) and directory.is_dir():
                    yield directory.name

    def iter_session_ids(self) -> Iterator[str]:
        for session_id in self._iter_session_dir_ids():
            if self.exists(session_id):
                yield session_id

    def list_summaries(self) -> list[SessionSummary]:
        """列举带标题、标签或历史的会话摘要。

        扫完按本轮见过的会话目录裁剪 metadata 缓存（唯一触发裁剪的地方；只裁
        live 命名空间，归档区条目由插入点的硬上界兜）。
        """
        seen: set[Path] = set()
        summaries: list[SessionSummary] = []
        for session_id in self._iter_session_dir_ids():
            seen.add(self._session_dir(session_id))
            summary = self.read_summary(session_id)
            if summary is not None:
                summaries.append(summary)
        self._trim_metadata_cache(seen)
        return summaries

    def read_summaries_for_ids(self, session_ids: Set[str]) -> Iterator[SessionSummary]:
        valid_ids = {validate_session_id(session_id) for session_id in session_ids}
        if not valid_ids or not self._root.exists():
            return
        # 文件系统可能按别名打开目录。枚举真实名字并沿用全量列表的目录判据。
        try:
            with os.scandir(self._root) as entries:
                matches = {
                    entry.name
                    for entry in entries
                    if entry.name in valid_ids and Path(entry.path).is_dir()
                }
        except (FileNotFoundError, NotADirectoryError):
            return
        yield from super().read_summaries_for_ids(matches)

    def read_summary(self, session_id: str) -> SessionSummary | None:
        session_dir = self._session_dir(session_id)
        metadata = self.load_metadata(session_id) or SessionMetadata()
        if not self._has_session_content(session_dir, metadata):
            return None
        return SessionSummary(
            id=session_id,
            metadata=metadata,
            first_user_message=(
                self._first_user_message(session_id)
                if metadata.session_name is None
                else None
            ),
        )

    def _first_user_message(self, session_id: str) -> str | None:
        """会话标题回退素材（截断 100 字符）；规则见 ``first_user_title``。

        流式：命中即停——标题只用这一条文本，不把整份历史读进内存；解析与
        "跳过损坏行"复用 ``MessageLog.iter_all``，不另写一份。日志不可读
        返回 None（上层按"无标题"处理）。

        异常集用 ``UNREADABLE_HISTORY_ERRORS``：live 区的 history 永远是 plain，
        压缩形态的专属异常（``EOFError`` / ``zlib.error``）正常不会出现，这里
        只是与归档读口同一组兜底；记账只在**归档**读口做（见下一个方法）。
        """
        try:
            return first_user_title(self.open_log(session_id).iter_all())
        except UNREADABLE_HISTORY_ERRORS:
            return None

    def _first_user_message_at(self, session_dir: Path) -> str | None:
        """按**目录**取标题回退素材（归档区路径用；live 区走 ``open_log``）。

        归档区的 history 可能是压缩形态：读不动（坏 ``.gz``）时降级为"无标题"
        ——一条坏归档不该打挂整个归档列表（``list_archived`` 的重建 / 收编路径
        都走这里）。**只有「档案坏了」那一类**才记 ``archive_corrupt``：权限 /
        目录刚被删的 ``OSError`` 不是压缩损坏，记成 ``archive_corrupt`` 会把
        指标指向错误的方向（仍然留一行 WARNING，不静默）。
        """
        try:
            return first_user_title(FileMessageLog(session_dir).iter_all())
        except UNREADABLE_HISTORY_ERRORS as e:
            if isinstance(e, _CORRUPT_HISTORY_ERRORS):
                record_error("store", "archive_corrupt")
            log.warning(f"Archived history at {session_dir} is unreadable: {e}")
            return None

    # ── 归档区 ────────────────────────────────

    def _archive_root(self) -> Path:
        return self._root / self._ARCHIVE_DIR

    def _archive_index_path(self) -> Path:
        return self._archive_root() / self._ARCHIVE_INDEX

    def _archive_dir_names(self) -> frozenset[str]:
        """（内部）归档目录的条目名快照——批量对账只列这一次目录。

        **只吞 ``FileNotFoundError``**（归档区不存在 → 空集：逐条 ``is_dir`` 判据下
        那也是全部条目被剔除，与基线逐字一致）。

        其它 ``OSError`` **原样抛**：基线里 ``_on_disk_name`` 的 ``os.listdir`` 没有
        try（抛错 = 路由 500、索引不动）。吞掉会把 N 条条目全判成 real=None，接着
        ``_adopt_untracked_entries`` 把它们当「未登记目录」重新收编，而重建路径拿不到
        ``archived_at``（``_scan_archive_entries`` 的既定语义：「不回填、不发明数字」）
        → 一次瞬时错误（EMFILE / EIO）把全量 ``archived_at`` 写成 None 并落盘。
        """
        try:
            return frozenset(os.listdir(self._archive_root()))
        except FileNotFoundError:
            return frozenset()

    def resolve_archived_id(
        self, session_id: str, *, names: Collection[str] | None = None
    ) -> str | None:
        """该 id 在归档区里对应的目录名；不在归档区返回 None。

        判据与 :meth:`resolve_stored_id` 逐字对齐（目录存在即算、别名逐字比对、
        真实名过闸门），作用域换成归档区。``names`` 是批量对账（见
        :meth:`_archive_dir_names`）预读的归档目录条目；不给就现列。
        """
        safe_id = validate_session_id(session_id)
        root = self._archive_root()
        real = self._on_disk_name(root / safe_id, root, names=names)
        return real if real is not None and is_valid_session_id(real) else None

    @contextmanager
    def index_batch(self) -> Generator[None, None, None]:
        """归档索引的批量写窗口（见基类契约）：块内攒、块尾一次落盘。

        嵌套调用不改变语义（外层窗口兜底）。块尾**不重建**索引：重建要读 N 份
        metadata（又一个大块），而索引内容完全可由列表读取路径收编补齐——
        真正需要重建时才付这份成本。
        """
        if self._deferred_index is not None:
            yield
            return
        self._deferred_index = []
        try:
            yield
        finally:
            ops, self._deferred_index = self._deferred_index, None
            self._apply_deferred_index(ops)

    def _apply_deferred_index(
        self, ops: list[tuple[str, str, ArchivedSession | None]]
    ) -> None:
        """（内部）块尾一次性对账落盘：按操作顺序重放（last-wins），读一次写一次。

        只在盘上本来就有索引、或有新条目要登记时落盘——「只有删除且没有索引」
        是纯 no-op（读取路径不该创造存储痕迹，与 `list_archived` 同一条原则）。
        """
        if not ops:
            return
        current = self._read_archive_index()
        if current is None and not any(kind == "upsert" for kind, _, _ in ops):
            return
        merged: dict[str, ArchivedSession] = {
            entry.id: entry for entry in (current or [])
        }
        for kind, session_id, entry in ops:
            if kind == "remove":
                merged.pop(session_id, None)
            else:
                assert entry is not None
                merged[session_id] = entry
        self._write_archive_index(list(merged.values()))

    def archive(self, session_id: str) -> None:
        """移入归档区 + 登记索引（见基类契约；rename 与索引更新同一次调用）。"""
        safe_id = validate_session_id(session_id)
        live = self._root / safe_id
        if self.open_log(safe_id).requires_recovery():
            record_error("store", "write_uncertain")
            raise HistoryWriteUncertain("history requires tail recovery before archive")
        target = self._archive_root() / safe_id
        with self._file_lock:
            # 锁内 = 全部检查 + 动作：锁外的 ``is_dir()`` / ``exists()`` 会被并发的 ``write_file``（worker 线程）穿过。
            # 同一把锁还保证在途的会话目录写要么整体先发生，要么在锁内看见「目录已不在」而失败。目录不在仍抛
            # FileNotFoundError（基类契约）：这是逻辑错误的防御，不参与 404 折算（SessionDirMissing 那条才是正常结局）。
            if not live.is_dir():
                raise FileNotFoundError(f"session dir not found: {live}")
            if target.exists():
                raise RuntimeError(
                    f"session '{safe_id}' exists in both live and archive dirs"
                )
            # 条目 = 归档时刻的快照（读 metadata / 首条用户消息）：与 rename 同锁。
            entry = self._archive_entry_at(
                safe_id, live, archived_at=datetime.now().isoformat()
            )
            target.parent.mkdir(parents=True, exist_ok=True)
            os.rename(live, target)
        self._upsert_archive_index(entry)

    def unarchive(self, session_id: str) -> None:
        """移回 live 区 + 删除索引条目（索引失败不回滚移动——目录是事实源）。

        归档区可能是压缩形态：先把 ``history.jsonl.gz`` 解压回 ``history.jsonl``
        再搬（live 区永远是 plain——``append`` 的尾部恢复契约不认压缩文件）。
        解压校验不过就**不动目录**（不半恢复），错误交给调用方。
        """
        safe_id = validate_session_id(session_id)
        source = self._archive_root() / safe_id
        target = self._root / safe_id
        with self._file_lock, self._archive_lock:
            # 两把锁一起拿（锁序见 __init__）：_file_lock 挡 write_file / archive
            # 穿过检查与 rename，_archive_lock 挡压缩在「解压 → rename」窗口里插手。
            if not source.is_dir():
                raise FileNotFoundError(f"archived session dir not found: {source}")
            if target.exists():
                raise RuntimeError(
                    f"session '{safe_id}' exists in both live and archive dirs"
                )
            self._decompress_history(source)
            os.rename(source, target)
            # 压缩的 tmp 写在它那侧锁外：目录被搬走时 tmp 会跟着进 live 区，顺手清掉。
            _discard(target / FileMessageLog._HISTORY_TMP)
        self._remove_from_archive_index(safe_id)

    def compress_archived(self, limit: int = ARCHIVE_COMPRESS_LIMIT) -> int:
        """把归档区里仍是纯文本的 ``history.jsonl`` 压成 ``.gz``（幂等、可中断）。

        逐条口径见 :meth:`_compress_session_history`（已压缩 / 没有 plain /
        <8 KB → 跳过；写 tmp → 完整解压校验 → replace → **才**删 plain）。

        预算两道、先到先停：``limit`` 个文件（默认 256）与
        ``_COMPRESS_BYTE_BUDGET`` 原始字节——存量摊成多轮，一轮 ≈2.5 s CPU
        （调用方把它放进 ``to_thread``，不占事件循环）。

        锁（``_archive_lock``）只护每次会话的最后两步（``os.replace`` + 删
        plain，微秒级）：写 tmp 与全量解压校验都在锁外，所以**事件循环上的
        unarchive 永远不会等一份 history 的压缩**（详见 ``__init__``）。

        崩溃安全只有一条规则：**plain 还在 → 读 plain；plain 已删 → ``.gz``
        一定已经过完整解压校验**。中间文件名是 ``history.jsonl.tmp``，不在任何
        判据与读路径里。

        Returns:
            本次实际压缩的会话数（剩下的下一轮继续：幂等、可中断）。
        """
        if limit <= 0:
            return 0
        root = self._archive_root()
        if not root.is_dir():
            return 0
        compressed = 0
        processed_bytes = 0
        for session_dir in root.iterdir():
            if compressed >= limit or processed_bytes >= _COMPRESS_BYTE_BUDGET:
                break
            if not session_dir.is_dir() or not is_valid_session_id(session_dir.name):
                continue
            try:
                size = self._compress_session_history(session_dir)
            except OSError as e:
                # 并发 unarchive 会把目录（连 tmp）搬走；其余 I/O 错同样只跳过
                # 这一条、不断整轮——下一轮再看。
                log.warning(f"Archive compress: skipping '{session_dir.name}': {e}")
                continue
            if size is None:
                continue
            compressed += 1
            processed_bytes += size
        if compressed:
            log.info(f"Archive compress: {compressed} history file(s) compressed")
        return compressed

    def _compress_session_history(self, session_dir: Path) -> int | None:
        """（内部）压一个归档会话的 history；返回其原始字节数（跳过 → None）。

        跳过：plain 不在（无历史）/ ``.gz`` 已在（已压缩）/ 小于
        ``_COMPRESS_MIN_BYTES``（压了不省）。校验不过只删 tmp、**plain 原样
        不动**并记一次 ``archive_corrupt``。

        **锁外**做写 tmp + 全量解压校验（耗时与文件大小成正比），**锁内**只做
        ``os.replace`` + 删 plain（微秒级）——事件循环上的 unarchive 因此不必等
        一份 history 的压缩（见 ``__init__`` 的 ``_archive_lock``）。
        """
        plain = session_dir / FileMessageLog._HISTORY
        gz = session_dir / FileMessageLog._HISTORY_GZ
        if not plain.exists():
            return None
        if gz.exists():
            # 已压缩。崩溃在「replace 之后、删 plain 之前」会留下两份（`.gz` 是
            # 校验过的副本）——逐字节相同就删 plain 自愈，不同就什么都不动。
            self._heal_dual_form(session_dir, plain, gz)
            return None
        size = plain.stat().st_size
        if size < _COMPRESS_MIN_BYTES:
            return None
        tmp = session_dir / FileMessageLog._HISTORY_TMP
        reason: object | None = None
        try:
            _write_gzip(tmp, plain)
        except BaseException:
            # 写不动（ENOSPC / 权限 / 目录被并发搬走）：不留半截 tmp 当垃圾。
            _discard(tmp)
            raise
        try:
            actual = _decompressed_size(tmp)
        except _CORRUPT_HISTORY_ERRORS as e:
            reason = e
        except BaseException:
            # 读侧的非损坏失败（tmp 路径连不上——目录被并发搬走了）：同样清 tmp。
            _discard(tmp)
            raise
        else:
            if actual != size:
                reason = ValueError(f"decompressed {actual} bytes, expected {size}")
        if reason is not None:
            record_error("store", "archive_corrupt")
            log.warning(f"Archive compress: {plain} left uncompressed: {reason}")
            _discard(tmp)
            return None
        # 锁内只保留最后两步（微秒级）：装上新文件，再删旧文件。
        with self._archive_lock:
            if gz.exists() or not plain.exists():
                # 期间被并发恢复搬走了（或别的路径已经压完）：这份 tmp 不要了。
                _discard(tmp)
                return None
            os.replace(tmp, gz)
            _fsync_dir(session_dir)
            plain.unlink()
            _fsync_dir(session_dir)
        return size

    def _heal_dual_form(self, session_dir: Path, plain: Path, gz: Path) -> None:
        """（内部）已压缩却两份都在（崩溃残留）→ 内容一致就删 plain 自愈。

        只有**逐字节相同**才删：手工拷进来的无关 ``.gz`` 不该让这里动 plain
        （plain 优先是读路径的红线）。比较在锁外做（要读完两份），删除在锁内做
        并重新确认两份都在。
        """
        try:
            same = _decompressed_equals(gz, plain)
        except UNREADABLE_HISTORY_ERRORS:
            return
        if not same:
            return
        with self._archive_lock:
            if plain.exists() and gz.exists():
                plain.unlink()
                _fsync_dir(session_dir)

    def _decompress_history(self, session_dir: Path) -> None:
        """（内部）把归档会话的 ``.gz`` 解压回 ``history.jsonl``（幂等）。

        - plain 已在 → no-op（plain 优先），顺手删掉残留的 ``.gz``（崩溃在"删旧
          文件"之前留下的副本）；
        - 只有 ``.gz`` → 解压到 ``history.jsonl.tmp.<pid>.<tid>``（读到 EOF：gzip
          自己核对 CRC32 + 长度）→ ``os.replace`` 成 plain → 删 ``.gz``；
        - 解压不成 → 删 tmp、``.gz`` 原样保留、记一次 ``archive_corrupt``、抛
          :class:`ArchiveCorrupt` 给调用方（**不半恢复**）。
        """
        plain = session_dir / FileMessageLog._HISTORY
        gz = session_dir / FileMessageLog._HISTORY_GZ
        # 上一次恢复半途崩掉留下的中间文件（只有恢复方向用带后缀的那个名字）：
        # 顺手清掉，免得越积越多。
        for stale in session_dir.glob(f"{FileMessageLog._HISTORY_TMP}.*"):
            _discard(stale)
        if plain.exists():
            _discard(gz)
            return
        if not gz.exists():
            return
        tmp = _unpack_tmp(session_dir)
        try:
            with gzip.open(gz, "rb") as src, open(tmp, "wb") as dst:
                shutil.copyfileobj(src, dst, _COPY_CHUNK_BYTES)
                dst.flush()
                os.fsync(dst.fileno())
        except _CORRUPT_HISTORY_ERRORS as e:
            record_error("store", "archive_corrupt")
            _discard(tmp)
            raise ArchiveCorrupt(
                f"archived history at {gz} is unreadable: {e} — the session was "
                "left untouched in the archive; repair or remove the damaged "
                ".gz there to restore it"
            ) from e
        except OSError:
            # 写侧 I/O 失败（ENOSPC / 权限）：不是"档案坏了"，不记账；但同样不
            # 留半截 tmp（`.gz` 原样保留，恢复不半途）。
            _discard(tmp)
            raise
        os.replace(tmp, plain)
        _fsync_dir(session_dir)
        _discard(gz)
        _fsync_dir(session_dir)

    def load_archived_metadata(self, session_id: str) -> SessionMetadata | None:
        """归档会话的 metadata（不在归档区 → None；坏文件由读取口降级成空对象）。"""
        safe_id = validate_session_id(session_id)
        return self._load_metadata_at(self._archive_root() / safe_id, safe_id)

    def list_archived(self) -> list[ArchivedSession]:
        """列出归档条目：读索引 + 与目录**双向对账**。

        - 索引缺失 / 损坏 → 按归档目录整体重建；
        - 索引里目录已不存在的条目（手工删除）→ 不投影并剔除；
        - 目录存在但索引未登记（手工拷入；或"rename 成功 + 索引写失败 /
          进程恰好死在这里"的窗口）→ 当场收编（读该目录的 metadata 建条目）。

        目录是事实源，索引只是读取加速——只信索引会让上面第二类会话永远
        列不出来。对账成本 = 每个条目一次解析 + **一份归档目录快照**
        （``_archive_dir_names``：整批只列一次目录，不在条目循环里重复 readdir）。

        快照在索引读取**之后**、且只在 ``entries is None`` 的重建分支 return 之后取
        （重建路径不需要它，别白列一次目录）。快照之后才出现的目录走既有收编路径
        （下一轮自然出现）。

        **残余（仍是同步 I/O）**：对账成本线性化之后仍整轮跑在调用线程上——网关
        ``GET /api/session/archive`` 是在 ``async def`` 里直接同步调本方法的，所以
        线性项（实测 1,400 条 ≈ 24 ms、2,800 条 ≈ 48 ms；归档区只进不出）**仍然
        按住事件循环**。挪进 ``to_thread`` 是后续项（同文件 ``routes/session.py``
        已有先例），别把这条 docstring 读成「这条路径不再阻塞事件循环」。
        """
        entries = self._read_archive_index()
        if entries is None:
            entries = self._scan_archive_entries()
            # 空结果不落盘：读取路径不该创造存储痕迹（没有归档区、没有条目时，
            # 一次列表调用不该无中生有一个 .archive/index.json）。
            if entries:
                self._write_archive_index(entries)
            return entries

        names = self._archive_dir_names()
        alive: list[ArchivedSession] = []
        known: set[str] = set()
        for entry in entries:
            try:
                real = self.resolve_archived_id(entry.id, names=names)
            except ValueError:
                # 索引被手改出脏 id：不投影（也无法寻址）
                log.warning(f"Archive index holds an invalid session id: {entry.id!r}")
                continue
            if real is None or real in known:
                # 目录已消失 → 剔除；同一目录的第二条（手改索引 / 历史窗口留下的
                # 重复条目）→ 同样剔除（按**磁盘真名**判重，别名也算同一条）。
                continue
            # 投影用磁盘真名：索引被写成大小写 / Unicode 变体时不展示"假 id"
            # （查找本来就能归一，这里只是让展示口径也统一）。
            alive.append(
                entry if entry.id == real else entry.model_copy(update={"id": real})
            )
            known.add(real)

        adopted = self._adopt_untracked_entries(known)
        if adopted or len(alive) != len(entries):
            if len(alive) != len(entries):
                log.info(
                    f"Archive index: dropped {len(entries) - len(alive)} stale entry(ies)"
                )
            self._write_archive_index(alive + adopted)
        return alive + adopted

    def _adopt_untracked_entries(self, known: set[str]) -> list[ArchivedSession]:
        """（内部）收编归档区里索引未登记的目录（按已知真名去重；只读）。"""
        return self._scan_archive_entries(skip=known, adopt=True)

    def _has_session_content(
        self, session_dir: Path, metadata: SessionMetadata | None
    ) -> bool:
        """归档准入、归档索引重建和列表候选共用此判据。

        history 认两种形态（plain / ``.gz``），但只认两个精确名字——``.tmp``
        不算内容（见 ``_history_file``）。
        """
        if metadata is not None and (metadata.session_name or metadata.tags):
            return True
        return _history_file(session_dir) is not None

    # ── 归档索引（内部）───────────────────────

    def _read_archive_index(self) -> list[ArchivedSession] | None:
        """读索引；文件不存在 → None（= 需要重建）；整份不可解析 → None + WARN。

        单条条目损坏逐条丢弃（不让一条坏记录打挂整个归档列表）。
        """
        path = self._archive_index_path()
        if not path.exists():
            return None
        try:
            data = json.loads(path.read_text(encoding="utf-8"))
        except Exception as e:
            log.warning(f"Corrupted archive index at {path}: {e}; rebuilding")
            return None
        if not isinstance(data, dict) or not isinstance(data.get("sessions"), list):
            log.warning(f"Malformed archive index at {path}; rebuilding")
            return None
        entries: list[ArchivedSession] = []
        for raw in data["sessions"]:
            try:
                entries.append(ArchivedSession.model_validate(raw))
            except Exception:
                continue
        return entries

    def _write_archive_index(self, entries: list[ArchivedSession]) -> None:
        """落盘索引（原子写）；失败只 WARN——目录是事实源，索引可由重建恢复。"""
        payload = {"sessions": [e.model_dump(exclude_none=True) for e in entries]}
        try:
            self._archive_index_path().parent.mkdir(parents=True, exist_ok=True)
            atomic_write_json(self._archive_index_path(), payload)
        except OSError as e:
            log.warning(f"Failed to write archive index: {e}")

    def _upsert_archive_index(self, entry: ArchivedSession) -> None:
        """登记一条归档条目（同 id 替换）；索引不可读时先重建再写入。"""
        if self._deferred_index is not None:
            self._deferred_index.append(("upsert", entry.id, entry))
            return
        current = self._read_archive_index()
        if current is None:
            current = self._scan_archive_entries()
        self._write_archive_index([e for e in current if e.id != entry.id] + [entry])

    def _remove_from_archive_index(self, session_id: str) -> None:
        """删除一条归档条目（条目不存在为 no-op）。"""
        if self._deferred_index is not None:
            self._deferred_index.append(("remove", session_id, None))
            return
        current = self._read_archive_index()
        if current is None:
            return
        pruned = [e for e in current if e.id != session_id]
        if len(pruned) != len(current):
            self._write_archive_index(pruned)

    def _scan_archive_entries(
        self, *, skip: Collection[str] = (), adopt: bool = False
    ) -> list[ArchivedSession]:
        """从归档目录反推条目（重建素材 / 收编未登记目录；只读，不写索引）。

        ``skip`` 是已由索引登记的真名集合（收编路径跳过它们）；``adopt=True`` 时
        为每条新收编的目录多打一行日志。两条路径必须共用同一套"目录 → 条目"判据
        （含 ``_has_session_content``）：判据不同就是同一个盘上"两次列表结果不一样"。

        ``archived_at`` 留空：重建不知道当时的归档时刻，不回填、不发明数字。
        """
        root = self._archive_root()
        if not root.is_dir():
            return []
        entries: list[ArchivedSession] = []
        for session_dir in root.iterdir():
            if not session_dir.is_dir() or not is_valid_session_id(session_dir.name):
                continue
            if session_dir.name in skip:
                continue
            metadata = self._load_metadata_at(session_dir, session_dir.name)
            if not self._has_session_content(session_dir, metadata):
                continue
            if adopt:
                log.info(f"Archive index: adopting untracked dir '{session_dir.name}'")
            entries.append(
                self._archive_entry_at(
                    session_dir.name, session_dir, archived_at=None, metadata=metadata
                )
            )
        return entries

    def _archive_entry_at(
        self,
        session_id: str,
        session_dir: Path,
        *,
        archived_at: str | None,
        metadata: SessionMetadata | None = None,
    ) -> ArchivedSession:
        """归档条目 = 归档时刻的事实快照（metadata + 标题回退）。"""
        if metadata is None:
            metadata = self._load_metadata_at(session_dir, session_id)
        metadata = metadata or SessionMetadata()
        return ArchivedSession(
            id=session_id,
            name=metadata.session_name or self._first_user_message_at(session_dir),
            workspace=metadata.workspace,
            template_name=metadata.template_name,
            last_interaction=metadata.last_interaction,
            archived_at=archived_at,
            tags=list(metadata.tags or []),
            model_id=metadata.model_id,
            model_name=metadata.model_name,
            provider_name=metadata.provider_name,
        )
