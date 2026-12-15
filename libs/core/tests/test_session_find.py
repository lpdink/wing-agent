"""会话内容检索（`GET /api/session/find` + `wing.session.find`）的语义。

被守的东西：

- **按行迭代**：needle 落在读边界上照样命中（`buffering=8` 逼 readline 跨块拼行）；
  `readline` 语义保证不切行——这条钉子就是「分块读漏命中」那类 bug 的正面防线。
- **只解析命中行**：`json.loads` 的调用次数 == 命中行数（整份历史 parse 会把
  200 ms 变成几秒）。
- **匹配是字面子串 + ASCII 大小写不敏感**：非 ASCII 大小写（É/é）不折叠，中文
  原样命中。不是正则。
- **倒序扫描 + 命中封顶**：`truncated` 砍掉的是**最旧**的尾巴；`limit` 只截返回行
  （`scanned.matched_sessions > len(hits)`），两种截断分得开。
- **零水合**：`status` 只从内存里现存的会话取、不在内存 → `inactive`；扫完之后
  `sm._sessions` 里仍然不含它。
- **`?session=` 的磁盘存在性判据**：盘上有这份历史就 200（哪怕已逐出、不在内存）；
  没有就是 404；归档命中是可行动的 `SessionArchivedError`。
"""

from __future__ import annotations

import asyncio
import json
from collections.abc import Iterator, Mapping, Sequence
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest
from fastapi import FastAPI, HTTPException
from fastapi.testclient import TestClient

from wing.gateway.routes import session as session_routes
from wing.gateway.routes.session import router as session_router
from wing.session import SessionArchivedError, SessionManager
from wing.session import find as find_mod
from wing.session.find import scan_order, scan_sessions
from wing.store import FileSessionStore, MemorySessionStore

pytestmark = pytest.mark.usefixtures("cleanup_event_bus")

SID = "20260101-000000-aaaaaaaa"
NEWEST = "20260103-000000-cccccccc"
OLDER = "20260101-000000-aaaaaaaa"
MIDDLE = "20260102-000000-bbbbbbbb"
TS = "2026-01-01T00:00:00.000001"


# ── 构造与读口 ────────────────────────────────────────────────────────────


def _write_history(
    root: Path, session_id: str, records: Sequence[Mapping[str, Any]]
) -> Path:
    """把若干记录写成一条 ``history.jsonl``（UTF-8 原样中文，与落盘形态一致）。"""
    directory = root / session_id
    directory.mkdir(parents=True, exist_ok=True)
    path = directory / "history.jsonl"
    with open(path, "w", encoding="utf-8") as stream:
        for record in records:
            stream.write(json.dumps(record, ensure_ascii=False) + "\n")
    return path


def _opener(paths: Mapping[str, Path]):
    """按 session id 取文件的字节源（默认缓冲，与生产同一形态）。"""

    def open_history(session_id: str):
        return open(paths[session_id], "rb")

    return open_history


def _manager(tmp_path: Path) -> tuple[SessionManager, Path]:
    root = tmp_path / "sessions"
    return SessionManager({"file": FileSessionStore(root)}), root


# ── 扫描口径 ──────────────────────────────────────────────────────────────


def test_needle_across_a_read_buffer_boundary_still_hits(tmp_path: Path) -> None:
    """needle 起始偏移压在 1024 的读边界上，`buffering=8` 逼 readline 跨块拼行。

    按块 `find` 的实现会在这里整条漏掉（needle 横跨两个块）；按行迭代命中 1 次。
    """
    needle = "NEEDLE-9f2c"
    stub = json.dumps({"role": "user", "ts": TS, "content": ""}).encode()
    offset = 1020
    pad = offset - (len(stub) - len('""'))
    line = json.dumps(
        {"role": "user", "ts": TS, "content": "a" * pad + needle + "tail"}
    ).encode()
    assert line.index(needle.encode()) == offset, "needle 必须压在 1024 边界上"
    path = tmp_path / "history.jsonl"
    path.write_bytes(line + b"\n")

    outcome = scan_sessions([SID], lambda _sid: open(path, "rb", buffering=8), needle)
    assert outcome.scan.matches == 1
    assert [match.session_id for match in outcome.matches] == [SID]
    assert outcome.matches[0].snippet == "a" * 40 + needle + "tail"


def test_only_the_matching_lines_are_parsed(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """`json.loads` 的调用次数 == 命中行数（不为了找一行把整份历史 parse）。"""
    records: list[dict[str, Any]] = [
        {"role": "user", "ts": TS, "content": f"line {index}"} for index in range(50)
    ]
    records[7] = {"role": "user", "ts": TS, "content": "a NEEDLE in line 7"}
    records[31] = {"role": "tool", "ts": TS, "content": "another NEEDLE in line 31"}
    path = _write_history(tmp_path, SID, records)

    loaded: list[bytes] = []
    real_loads = json.loads

    def counting(raw: bytes, *args: Any, **kwargs: Any) -> Any:
        loaded.append(raw)
        return real_loads(raw, *args, **kwargs)

    monkeypatch.setattr(find_mod, "json", SimpleNamespace(loads=counting))
    outcome = scan_sessions([SID], _opener({SID: path}), "NEEDLE")

    assert outcome.scan.matches == 2
    assert len(loaded) == 2, "只该解析命中的那两行"
    assert outcome.matches[0].count == 2


@pytest.mark.parametrize(
    ("query", "content", "hits"),
    [
        ("SOCKsio", "the socksio client", 1),
        ("socksio", "SOCKSO here", 0),
        ("socksio", "socksio here", 1),
        ("模型", "这个模型很好用", 1),
        # ASCII 折叠只动 A–Z：非 ASCII 大小写不折叠（É/é 各是各的）。
        ("é", "É", 0),
        ("É", "É", 1),
        ("é", "é", 1),
        # 字面子串，不是正则：`.` / `*` 都是普通字符。
        ("a.c", "abc", 0),
        ("a.c", "a.c", 1),
        ("a*", "aaa", 0),
    ],
)
def test_matching_is_a_literal_ascii_case_insensitive_substring(
    tmp_path: Path, query: str, content: str, hits: int
) -> None:
    path = _write_history(
        tmp_path, SID, [{"role": "user", "ts": TS, "content": content}]
    )
    outcome = scan_sessions([SID], _opener({SID: path}), query)
    assert outcome.scan.matches == hits


def test_the_snippet_is_a_window_around_the_hit(tmp_path: Path) -> None:
    body = "before." + "x" * 100 + "NEEDLE" + "y" * 100 + ".after"
    path = _write_history(tmp_path, SID, [{"role": "user", "ts": TS, "content": body}])
    outcome = scan_sessions([SID], _opener({SID: path}), "needle")

    snippet = outcome.matches[0].snippet
    position = body.index("NEEDLE")
    assert snippet == body[position - 40 : position + len("NEEDLE") + 40]
    assert snippet.startswith("x" * 8), "前 40 字符的窗口"
    assert snippet.endswith("y" * 8), "后 40 字符的窗口"


def test_the_snippet_folds_newlines_into_spaces(tmp_path: Path) -> None:
    body = "first line\nsecond NEEDLE line\nthird line"
    path = _write_history(tmp_path, SID, [{"role": "user", "ts": TS, "content": body}])
    outcome = scan_sessions([SID], _opener({SID: path}), "needle")

    snippet = outcome.matches[0].snippet
    assert "\n" not in snippet
    assert "second NEEDLE line" in snippet


def test_a_corrupt_or_non_dict_line_is_never_a_hit(tmp_path: Path) -> None:
    """坏行 / 非 dict 的 JSON 行不是记录：不计数，也不产生会话行。"""
    path = tmp_path / "history.jsonl"
    path.write_bytes(
        json.dumps({"role": "user", "ts": TS, "content": "NEEDLE ok"}).encode() + b"\n"
        b"not json at all NEEDLE\n"
        b'["NEEDLE", "a list is not a record"]\n'
    )
    outcome = scan_sessions([SID], lambda _sid: open(path, "rb"), "NEEDLE")
    assert outcome.scan.matches == 1
    assert outcome.matches[0].count == 1


def test_malformed_content_blocks_degrade_to_an_empty_snippet(tmp_path: Path) -> None:
    """`content_blocks` 不是块数组（坏数据）不该把整轮扫描打挂。"""
    path = _write_history(
        tmp_path,
        SID,
        [
            {"role": "assistant", "ts": TS, "content_blocks": "NEEDLE"},
            {"role": "assistant", "ts": TS, "content_blocks": ["NEEDLE plain string"]},
        ],
    )
    outcome = scan_sessions([SID], _opener({SID: path}), "NEEDLE")
    assert outcome.scan.matches == 2, "两行都命中了（字节层），只是没有正文可摘"
    assert outcome.matches[0].snippet == ""


def test_an_assistant_hit_snippets_its_text_block(tmp_path: Path) -> None:
    """assistant 的正文在 `content_blocks`（`content` 是派生字段、落盘不写）。"""
    path = _write_history(
        tmp_path,
        SID,
        [
            {
                "role": "assistant",
                "ts": TS,
                "content_blocks": [
                    {"type": "thinking", "thinking": "pondering"},
                    {"type": "text", "text": "the socksio retry logic"},
                ],
            }
        ],
    )
    outcome = scan_sessions([SID], _opener({SID: path}), "socksio")
    assert outcome.matches[0].role == "assistant"
    assert "socksio" in outcome.matches[0].snippet


def test_a_hit_outside_the_text_falls_back_to_the_record_head(tmp_path: Path) -> None:
    """命中在结构化载荷里（工具参数）→ 片段退回正文开头，而不是把 JSON 吐给用户。"""
    path = _write_history(
        tmp_path,
        SID,
        [
            {
                "role": "assistant",
                "ts": TS,
                "content_blocks": [
                    {"type": "text", "text": "I will run the command now."},
                    {
                        "type": "tool_use",
                        "id": "call-1",
                        "name": "Bash",
                        "input": {"command": "grep NEEDLE file"},
                    },
                ],
            }
        ],
    )
    outcome = scan_sessions([SID], _opener({SID: path}), "NEEDLE")
    assert outcome.scan.matches == 1
    assert outcome.matches[0].snippet == "I will run the command now."


def test_event_echoes_are_not_counted_as_separate_hits(tmp_path: Path) -> None:
    """`user_message_accepted` 是 user 正文的落盘回声：同一次出现不该被数两次。"""
    path = _write_history(
        tmp_path,
        SID,
        [
            {"role": "user", "ts": "2026-01-01T00:00:01", "content": "a NEEDLE here"},
            {
                "role": "event",
                "type": "user_message_accepted",
                "ts": "2026-01-01T00:00:01.000001",
                "content": "a NEEDLE here",
            },
        ],
    )
    outcome = scan_sessions([SID], _opener({SID: path}), "NEEDLE")
    assert outcome.scan.matches == 1, "回声不计数"
    row = outcome.matches[0]
    assert row.count == 1
    assert row.role == "user", "代表这条会话的是消息本身，不是回声"
    assert row.ts == "2026-01-01T00:00:01"


def test_fact_events_with_their_own_text_still_count(tmp_path: Path) -> None:
    """`error` / `diff_content` / `ask*` 这些落盘事件带**独有正文**，照常算命中。

    只排除 `user_message_accepted`（user 正文的逐字副本）——一刀切排除 `role="event"`
    会让 Edit 的 diff 上下文、工具报错、提问与答复永远搜不到。
    """
    path = _write_history(
        tmp_path,
        SID,
        [
            {
                "role": "event",
                "type": "error",
                "ts": "2026-01-01T00:00:01",
                "message": "provider said NEEDLE",
                "detail": "trace",
            },
            {
                "role": "event",
                "type": "diff_content",
                "ts": "2026-01-01T00:00:02",
                "path": "/tmp/x.py",
                "old_text": "old line",
                "new_text": "the NEEDLE line",
                "new_start_line": 1,
            },
            {
                "role": "event",
                "type": "ask_settled",
                "ts": "2026-01-01T00:00:03",
                "questions": ["not a mapping", {"id": "q1", "question": "run NEEDLE?"}],
                "answer": "yes",
            },
        ],
    )
    outcome = scan_sessions([SID], _opener({SID: path}), "NEEDLE")

    assert outcome.scan.matches == 3
    row = outcome.matches[0]
    assert row.count == 3
    assert row.role == "event"
    assert "run NEEDLE?" in row.snippet, row.snippet
    assert row.ts == "2026-01-01T00:00:03"


def test_a_diff_event_snippets_its_new_text(tmp_path: Path) -> None:
    path = _write_history(
        tmp_path,
        SID,
        [
            {
                "role": "event",
                "type": "diff_content",
                "ts": TS,
                "path": "/tmp/x.py",
                "new_text": "def f():\n    return NEEDLE\n",
                "new_start_line": 1,
            }
        ],
    )
    outcome = scan_sessions([SID], _opener({SID: path}), "NEEDLE")
    assert "return NEEDLE" in outcome.matches[0].snippet


def test_the_echo_of_a_user_message_is_the_only_thing_excluded(tmp_path: Path) -> None:
    """`user_message_accepted` 逐字复制 user 正文 → 排除；别的 event 照算。"""
    path = _write_history(
        tmp_path,
        SID,
        [
            {"role": "user", "ts": "2026-01-01T00:00:01", "content": "NEEDLE here"},
            {
                "role": "event",
                "type": "user_message_accepted",
                "ts": "2026-01-01T00:00:01.000001",
                "content": "NEEDLE here",
            },
            {
                "role": "event",
                "type": "error",
                "ts": "2026-01-01T00:00:02",
                "message": "NEEDLE",
            },
        ],
    )
    outcome = scan_sessions([SID], _opener({SID: path}), "NEEDLE")
    assert outcome.scan.matches == 2, "user 消息 + error 事件；回声不算"
    assert outcome.matches[0].count == 2


def test_the_newest_matching_record_represents_the_session(tmp_path: Path) -> None:
    """一个会话一行：ts / role / snippet 取**最新**命中，count 数全部命中。"""
    path = _write_history(
        tmp_path,
        SID,
        [
            {"role": "user", "ts": "2026-01-01T00:00:01", "content": "early NEEDLE"},
            {"role": "assistant", "ts": "2026-01-01T00:00:09", "content_blocks": []},
            {"role": "user", "ts": "2026-01-01T00:00:05", "content": "middle NEEDLE"},
        ],
    )
    outcome = scan_sessions([SID], _opener({SID: path}), "NEEDLE")
    row = outcome.matches[0]
    assert row.count == 2
    assert row.ts == "2026-01-01T00:00:05"
    assert row.role == "user"
    assert "middle NEEDLE" in row.snippet


def test_the_match_cap_stops_at_a_session_boundary(tmp_path: Path) -> None:
    """上限只在**会话边界**上生效：撞上限的那一份是完整扫完的，不是「读了半场」。

    记录是旧→新读的，半途停下会把最旧的命中当成最新命中——所以绝不半途停。
    """
    records = [{"role": "user", "ts": TS, "content": "NEEDLE"} for _ in range(2)]
    paths = {
        sid: _write_history(tmp_path, sid, records) for sid in (OLDER, MIDDLE, NEWEST)
    }
    outcome = scan_sessions(scan_order(paths), _opener(paths), "NEEDLE", max_matches=2)

    assert outcome.truncated is True
    assert outcome.scan.sessions == 1, "第一个（最新）会话扫完就撞上限，更旧的不再扫"
    assert outcome.scan.sessions_total == 3
    assert outcome.scan.sessions < outcome.scan.sessions_total
    assert outcome.scan.matches == 2
    assert [match.session_id for match in outcome.matches] == [NEWEST]
    assert outcome.matches[0].count == 2, "撞上限的那一份被完整读完：count 是真的"


def test_a_session_with_exactly_the_cap_is_a_complete_scan(tmp_path: Path) -> None:
    """命中数恰好等于上限、而会话也正好读完 → 不是截断，行照给。"""
    records = [{"role": "user", "ts": TS, "content": "NEEDLE"} for _ in range(3)]
    paths = {OLDER: _write_history(tmp_path, OLDER, records)}
    outcome = scan_sessions([OLDER], _opener(paths), "NEEDLE", max_matches=3)

    assert outcome.truncated is False, "扫完了，没有会话被漏掉"
    assert outcome.scan.sessions == outcome.scan.sessions_total == 1
    assert [match.session_id for match in outcome.matches] == [OLDER]
    assert outcome.matches[0].count == 3


def test_a_single_common_word_session_still_reports_its_row(tmp_path: Path) -> None:
    """`?session=` + 常见词不会因为上限拿到空结果：那一份会话照样被完整扫完。"""
    records = [
        {"role": "user", "ts": f"2026-01-01T00:00:{index:02d}", "content": "NEEDLE"}
        for index in range(5)
    ]
    paths = {SID: _write_history(tmp_path, SID, records)}
    outcome = scan_sessions([SID], _opener(paths), "NEEDLE", max_matches=2)

    assert outcome.truncated is False, "范围内只有这一份会话，扫完就没什么可截的"
    assert outcome.scan.sessions == 1
    (row,) = outcome.matches
    assert row.session_id == SID
    assert row.count == 5, "count 数的是全部命中，不是上限那一截"
    assert row.ts == "2026-01-01T00:00:04", "代表行是**最新**那条命中"


def test_the_capped_tail_is_the_oldest_sessions(tmp_path: Path) -> None:
    """上限落在更旧的会话上：新→旧扫，最新的两份完整保留，最旧的没被扫。"""

    def records(marker: str) -> list[dict[str, Any]]:
        return [{"role": "user", "ts": TS, "content": f"{marker} NEEDLE"}]

    paths = {
        sid: _write_history(tmp_path, sid, records(sid))
        for sid in (OLDER, MIDDLE, NEWEST)
    }
    outcome = scan_sessions(scan_order(paths), _opener(paths), "NEEDLE", max_matches=2)

    assert outcome.truncated is True
    assert outcome.scan.sessions == 2
    assert {match.session_id for match in outcome.matches} == {MIDDLE, NEWEST}
    assert all(match.count == 1 for match in outcome.matches)


def test_an_oversized_line_is_skipped_and_counted(tmp_path: Path) -> None:
    """超过行上界的行跳过并计入 `skipped_lines`（不静默丢、也不吃进内存）。"""
    path = tmp_path / "history.jsonl"
    marker = {"role": "user", "ts": TS, "content": "NEEDLE"}
    huge = {"role": "user", "ts": TS, "content": "NEEDLE" + "z" * 4096}
    path.write_text(
        "\n".join(json.dumps(record) for record in (marker, huge, marker)) + "\n",
        encoding="utf-8",
    )
    outcome = scan_sessions(
        [SID], lambda _sid: open(path, "rb"), "NEEDLE", max_line_bytes=256
    )
    assert outcome.scan.matches == 2
    assert outcome.scan.skipped_lines == 1
    assert outcome.scan.bytes == path.stat().st_size, "被跳过的行也真的读过——字节要算上"


def test_an_unreadable_history_is_dropped_and_counted(tmp_path: Path) -> None:
    """权限 / IO 故障：整份丢弃 + 计入 `unreadable`（并留一条 warning），不静默。"""
    good = _write_history(
        tmp_path, SID, [{"role": "user", "ts": TS, "content": "NEEDLE"}]
    )

    def opener(session_id: str):
        if session_id == MIDDLE:
            raise PermissionError("denied")
        return open(good, "rb")

    outcome = scan_sessions([MIDDLE, SID], opener, "NEEDLE")
    assert outcome.scan.unreadable == 1
    assert outcome.scan.sessions == 1, "读不动的那一份不算扫过"
    assert [match.session_id for match in outcome.matches] == [SID]


def test_a_history_that_vanished_mid_scan_is_a_race_not_a_failure(
    tmp_path: Path,
) -> None:
    """枚举后被归档 / 删除：竞态，不计数、不告警、不产生会话行。"""
    good = _write_history(
        tmp_path, SID, [{"role": "user", "ts": TS, "content": "NEEDLE"}]
    )

    def opener(session_id: str):
        if session_id == MIDDLE:
            raise FileNotFoundError(session_id)
        return open(good, "rb")

    outcome = scan_sessions([MIDDLE, SID], opener, "NEEDLE")
    assert outcome.scan.unreadable == 0
    assert outcome.scan.sessions == 1
    assert [match.session_id for match in outcome.matches] == [SID]


def test_a_missing_history_file_does_not_break_the_scan(tmp_path: Path) -> None:
    """会话在扫描途中被归档 / 删除：那一份算"没扫出东西"，其它的照扫。"""
    present = _write_history(
        tmp_path, SID, [{"role": "user", "ts": TS, "content": "NEEDLE"}]
    )
    paths = {SID: present, MIDDLE: tmp_path / MIDDLE / "history.jsonl"}
    outcome = scan_sessions([MIDDLE, SID], _opener(paths), "NEEDLE")
    assert outcome.scan.sessions == 1, "消失的那一份不算扫过（也不算故障）"
    assert outcome.scan.unreadable == 0
    assert [match.session_id for match in outcome.matches] == [SID]


def test_hits_are_ranked_by_newest_matching_record(tmp_path: Path) -> None:
    older = _write_history(
        tmp_path,
        OLDER,
        [{"role": "user", "ts": "2026-01-01T00:00:01", "content": "hit"}],
    )
    newer = _write_history(
        tmp_path,
        NEWEST,
        [{"role": "user", "ts": "2026-01-03T00:00:01", "content": "hit"}],
    )
    paths = {OLDER: older, NEWEST: newer}
    outcome = scan_sessions([NEWEST, OLDER], _opener(paths), "hit")
    assert [match.session_id for match in outcome.matches] == [NEWEST, OLDER]


# ── 会话层：名字 / 状态 / 截断 / 零水合 ────────────────────────────────────


def test_find_never_hydrates_the_sessions_it_scans(tmp_path: Path) -> None:
    """扫完一遍：内存里仍然没有这些会话，`status` 如实说 inactive。"""
    sm, root = _manager(tmp_path)
    _write_history(root, SID, [{"role": "user", "ts": TS, "content": "hello NEEDLE"}])

    report = sm.find_sessions("NEEDLE", limit=20)

    assert sm._sessions == {}, "只读路径不水合会话"
    hit = report["hits"][0]
    assert hit["status"] == "inactive"
    assert hit["name"] == "hello NEEDLE"


def test_the_hit_row_carries_the_session_name_and_role(tmp_path: Path) -> None:
    sm, root = _manager(tmp_path)
    _write_history(
        root,
        SID,
        [
            {"role": "user", "ts": "2026-01-01T00:00:01", "content": "first user text"},
            {
                "role": "assistant",
                "ts": "2026-01-01T00:00:02",
                "content_blocks": [{"type": "text", "text": "the NEEDLE answer"}],
            },
        ],
    )
    hit = sm.find_sessions("NEEDLE", limit=20)["hits"][0]
    assert hit["session_id"] == SID
    assert hit["name"] == "first user text"
    assert hit["role"] == "assistant"
    assert hit["ts"] == "2026-01-01T00:00:02"
    assert hit["count"] == 1


def test_a_memory_backend_session_is_searchable_too(tmp_path: Path) -> None:
    """`backend="memory"` 的会话没有落盘历史，但内存里那份照样搜得到（不是 404）。

    「只扫 `scannable` 的后端」不能变成「静默漏掉内存会话」：它们是公开可选项，
    `?session=` 更不该回一句没发生过的"session not found"。
    """
    memory = MemorySessionStore()
    memory.open_log(SID).append(
        [
            {"role": "user", "ts": TS, "content": "内存里的 NEEDLE"},
            {
                "role": "event",
                "type": "user_message_accepted",
                "ts": TS,
                "content": "内存里的 NEEDLE",
            },
        ]
    )
    sm = SessionManager(
        {"file": FileSessionStore(tmp_path / "sessions"), "memory": memory}
    )

    report = sm.find_sessions("NEEDLE", limit=20)
    assert [hit["session_id"] for hit in report["hits"]] == [SID]
    assert report["hits"][0]["count"] == 1, "回声不算命中"
    assert report["hits"][0]["name"] == "内存里的 NEEDLE"
    assert report["scanned"]["sessions"] == 1
    assert report["scanned"]["sessions_total"] == 1

    single = sm.find_sessions("NEEDLE", limit=20, session_id=SID)
    assert [hit["session_id"] for hit in single["hits"]] == [SID]


def test_a_memory_store_open_history_without_a_log_is_oserror(tmp_path: Path) -> None:
    """没有日志句柄（会话不在这个后端）→ 与 file 后端同一个信号：`OSError`。"""
    with pytest.raises(OSError):
        MemorySessionStore().open_history(SID)


def test_an_empty_memory_session_is_still_not_findable(tmp_path: Path) -> None:
    """内存后端的空壳会话（还没有任何记录）没有历史可搜 —— 仍是 404。"""
    memory = MemorySessionStore()
    memory.open_log(SID)
    sm = SessionManager(
        {"file": FileSessionStore(tmp_path / "sessions"), "memory": memory}
    )
    with pytest.raises(LookupError):
        sm.find_sessions("NEEDLE", limit=20, session_id=SID)


def test_the_limit_cuts_returned_rows_not_the_scan(tmp_path: Path) -> None:
    """两种截断分得开：`limit` 只截返回行，`matched_sessions` 说得清被截了多少。"""
    sm, root = _manager(tmp_path)
    for sid in (OLDER, MIDDLE, NEWEST):
        _write_history(root, sid, [{"role": "user", "ts": TS, "content": "NEEDLE"}])

    report = sm.find_sessions("NEEDLE", limit=1)

    assert report["truncated"] is False, "没有被命中上限中止"
    assert report["scanned"]["sessions"] == 3
    assert report["scanned"]["matched_sessions"] == 3
    assert len(report["hits"]) == 1


def test_the_scan_runs_newest_session_first(tmp_path: Path) -> None:
    sm, root = _manager(tmp_path)
    for sid in (OLDER, MIDDLE, NEWEST):
        _write_history(root, sid, [{"role": "user", "ts": TS, "content": "NEEDLE"}])

    report = sm.find_sessions("NEEDLE", limit=1, session_id=None)
    assert report["hits"][0]["session_id"] == NEWEST, (
        "同 ts 并列时倒序扫的第一个是新会话"
    )


def test_the_session_filter_searches_one_history_even_when_evicted(
    tmp_path: Path,
) -> None:
    """200 = 盘上有这份历史（哪怕会话不在内存）；范围收敛到那一个会话。"""
    sm, root = _manager(tmp_path)
    _write_history(root, OLDER, [{"role": "user", "ts": TS, "content": "NEEDLE"}])
    _write_history(root, NEWEST, [{"role": "user", "ts": TS, "content": "NEEDLE"}])

    report = sm.find_sessions("NEEDLE", limit=20, session_id=OLDER)

    assert [hit["session_id"] for hit in report["hits"]] == [OLDER]
    assert report["scanned"]["sessions_total"] == 1
    assert sm._sessions == {}


def test_an_unknown_session_filter_is_a_lookup_error(tmp_path: Path) -> None:
    sm, root = _manager(tmp_path)
    _write_history(root, SID, [{"role": "user", "ts": TS, "content": "NEEDLE"}])

    with pytest.raises(LookupError):
        sm.find_sessions("NEEDLE", limit=20, session_id="20260101-000000-ffffffff")


def test_a_session_without_history_is_not_findable(tmp_path: Path) -> None:
    """只有 metadata 的空壳会话搜不到东西——对 `--session` 来说那就是"没有这份历史"。"""
    sm, root = _manager(tmp_path)
    (root / SID).mkdir(parents=True)
    (root / SID / "metadata.json").write_text("{}", encoding="utf-8")

    with pytest.raises(LookupError):
        sm.find_sessions("NEEDLE", limit=20, session_id=SID)


def test_an_archived_session_is_the_actionable_archived_error(tmp_path: Path) -> None:
    """归档的会话不在 live 区（不搜归档）——给的是"先恢复再搜"，不是干巴巴的 404。"""
    root = tmp_path / "sessions"
    store = FileSessionStore(root)
    _write_history(root, SID, [{"role": "user", "ts": TS, "content": "NEEDLE"}])
    store.archive(SID)
    sm = SessionManager({"file": store})

    with pytest.raises(SessionArchivedError):
        sm.find_sessions("NEEDLE", limit=20, session_id=SID)


def test_an_invalid_session_id_is_a_value_error(tmp_path: Path) -> None:
    sm, _ = _manager(tmp_path)
    with pytest.raises(ValueError):
        sm.find_sessions("NEEDLE", limit=20, session_id="../escape")


def test_the_scan_reports_bytes_and_session_counts(tmp_path: Path) -> None:
    sm, root = _manager(tmp_path)
    _write_history(root, OLDER, [{"role": "user", "ts": TS, "content": "NEEDLE"}])
    (root / MIDDLE).mkdir()  # 没有 history.jsonl 的目录不参与扫描
    _write_history(root, NEWEST, [{"role": "user", "ts": TS, "content": "NEEDLE"}])

    scanned = sm.find_sessions("NEEDLE", limit=20)["scanned"]

    assert scanned["sessions"] == 2
    assert scanned["sessions_total"] == 2
    assert scanned["bytes"] > 0
    assert scanned["elapsed_ms"] >= 0
    assert scanned["skipped_lines"] == 0
    assert scanned["unreadable"] == 0


# ── 端点 ──────────────────────────────────────────────────────────────────


@pytest.fixture
def client(isolated_runtime: Any, tmp_path: Path) -> Iterator[TestClient]:
    """最小 app + 真路由 + 真 runtime（数据源就是那条读盘扫描路径）。"""
    app = FastAPI()
    app.state.server = SimpleNamespace(runtime=isolated_runtime)
    app.include_router(session_router)
    with TestClient(app) as test_client:
        yield test_client


def _seed(runtime: Any, session_id: str, *contents: str) -> None:
    """在 runtime 的 sessions 根下写一份历史（不经会话创建——测试只要字节）。"""
    store = runtime.sm._stores["file"]
    _write_history(
        store.root,
        session_id,
        [
            {"role": "user", "ts": f"2026-01-01T00:00:0{index}", "content": content}
            for index, content in enumerate(contents)
        ],
    )


def test_the_endpoint_returns_the_documented_shape(
    client: TestClient, isolated_runtime: Any
) -> None:
    _seed(isolated_runtime, SID, "hello NEEDLE world")

    response = client.get("/api/session/find", params={"q": "needle"})

    assert response.status_code == 200, response.text
    body = response.json()
    assert body["query"] == "needle", "回显的是去空白后的检索词"
    assert body["limit"] == 20
    assert body["truncated"] is False
    assert body["scanned"] == {
        "sessions": 1,
        "sessions_total": 1,
        "matches": 1,
        "matched_sessions": 1,
        "skipped_lines": 0,
        "unreadable": 0,
        "bytes": body["scanned"]["bytes"],
        "elapsed_ms": body["scanned"]["elapsed_ms"],
    }
    assert body["hits"] == [
        {
            "session_id": SID,
            "name": "hello NEEDLE world",
            "status": "inactive",
            "ts": "2026-01-01T00:00:00",
            "role": "user",
            "count": 1,
            "snippet": "hello NEEDLE world",
        }
    ]


@pytest.mark.parametrize("query", ["", "   ", "x" * (find_mod.MAX_QUERY_CHARS + 1)])
def test_a_blank_or_overlong_query_is_400(client: TestClient, query: str) -> None:
    response = client.get("/api/session/find", params={"q": query})
    assert response.status_code == 400, response.text


def test_an_invalid_session_filter_is_400(client: TestClient) -> None:
    response = client.get(
        "/api/session/find", params={"q": "x", "session": "../escape"}
    )
    assert response.status_code == 400, response.text


def test_an_unknown_session_filter_is_404(
    client: TestClient, isolated_runtime: Any
) -> None:
    _seed(isolated_runtime, SID, "hello NEEDLE")
    response = client.get(
        "/api/session/find",
        params={"q": "NEEDLE", "session": "20260101-000000-ffffffff"},
    )
    assert response.status_code == 404, response.text


def test_limit_out_of_range_is_422(client: TestClient) -> None:
    for limit in ("0", "51"):
        response = client.get("/api/session/find", params={"q": "x", "limit": limit})
        assert response.status_code == 422, response.text


def test_a_busy_search_gate_answers_503_with_retry_after(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """并发的第二个 find 等锁超时 → 503 + `Retry-After`（慢盘上不无限排队）。"""

    async def scenario() -> None:
        monkeypatch.setattr(session_routes, "FIND_WAIT_SECONDS", 0.05)
        held = session_routes._FIND_GATE.for_current_loop()
        await held.acquire()  # 模拟一个正在跑的扫描
        try:
            with pytest.raises(HTTPException) as failure:
                await session_routes._acquire_find_gate()
            assert failure.value.status_code == 503
            assert failure.value.headers == {"Retry-After": "1"}
        finally:
            held.release()
        # 前一个扫描收工之后立马就能拿到。
        gate = await session_routes._acquire_find_gate()
        gate.release()

    asyncio.run(scenario())


def test_find_does_not_hydrate_through_the_endpoint(
    client: TestClient, isolated_runtime: Any
) -> None:
    """端到端：搜完一遍，会话仍然不在内存里（`/api/session/list` 里也是 inactive）。"""
    _seed(isolated_runtime, SID, "hello NEEDLE world")

    assert client.get("/api/session/find", params={"q": "NEEDLE"}).status_code == 200

    assert isolated_runtime.sm._sessions == {}
    listed = client.get("/api/session/list").json()["sessions"]
    assert [row["id"] for row in listed] == [SID]
    assert listed[0]["status"] == "inactive"
