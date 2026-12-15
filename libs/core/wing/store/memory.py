"""
wing/store/memory.py — 内存后端（不落盘）。

进程级存储：重启即消失，这是语义而非缺陷。
支撑"session 不落盘、仅本次会话期间有效"的场景。
"""

from __future__ import annotations

import io
import json
import threading
from typing import Any, BinaryIO, Iterator

from wing.common.utils import validate_session_id
from wing.store.base import MessageLog, SessionStore
from wing.store.models import FileRef, SessionMetadata, SessionSummary
from wing.store.names import (
    disambiguated_file_name,
    validate_file_name,
    validate_media_content,
    validate_media_id,
)
from wing.store.records import first_user_title


class MemoryMessageLog(MessageLog):
    """进程内消息日志：list 存记录，dict 存 aux。"""

    def __init__(self) -> None:
        self._records: list[dict[str, Any]] = []
        self._aux: dict[str, dict[str, Any]] = {}

    def iter_all(self) -> Iterator[dict[str, Any]]:
        yield from self._records

    def append(self, records: list[dict[str, Any]]) -> None:
        self._records.extend(records)

    def read_aux(self, key: str) -> dict[str, Any] | None:
        return self._aux.get(key)

    def write_aux(self, key: str, data: dict[str, Any]) -> None:
        self._aux[key] = data

    def delete_aux(self, key: str) -> None:
        self._aux.pop(key, None)


class MemorySessionStore(SessionStore):
    """进程内 session 存储。"""

    name = "memory"
    durable = False
    """非持久：逐出等于数据销毁（SessionManager 逐出判定据此跳过）。"""

    def __init__(self) -> None:
        self._metadata: dict[str, SessionMetadata] = {}
        self._logs: dict[str, MemoryMessageLog] = {}
        self._media: dict[str, dict[str, bytes]] = {}
        """媒体对象：per-session 键空间（``dict[session_id][media_id]``）。

        与 file 后端同语义——媒体是**会话私有**资产，两个会话互不可见（自包含）。
        durable=False 决定它不跨进程。"""
        self._files: dict[str, dict[str, bytes]] = {}
        """用户文件：per-session 键空间（``dict[session_id][落盘名]``），语义同媒体
        （含同名异字节的 ``-N`` 后缀），只是没有本地路径（``FileRef.path`` 恒 None）。"""
        # 与 file 后端同款：路由在线程池里调用 write_file，"扫描 + 写"必须互斥
        # （dict 的 check-then-set 不是原子的，两个同名上传会互相覆盖）。
        self._file_lock = threading.Lock()

    # ── metadata ──────────────────────────────

    def load_metadata(self, session_id: str) -> SessionMetadata | None:
        validate_session_id(session_id)
        meta = self._metadata.get(session_id)
        return meta.model_copy() if meta is not None else None

    def save_metadata(self, session_id: str, metadata: SessionMetadata) -> None:
        validate_session_id(session_id)
        # 空数据 + 无现存记录 = 不创造空记录（与 file 后端"首次写入前不存在"
        # 语义一致）；有现存记录则照写——"清空"必须可持久化。
        if (
            not metadata.model_dump(exclude_none=True)
            and session_id not in self._metadata
        ):
            return
        self._metadata[session_id] = metadata.model_copy()

    # ── log ───────────────────────────────────

    def open_log(self, session_id: str) -> MemoryMessageLog:
        validate_session_id(session_id)
        message_log = self._logs.get(session_id)
        if message_log is None:
            message_log = MemoryMessageLog()
            self._logs[session_id] = message_log
        return message_log

    # ── 媒体字节（内容寻址，session 私有）─────────

    def _media_bucket(self, session_id: str) -> dict[str, bytes]:
        """该会话的媒体桶（只读视图；键空间按会话隔离）。"""
        validate_session_id(session_id)
        return self._media.get(session_id, {})

    def write_media(self, session_id: str, media_id: str, data: bytes) -> None:
        """写入媒体字节（幂等：内容寻址下同名即同内容，首写即终值）。

        首写路径校验 id 与字节一致（内容寻址完整性）。
        """
        validate_session_id(session_id)
        validate_media_id(media_id)
        bucket = self._media.get(session_id)
        if bucket is not None and media_id in bucket:
            return
        validate_media_content(media_id, data)
        self._media.setdefault(session_id, {})[media_id] = data

    def read_media(self, session_id: str, media_id: str) -> bytes | None:
        validate_media_id(media_id)
        return self._media_bucket(session_id).get(media_id)

    def media_exists(self, session_id: str, media_id: str) -> bool:
        validate_media_id(media_id)
        return media_id in self._media_bucket(session_id)

    def media_path(self, session_id: str, media_id: str) -> str | None:
        """内存后端没有本地文件——恒 None（消费方降级为"不带路径"的占位文本）。"""
        validate_media_id(media_id)
        self._media_bucket(session_id)
        return None

    # ── 用户文件（按名寻址，session 私有）─────────

    def write_file(self, session_id: str, filename: str, data: bytes) -> FileRef:
        """把用户文件写进该会话的内存文件桶（同名同字节幂等、异字节递增后缀）。

        与 file 后端同语义（候选名逐个比字节），只是没有路径可言：``FileRef.path``
        恒 None——字节读不到文件系统（agent 拿不到可 Read 的路径），如实降级。
        桶在**首次真正落定**时才创建：拒绝路径（名字 / 候选名超长）不留下空条目。
        """
        validate_session_id(session_id)
        safe = validate_file_name(filename)
        with self._file_lock:
            bucket = self._files.get(session_id)
            candidate = safe
            index = 2
            while True:
                existing = None if bucket is None else bucket.get(candidate)
                if existing is None:
                    if bucket is None:
                        bucket = self._files.setdefault(session_id, {})
                    bucket[candidate] = data
                    return FileRef(name=candidate, path=None, bytes=len(data))
                if existing == data:
                    return FileRef(name=candidate, path=None, bytes=len(data))
                candidate = disambiguated_file_name(safe, index)
                index += 1

    # ── 历史原文（内容检索）──────────────────────

    scannable = True

    def _has_records(self, session_id: str) -> bool:
        message_log = self._logs.get(session_id)
        return (
            message_log is not None and next(message_log.iter_all(), None) is not None
        )

    def iter_history_ids(self) -> Iterator[str]:
        """有历史记录的内存会话（空壳会话对内容检索没有意义）。"""
        for session_id in self._logs:
            if self._has_records(session_id):
                yield session_id

    def has_history(self, session_id: str) -> bool:
        """该会话在内存里有历史可扫（内容检索的判据：与 file 后端的「在盘即算」同一个意思）。"""
        validate_session_id(session_id)
        return self._has_records(session_id)

    def open_history(self, session_id: str) -> BinaryIO:
        """把内存里的记录按**落盘形态**串成字节流——内存后端没有文件可扫。

        内容检索只认字节（子串匹配 + 只解析命中行），所以这里现造一份流：每行一条
        ``json.dumps(..., ensure_ascii=False)``，与 file 后端落盘的行同形（同一个
        ``append`` 契约的产物）。代价是这一份历史的临时拷贝——内存后端的会话本来就
        不落盘、活不过重启，这个量级与它的生命周期相称。
        """
        validate_session_id(session_id)
        message_log = self._logs.get(session_id)
        if message_log is None:
            raise FileNotFoundError(session_id)
        payload = b"".join(
            json.dumps(record, ensure_ascii=False).encode("utf-8") + b"\n"
            for record in message_log.iter_all()
        )
        return io.BytesIO(payload)

    # ── 查询 ──────────────────────────────────

    def exists(self, session_id: str) -> bool:
        """精确判断 session 是否存在。id 不合规即 ValueError（同 file 后端）。

        判据与文件后端一致：有 metadata 或已写入消息。
        """
        validate_session_id(session_id)
        if session_id in self._metadata:
            return True
        message_log = self._logs.get(session_id)
        return (
            message_log is not None and next(message_log.iter_all(), None) is not None
        )

    def resolve_stored_id(self, session_id: str) -> str | None:
        """键即请求值：进程内字典没有文件系统别名问题（大小写/归一化都逐字区分）。

        判据比 ``exists`` 宽——只要键已有痕迹（metadata 或日志句柄）就返回，
        与 file 后端"目录存在即算"的口径一致。
        """
        validate_session_id(session_id)
        if session_id in self._metadata or session_id in self._logs:
            return session_id
        return None

    def claim_session_id(self, session_id: str) -> str:
        """认领键 = 请求值本身（内存字典没有别名，不存在"两个名字一个键"）。"""
        return validate_session_id(session_id)

    def iter_session_ids(self) -> Iterator[str]:
        for session_id in self._metadata.keys() | self._logs.keys():
            if self.exists(session_id):
                yield session_id

    def list_summaries(self) -> list[SessionSummary]:
        """列举带标题、标签或历史的会话摘要。"""
        return [
            summary
            for session_id in self._metadata.keys() | self._logs.keys()
            if (summary := self.read_summary(session_id)) is not None
        ]

    def read_summary(self, session_id: str) -> SessionSummary | None:
        metadata = self.load_metadata(session_id) or SessionMetadata()
        message_log = self._logs.get(session_id)
        has_records = (
            message_log is not None and next(message_log.iter_all(), None) is not None
        )
        if not (has_records or metadata.tags or metadata.session_name):
            return None
        return SessionSummary(
            id=session_id,
            metadata=metadata,
            first_user_message=(
                first_user_title(message_log.iter_all())
                if metadata.session_name is None and message_log is not None
                else None
            ),
        )
