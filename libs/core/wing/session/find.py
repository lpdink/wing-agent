# wing/session/find.py — 会话内容检索（按行扫 history.jsonl 的字节层子串匹配）

"""按内容找回会话：扫 live 区 ``history.jsonl`` 的**原始字节**，只解析命中的那一行。

口径（唯一实现处，端点与单测都读这里）：

- **按行迭代**（``readline`` 语义）：needle 不可能横跨读边界（没有"块"），命中行
  天然是完整的一行 JSON 记录——不需要重叠窗口、不需要跨块拼行。
- **字节层子串匹配**：``bytes.lower()`` 只折叠 **ASCII A–Z**（``É``/``é`` 这类
  非 ASCII 大小写**不**折叠；中文没有大小写，不受影响）。不是正则、不做分词：
  ``find`` 的语义要可预测，正则留给 ``Grep``。
- **只解析命中行**：把整份历史 parse 成模型会把 200 ms 变成几秒。
- **倒序扫描**（会话 id 倒序 = 时间倒序，见 :func:`scan_order`）：``MAX_MATCHES``
  早停砍掉的是**最旧**的尾巴，保住的是最近的会话。
- ``MAX_LINE_BYTES`` 是防御性上界（本机语料最长行 144,687 B，留 58× 余量）：超限的
  行跳过并计入 ``skipped_lines``（不静默丢）。
- **事件回声不算命中**：``role="event"`` 的记录（今天只有 ``user_message_accepted``）
  是消息正文的落盘副本，不是独立的一条正文——同一个词出现一次不该被数两次，也不该让
  "最新命中记录"显示成 ``event``。

本模块只管"怎么扫"（纯函数 + 一个字节源回调）；字节从哪来（``<root>/<sid>/
history.jsonl``）归存储层（``SessionStore.open_history``），会话名字 / 状态归会话层。
"""

from __future__ import annotations

import json
from collections.abc import Callable, Iterable, Iterator, Mapping, Sequence
from dataclasses import dataclass
from time import perf_counter
from typing import Any, BinaryIO

from wing.common.logger import log

#: 检索词的长度上限（字符）。再长就不像"找一个词"，而且会把逐行 ``lower()`` 的
#: 成本推向整份语料。
MAX_QUERY_CHARS = 256

#: 命中记录条数的封顶（够识别"这是常见词"就停手）。**扫描顺序是倒序**，所以停掉的
#: 是最旧的尾巴，不是最近的会话。
MAX_MATCHES = 5000

#: 单行上界（字节，含换行）。超过的行跳过并计入 ``skipped_lines``——这是防御，
#: 不是常态（实测语料最长行 144,687 B）。
MAX_LINE_BYTES = 8 * 1024 * 1024

#: 片段半径：命中处前后各这么多字符。
SNIPPET_RADIUS = 40

#: 丢弃超长行剩余部分时的分块大小（只为不吃进内存，值本身没有语义）。
_DISCARD_CHUNK = 1 << 20

#: 事件记录的 role（消息正文的落盘回声，不参与命中聚合——见模块 docstring）。
_EVENT_ROLE = "event"


def scan_order(session_ids: Iterable[str]) -> list[str]:
    """扫描顺序：**会话从新到旧**（id 倒序）。

    默认 id 形态 ``YYYYMMDD-HHMMSS-<8hex>`` 的字典序 == 时间序（本机 300/300 实测），
    所以倒序即新→旧：``MAX_MATCHES`` 早停砍掉的是**最旧**的尾巴——正序早停只扫到最老
    的那批，而用户搜常见词要的恰恰是最近的会话。自带 id 的会话没有时间前缀可解，
    按字典序参与（命中行仍按记录自身的 ``ts`` 排序）。
    """
    return sorted(session_ids, reverse=True)


@dataclass
class SessionMatch:
    """一个命中会话的聚合行（扫描期的原始形态：名字 / 状态由会话层补）。"""

    session_id: str
    ts: str = ""
    role: str = ""
    count: int = 0
    snippet: str = ""


@dataclass(frozen=True)
class FindScan:
    """扫描的账（响应的 ``scanned``）：让人一眼看出"扫了什么 / 停在哪"。

    计数口径（三个不变量）：
    ``sessions`` = **完整扫过**的会话数；``sessions_total`` = 枚举到的会话总数；
    ``unreadable`` = 打不开 / 读不完的（权限 / IO 故障，日志有 warning）。
    ``truncated`` ⇒ ``sessions < sessions_total``；``sessions + unreadable ≤
    sessions_total``。
    """

    sessions: int
    sessions_total: int
    matches: int
    matched_sessions: int
    skipped_lines: int
    unreadable: int
    bytes: int
    elapsed_ms: int


@dataclass(frozen=True)
class FindOutcome:
    """一次扫描的结论。``matches`` 是**全部**命中会话（已按最新命中 ``ts`` 倒序），
    截到 ``limit`` 是调用方的事（``matched_sessions`` 才说得清被截了多少）。"""

    truncated: bool
    scan: FindScan
    matches: list[SessionMatch]


def iter_bounded_lines(stream: BinaryIO, max_line_bytes: int) -> Iterator[bytes | None]:
    """按行产出 ``stream`` 的原始字节；超 ``max_line_bytes`` 的行产出 ``None``（跳过）。

    行边界由 ``readline`` 语义保证（不切行，读缓冲多大都一样）。上界同时限制了单个
    超长行能被物化的字节数：先读 ``max_line_bytes + 1`` 字节，超限就把这一行的剩余
    部分分块丢弃——一条 1 GB 的坏行不会把 1 GB 吃进内存。
    """
    while True:
        line = stream.readline(max_line_bytes + 1)
        if not line:
            return
        if len(line) > max_line_bytes:
            while line and not line.endswith(b"\n"):
                line = stream.readline(_DISCARD_CHUNK)
            yield None
            continue
        yield line


def record_text(record: Mapping[str, Any]) -> str:
    """一条记录里参与「片段」的正文。

    user / tool / event 是 ``content``；assistant 的 ``content`` 是派生字段、落盘不写
    （``store.records.canonical_record``），正文在 ``content_blocks`` 的 text / thinking
    块里。工具调用的结构化载荷（``tool_use.input``）不参与——片段只服务"认出这是哪个
    会话"，不是全文检索。
    """
    content = record.get("content")
    if isinstance(content, str) and content:
        return content
    blocks = record.get("content_blocks")
    if not isinstance(blocks, list):
        return ""
    parts: list[str] = []
    for block in blocks:
        if not isinstance(block, Mapping):
            continue
        for key in ("text", "thinking"):
            value = block.get(key)
            if isinstance(value, str) and value:
                parts.append(value)
    return " ".join(parts)


def snippet_around(text: str, needle: str) -> str:
    """命中处前后各 :data:`SNIPPET_RADIUS` 个字符（换行折成空格）。

    位置按**ASCII 折叠**找（与字节层同一口径）：先试逐字的 ``str.find``（绝大多数
    查询就是原样粘贴的词，零额外分配），不中才在 UTF-8 字节上 ``lower()`` 再找一次
    ——那一步是 C 级的。这段是命中路径上最热的函数：常见词（数千条命中）里它一度
    占了整轮扫描的 2/3，逐字符折叠（``str.translate``）+ 在整条正文上折换行是罪魁。

    命中的是结构化载荷而不是正文（或正文里找不到这个词）时退回正文开头
    :data:`SNIPPET_RADIUS` × 2 个字符——片段是"认会话"的素材，不是命中证明（命中由
    字节层负责）。换行折叠只在**窗口**（≤ 80 字符）上做，不在整条正文上做。
    """
    position = text.find(needle)
    if position < 0:
        raw = text.encode("utf-8", "replace")
        offset = raw.lower().find(needle.encode("utf-8").lower())
        if offset >= 0:
            position = len(raw[:offset].decode("utf-8", "ignore"))
    if position < 0:
        return _fold(text[: SNIPPET_RADIUS * 2]).strip()
    start = max(0, position - SNIPPET_RADIUS)
    end = position + len(needle) + SNIPPET_RADIUS
    return _fold(text[start:end]).strip()


def _fold(window: str) -> str:
    """窗口里的换行折成空格（窗口只有 ~80 字符，折它是免费的）。"""
    return window.replace("\r\n", " ").replace("\n", " ").replace("\r", " ")


def _record_ts(record: Mapping[str, Any]) -> str:
    """记录的 ``ts``（写盘时钉的那一个）；缺席时退回 ``created_at``。"""
    value = record.get("ts") or record.get("created_at")
    return value if isinstance(value, str) else ""


def _record_role(record: Mapping[str, Any]) -> str:
    value = record.get("role")
    return value if isinstance(value, str) else ""


def _parse_line(line: bytes) -> dict[str, Any] | None:
    """解析命中行——**只在命中之后**调用（整份历史 parse 会慢一个量级）。"""
    try:
        record = json.loads(line)
    except (ValueError, UnicodeDecodeError):
        return None
    return record if isinstance(record, dict) else None


def scan_sessions(
    session_ids: Sequence[str],
    open_history: Callable[[str], BinaryIO],
    query: str,
    *,
    max_matches: int = MAX_MATCHES,
    max_line_bytes: int = MAX_LINE_BYTES,
) -> FindOutcome:
    """按 ``session_ids`` 的顺序扫历史，返回聚合后的命中会话（按最新命中 ``ts`` 倒序）。

    ``open_history`` 是**存储侧读口**（:meth:`wing.store.base.SessionStore.open_history`）：
    字节从哪来归存储层管，本模块只管"怎么扫"。

    命中但不合解析的行（截断的尾行 / 非 dict）与事件回声记录（``role="event"``）
    不计命中、不产生会话行——它们不是独立的正文。

    **撞上限的那一份会话整份丢弃**：记录是按写入序（旧→新）读的，撞上限意味着我们
    只读了它的**旧半场**——把它报出来就是「把最旧的命中当成最新命中」。宁可少一行
    （`truncated` 会说明），也不给一条看起来正经的错行。同理，读不动（权限 / IO 错误）
    的会话整份丢弃并计入 `unreadable` + 一条 warning（失败可见性）；枚举后被归档 /
    删除（`FileNotFoundError`）是竞态，既不计数也不告警。
    """
    needle = query.encode("utf-8").lower()
    started = perf_counter()
    per_session: dict[str, SessionMatch] = {}
    scanned = total_bytes = matches = skipped_lines = unreadable = 0
    truncated = False

    for session_id in session_ids:
        capped = False
        try:
            with open_history(session_id) as stream:
                for line in iter_bounded_lines(stream, max_line_bytes):
                    if line is None:
                        skipped_lines += 1
                        continue
                    total_bytes += len(line)
                    if needle not in line.lower():
                        continue
                    record = _parse_line(line)
                    if record is None:
                        continue
                    # 事件回声（`user_message_accepted` 等）是消息正文的副本：
                    # 它不该把一次出现数成两次，也不该顶掉真正的那条消息。
                    role = _record_role(record)
                    if role == _EVENT_ROLE:
                        continue
                    matches += 1
                    row = per_session.get(session_id)
                    if row is None:
                        row = per_session[session_id] = SessionMatch(session_id)
                    row.count += 1
                    ts = _record_ts(record)
                    # 同刻后者胜：文件按写入序，同一条链上靠后的记录更新。
                    if ts >= row.ts:
                        row.ts = ts
                        row.role = role
                        row.snippet = snippet_around(record_text(record), query)
                    if matches >= max_matches:
                        capped = True
                        break
        except FileNotFoundError:
            # 枚举与打开之间被归档 / 删除：竞态，不是故障，也不产生会话行。
            continue
        except OSError as exc:
            # 读不动（权限 / IO 故障）：整份丢弃 + 计数 + 告警，不静默（失败可见性）。
            unreadable += 1
            per_session.pop(session_id, None)
            log.warning(f"session find: cannot read history of {session_id!r}: {exc}")
            continue
        if capped:
            # 这一份只读了旧半场：代表行（最新命中的 ts / snippet）会是错的，整份丢。
            per_session.pop(session_id, None)
            truncated = True
            break
        scanned += 1

    elapsed_ms = int(round((perf_counter() - started) * 1000))
    matches_sorted = sorted(per_session.values(), key=lambda row: row.ts, reverse=True)
    return FindOutcome(
        truncated=truncated,
        scan=FindScan(
            sessions=scanned,
            sessions_total=len(session_ids),
            matches=matches,
            matched_sessions=len(matches_sorted),
            skipped_lines=skipped_lines,
            unreadable=unreadable,
            bytes=total_bytes,
            elapsed_ms=elapsed_ms,
        ),
        matches=matches_sorted,
    )
