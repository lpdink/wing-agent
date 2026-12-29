"""history.jsonl 解析与不变量对账。

纯单测：手工构造 ``history.jsonl`` / ``metadata.json`` 写入 ``tmp_path``，
不起网关。覆盖：

- 解析：活跃链自末条记录回溯 / 事件与消息混排 / 损坏行跳过 / 缺失文件；
- 链拓扑不变量：uuid 重复、parent 断裂、记录无 uuid、未知记录形态、
  事件缺 type、tip 与末条记录不一致、成环（每条坏数据都断言"失败 + 定位"）；
- tool 配对不变量：缺配对、孤儿 tool、半截参数、arguments_error、call_id 重复；
- 瞬态记录不落盘：text / reasoning / tool_call_stream（含链外记录）+ 合法事实
  事件不误伤。
"""

from __future__ import annotations

import json
from collections.abc import Sequence
from pathlib import Path
from typing import Any

import pytest

from wing_probe.history import (
    DELTA_EVENT_TYPES,
    HistoryAssertionError,
    HistoryView,
    derive_flat_fields,
    node_semantics,
)

TS = "2026-01-01T00:00:00"


# ── 构造工具（贴合产品落盘形状：assistant 的 content_blocks 是真相源） ──


def _prune(value: Any) -> Any:
    """剔除 None 字段（镜像 ``TrackedList._to_record`` 的落盘口径）。"""
    if isinstance(value, dict):
        return {key: _prune(item) for key, item in value.items() if item is not None}
    if isinstance(value, list):
        return [_prune(item) for item in value]
    return value


def message(
    role: str,
    *,
    uuid: str,
    parent: str | None = None,
    content: str | None = None,
    reasoning: str | None = None,
    tool_calls: list[dict[str, Any]] | None = None,
    tool_call_id: str | None = None,
    raw_arguments: Any = None,
    # raw_arguments：手工构造**损坏记录**（tool_calls 里带半截 JSON 文本），
    # 只服务不变量自身的单元测试。
    unzip: str | None = None,
    boundary: str | None = None,
) -> dict[str, Any]:
    """一条 Message 记录。

    产出**落盘规范形**：assistant 只带 ``content_blocks``（派生扁平字段不落盘，
    见 ``store/records.py`` 的 ``canonical_record``）。
    """
    record: dict[str, Any] = {
        "role": role,
        "uuid": uuid,
        "parent_uuid": parent,
        "ts": TS,
    }
    if unzip is not None:
        record["unzip_last_uuid"] = unzip
    if boundary is not None:
        record["usage_boundary_uuid"] = boundary
    if role == "assistant":
        blocks: list[dict[str, Any]] = []
        if reasoning:
            blocks.append(
                {"type": "thinking", "thinking": reasoning, "redacted": False}
            )
        if content:
            blocks.append({"type": "text", "text": content})
        for call in tool_calls or []:
            blocks.append(
                {
                    "type": "tool_use",
                    "id": call["id"],
                    "name": call["name"],
                    "input": call.get("arguments", {}),
                }
            )
        if blocks:
            record["content_blocks"] = blocks
        if raw_arguments is not None:
            # 手工构造**损坏记录**（tool_calls 带半截 JSON 文本）：只服务不变量自测。
            record["tool_calls"] = raw_arguments
            record.pop("content_blocks", None)
    else:
        if content is not None:
            record["content"] = content
        if tool_call_id:
            record["tool_call_id"] = tool_call_id
    return _prune(record)


def event(uuid: str, *, parent: str | None, type_: str, **extra: Any) -> dict[str, Any]:
    """一条事件记录（``role="event"`` + type）。"""
    return _prune(
        {
            "role": "event",
            "type": type_,
            "uuid": uuid,
            "parent_uuid": parent,
            "request_id": "req",
            "ts": TS,
            **extra,
        }
    )


def call(call_id: str, name: str, arguments: Any) -> dict[str, Any]:
    return {
        "id": call_id,
        "name": name,
        "arguments": arguments,
        "arguments_error": None,
    }


def write_history(session_dir: Path, records: Sequence[dict[str, Any] | str]) -> Path:
    """写 ``history.jsonl``（元素为 str 时原样写行，用于构造损坏行）。"""
    session_dir.mkdir(parents=True, exist_ok=True)
    path = session_dir / "history.jsonl"
    lines = [
        record if isinstance(record, str) else json.dumps(record, ensure_ascii=False)
        for record in records
    ]
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return path


def linear_history() -> list[dict[str, Any]]:
    """u1 → a1 → u2（含一条事件）：一张最小但完整的历史。"""
    return [
        message("user", uuid="u1", content="你好"),
        message("assistant", uuid="a1", parent="u1", content="在的"),
        event("e1", parent="a1", type_="diff_content", path="x.py"),
        message("user", uuid="u2", parent="e1", content="看看 x.py"),
    ]


def view_of(tmp_path: Path, records: Sequence[dict[str, Any] | str]) -> HistoryView:
    session_dir = tmp_path / "sess-1"
    write_history(session_dir, records)
    return HistoryView(session_dir)


# ── 解析 ────────────────────────────────────────────────────────


def test_missing_file_is_empty_view(tmp_path: Path) -> None:
    view = HistoryView(tmp_path / "nope")
    assert view.exists is False
    assert view.records == []
    assert view.by_uuid == {}
    assert view.active_chain() == []
    assert view.tip_uuid is None
    view.assert_chain_invariants()


def test_active_chain_walks_back_from_last_record(tmp_path: Path) -> None:
    view = view_of(tmp_path, linear_history())
    assert [record["uuid"] for record in view.active_chain()] == [
        "u1",
        "a1",
        "e1",
        "u2",
    ]
    assert view.tip_uuid == view.last_record_uuid == "u2"
    assert [record["uuid"] for record in view.messages()] == ["u1", "a1", "u2"]
    assert [record["uuid"] for record in view.events()] == ["e1"]
    parent = view.parent_of("e1")
    assert parent is not None and parent["uuid"] == "a1"
    assert view.find("nope") is None
    assert view.line_of("u2") == 4


def test_detached_nodes_stay_in_records_but_leave_the_chain(tmp_path: Path) -> None:
    """rewind 形态：新 tip 是复制行，旧节点仍在 records 但不在活跃链。"""
    records = linear_history()
    records.append(message("user", uuid="u3", parent="e1", content="重发的消息"))
    view = view_of(tmp_path, records)
    assert [record["uuid"] for record in view.active_chain()] == [
        "u1",
        "a1",
        "e1",
        "u3",
    ]
    assert view.find("u2") is not None
    assert "u2" not in [record["uuid"] for record in view.active_chain()]


def test_corrupt_lines_are_skipped(tmp_path: Path) -> None:
    records: list[dict[str, Any] | str] = [
        json.dumps(message("user", uuid="u1", content="hi")),
        "{not json at all",
        json.dumps(message("assistant", uuid="a1", parent="u1", content="hello")),
        "42",
        "",
    ]
    view = view_of(tmp_path, records)
    assert [record["uuid"] for record in view.records] == ["u1", "a1"]
    assert view.corrupt_lines == [2, 4]
    assert [record["uuid"] for record in view.active_chain()] == ["u1", "a1"]
    view.assert_chain_invariants()
    assert "corrupt lines skipped: [2, 4]" in view.describe()


def test_full_chain_follows_compact_boundary(tmp_path: Path) -> None:
    """完整链跨压缩边界：压缩节点 + 沿 unzip_last_uuid 回到被压缩区间。"""
    records = [
        message("user", uuid="u1", content="one"),
        message("assistant", uuid="a1", parent="u1", content="two"),
        message("user", uuid="c1", content="[Compact] 摘要", unzip="a1"),
        message("user", uuid="u2", parent="c1", content="three"),
    ]
    view = view_of(tmp_path, records)
    assert [record["uuid"] for record in view.active_chain()] == ["c1", "u2"]
    assert [record["uuid"] for record in view.full_chain()] == ["u1", "a1", "c1", "u2"]
    assert [record["uuid"] for record in view.full_chain("a1")] == ["u1", "a1"]


def test_reload_returns_new_snapshot(tmp_path: Path) -> None:
    session_dir = tmp_path / "sess-1"
    write_history(session_dir, [message("user", uuid="u1", content="hi")])
    view = HistoryView(session_dir)
    write_history(
        session_dir,
        [
            message("user", uuid="u1", content="hi"),
            message("assistant", uuid="a1", parent="u1", content="hello"),
        ],
    )
    assert [record["uuid"] for record in view.active_chain()] == ["u1"]
    assert [record["uuid"] for record in view.reload().active_chain()] == ["u1", "a1"]


# ── 链拓扑不变量 ────────────────────────────────────────────────


def test_chain_invariants_pass_on_healthy_history(tmp_path: Path) -> None:
    view = view_of(tmp_path, linear_history())
    view.assert_chain_invariants()
    assert "session sess-1" in view.describe()


def test_chain_invariants_detect_duplicated_uuid(tmp_path: Path) -> None:
    records = linear_history()
    records.append(message("assistant", uuid="a1", parent="u2", content="再答一次"))
    view = view_of(tmp_path, records)
    with pytest.raises(HistoryAssertionError) as excinfo:
        view.assert_chain_invariants()
    text = str(excinfo.value)
    assert "duplicated uuid 'a1'" in text
    assert "line 5" in text
    assert "first seen at line 2" in text


def test_chain_invariants_detect_dangling_parent(tmp_path: Path) -> None:
    records = [
        message("user", uuid="u1", content="hi"),
        message("assistant", uuid="a1", parent="ghost", content="hello"),
    ]
    view = view_of(tmp_path, records)
    with pytest.raises(HistoryAssertionError) as excinfo:
        view.assert_chain_invariants()
    text = str(excinfo.value)
    assert "parent_uuid=ghost is not in the record set" in text
    assert "line 2" in text
    assert "chain[0]" in text  # 回溯在 a1 处中断（活跃链不可达根）


def test_chain_invariants_detect_dangling_usage_boundary(tmp_path: Path) -> None:
    """活跃链上的窗口声明必须可解析（复制路径漏重映射的形状，issue #247）。"""
    records = [
        message("user", uuid="u1", content="hi"),
        message(
            "user",
            uuid="c1",
            content="[Compact] summary",
            unzip="u1",
            boundary="gone",  # 指向离链的节点
        ),
    ]
    view = view_of(tmp_path, records)
    with pytest.raises(HistoryAssertionError) as excinfo:
        view.assert_chain_invariants()
    text = str(excinfo.value)
    assert "usage_boundary_uuid=gone 不在活跃链上" in text


def test_chain_invariants_accept_resolvable_usage_boundary(tmp_path: Path) -> None:
    records = [
        message("user", uuid="u1", content="hi"),
        message(
            "user",
            uuid="c1",
            content="[Compact] summary",
            unzip="u1",
            boundary="t1",
        ),
        message("user", uuid="t1", parent="c1", content="tail"),
    ]
    view_of(tmp_path, records).assert_chain_invariants()


def test_chain_invariants_detect_missing_uuid(tmp_path: Path) -> None:
    records = linear_history()
    records[-1].pop("uuid")
    view = view_of(tmp_path, records)
    with pytest.raises(HistoryAssertionError) as excinfo:
        view.assert_chain_invariants()
    assert "missing uuid" in str(excinfo.value)
    assert "line 4" in str(excinfo.value)


def test_chain_invariants_detect_unknown_record_kind(tmp_path: Path) -> None:
    records = linear_history() + [{"role": "tool_result", "uuid": "x1", "content": "?"}]
    view = view_of(tmp_path, records)
    with pytest.raises(HistoryAssertionError) as excinfo:
        view.assert_chain_invariants()
    text = str(excinfo.value)
    assert "unknown record kind role='tool_result'" in text
    assert "line 5" in text


def test_chain_invariants_detect_event_without_type(tmp_path: Path) -> None:
    records = linear_history() + [{"role": "event", "uuid": "e2", "parent_uuid": "u2"}]
    view = view_of(tmp_path, records)
    with pytest.raises(HistoryAssertionError) as excinfo:
        view.assert_chain_invariants()
    assert "event record without a usable 'type'" in str(excinfo.value)


def test_chain_invariants_detect_tip_record_mismatch(tmp_path: Path) -> None:
    """末条记录是祖先：写盘顺序异常 → tip 判定与末条记录不一致。"""
    records = [
        message("assistant", uuid="a1", parent="u1", content="hello"),
        message("user", uuid="u1", content="hi"),
    ]
    view = view_of(tmp_path, records)
    assert view.tip_uuid == "a1"
    assert view.last_record_uuid == "u1"
    with pytest.raises(HistoryAssertionError) as excinfo:
        view.assert_chain_invariants()
    assert "!= last record uuid='u1'" in str(excinfo.value)


def test_chain_invariants_detect_cycle(tmp_path: Path) -> None:
    records = [
        message("user", uuid="u1", parent="a1", content="hi"),
        message("assistant", uuid="a1", parent="u1", content="hello"),
    ]
    view = view_of(tmp_path, records)
    with pytest.raises(HistoryAssertionError) as excinfo:
        view.assert_chain_invariants()
    assert "cycle detected" in str(excinfo.value)


# ── tool 配对不变量 ─────────────────────────────────────────────


def paired_history(*, second_call_result: bool = True) -> list[dict[str, Any]]:
    records = [
        message("user", uuid="u1", content="跑两个命令"),
        message(
            "assistant",
            uuid="a1",
            parent="u1",
            content=None,
            tool_calls=[
                call("call_1", "Bash", {"command": "ls"}),
                call("call_2", "Bash", {"command": "pwd"}),
            ],
        ),
        message("tool", uuid="t1", parent="a1", content="a.txt", tool_call_id="call_1"),
    ]
    if second_call_result:
        records.append(
            message(
                "tool", uuid="t2", parent="t1", content="/tmp", tool_call_id="call_2"
            )
        )
    records.append(
        message("assistant", uuid="a2", parent=records[-1]["uuid"], content="done")
    )
    return records


def test_tool_pairing_passes_on_healthy_history(tmp_path: Path) -> None:
    view = view_of(tmp_path, paired_history())
    view.assert_tool_pairing()


def test_tool_pairing_allows_reuse_across_batches_with_events(tmp_path: Path) -> None:
    records = paired_history()[:-1]
    records.extend(
        [
            message(
                "assistant",
                uuid="a2",
                parent="t2",
                tool_calls=[call("call_1", "Read", {})],
            ),
            event("e", parent="a2", type_="diff_content"),
            message("tool", uuid="t3", parent="e", tool_call_id="call_1"),
        ]
    )
    view_of(tmp_path, records).assert_tool_pairing()


@pytest.mark.parametrize("role", ["user", "system", "assistant"])
def test_tool_result_cannot_cross_a_message_boundary(tmp_path: Path, role: str) -> None:
    records = paired_history()[:-1]
    records.insert(3, message(role, uuid="boundary", parent="t1", content="next"))
    records[-1]["parent_uuid"] = "boundary"
    with pytest.raises(HistoryAssertionError) as excinfo:
        view_of(tmp_path, records).assert_tool_pairing()
    report = str(excinfo.value)
    assert "missing paired tool message with tool_call_id='call_2'" in report
    assert "tool_call_id='call_2': orphan" in report


def test_tool_pairing_checks_both_batches_on_reuse(tmp_path: Path) -> None:
    records = paired_history(second_call_result=False)[:-1]
    records.extend(
        [
            message(
                "assistant",
                uuid="a2",
                parent="t1",
                tool_calls=[call("call_2", "Read", {})],
            ),
            message("tool", uuid="t2", parent="a2", tool_call_id="call_2"),
            message("tool", uuid="tx", parent="t2", tool_call_id="call_2"),
        ]
    )
    with pytest.raises(HistoryAssertionError) as excinfo:
        view_of(tmp_path, records).assert_tool_pairing()
    report = str(excinfo.value)
    assert "missing paired tool message with tool_call_id='call_2'" in report
    assert "duplicate tool result" in report
    assert "duplicated call_id" not in report


def test_tool_pairing_rejects_reordered_results(tmp_path: Path) -> None:
    records = paired_history()
    records[2]["tool_call_id"], records[3]["tool_call_id"] = "call_2", "call_1"
    with pytest.raises(HistoryAssertionError, match="out of order"):
        view_of(tmp_path, records).assert_tool_pairing()


def test_tool_pairing_locates_reordering_with_missing_and_orphan_results(
    tmp_path: Path,
) -> None:
    records = paired_history()
    records[1]["content_blocks"].append(
        {"type": "tool_use", "id": "call_3", "name": "Read", "input": {}}
    )
    records[2]["tool_call_id"] = "orphan"
    records[-1] = message("tool", uuid="t3", parent="t2", tool_call_id="call_1")
    with pytest.raises(
        HistoryAssertionError, match=r"chain\[3\].*out of order"
    ) as excinfo:
        view_of(tmp_path, records).assert_tool_pairing()
    report = str(excinfo.value)
    assert "tool_call_id='orphan': orphan" in report
    assert "missing paired tool message with tool_call_id='call_3'" in report
    assert "expected 'call_1', got 'call_2'" in report


def test_tool_pairing_rejects_blank_id(tmp_path: Path) -> None:
    records = paired_history()
    block = records[1]["content_blocks"][0]
    block["id"] = records[2]["tool_call_id"] = "  "
    block["input_error"] = "broken args"
    view = view_of(tmp_path, records)
    with pytest.raises(HistoryAssertionError, match="missing call id") as excinfo:
        view.assert_tool_pairing()
    assert "arguments_error recorded ('broken args')" in str(excinfo.value)
    with pytest.raises(HistoryAssertionError, match="missing call id") as excinfo:
        view.assert_tool_pairing(allow_arguments_error=True)
    assert "arguments_error recorded" not in str(excinfo.value)
    block["input"] = "["
    with pytest.raises(HistoryAssertionError, match="arguments are not valid JSON"):
        view_of(tmp_path, records).assert_tool_pairing(allow_arguments_error=True)


@pytest.mark.parametrize("call_id", ["call_1", "other"])
def test_tool_pairing_validates_block_input(tmp_path: Path, call_id: str) -> None:
    records = paired_history()
    block = {"type": "tool_use", "id": call_id, "name": "Read"}
    records[-1]["content_blocks"] = [block]
    records.append(message("tool", uuid="t3", parent="a2", tool_call_id=call_id))
    view_of(tmp_path, records).assert_tool_pairing()
    for valid in ({}, {"key": None}):
        block["input"] = valid
        view_of(tmp_path, records).assert_tool_pairing()
    for invalid in ([], None, False, 0, "", "{}"):
        block["input"] = invalid
        with pytest.raises(HistoryAssertionError, match=r"chain\[4\].*arguments"):
            view_of(tmp_path, records).assert_tool_pairing()


def test_tool_pairing_detects_missing_pair(tmp_path: Path) -> None:
    view = view_of(tmp_path, paired_history(second_call_result=False))
    with pytest.raises(HistoryAssertionError) as excinfo:
        view.assert_tool_pairing()
    text = str(excinfo.value)
    assert "missing paired tool message with tool_call_id='call_2'" in text
    assert "chain[1]" in text


def test_tool_pairing_detects_orphan_tool_message(tmp_path: Path) -> None:
    records = [
        message("user", uuid="u1", content="跑"),
        message(
            "assistant",
            uuid="a1",
            parent="u1",
            tool_calls=[call("call_1", "Bash", {"command": "ls"})],
        ),
        message("tool", uuid="t1", parent="a1", content="a.txt", tool_call_id="call_1"),
        message("tool", uuid="tx", parent="t1", content="?", tool_call_id="call_9"),
    ]
    view = view_of(tmp_path, records)
    with pytest.raises(HistoryAssertionError) as excinfo:
        view.assert_tool_pairing()
    text = str(excinfo.value)
    assert "orphan" in text
    assert "call_9" in text
    assert "uuid=tx" in text


def test_tool_pairing_detects_truncated_arguments(tmp_path: Path) -> None:
    records = [
        message("user", uuid="u1", content="跑"),
        message(
            "assistant",
            uuid="a1",
            parent="u1",
            raw_arguments=[
                {
                    "id": "call_1",
                    "name": "Bash",
                    # 损坏记录：半截参数（流式中断被切断的 JSON 文本）
                    "arguments": '{"command": "ls',
                }
            ],
        ),
        message("tool", uuid="t1", parent="a1", content="?", tool_call_id="call_1"),
    ]
    view = view_of(tmp_path, records)
    with pytest.raises(HistoryAssertionError) as excinfo:
        view.assert_tool_pairing()
    text = str(excinfo.value)
    assert "arguments are not valid JSON" in text
    assert "call_1" in text


def test_tool_pairing_detects_arguments_error(tmp_path: Path) -> None:
    records = [
        message("user", uuid="u1", content="跑"),
        {
            "role": "assistant",
            "uuid": "a1",
            "parent_uuid": "u1",
            "ts": TS,
            "content_blocks": [
                {
                    "type": "tool_use",
                    "id": "call_1",
                    "name": "Bash",
                    "input": {},
                    "input_error": 'Expecting \',\' delimiter: {"command": "ls',
                }
            ],
        },
        message(
            "tool", uuid="t1", parent="a1", content="bad json", tool_call_id="call_1"
        ),
    ]
    view = view_of(tmp_path, records)
    with pytest.raises(HistoryAssertionError) as excinfo:
        view.assert_tool_pairing()
    assert "arguments_error recorded" in str(excinfo.value)
    # 有意构造的坏参数场景：显式放开后不再报错
    view.assert_tool_pairing(allow_arguments_error=True)


def test_tool_pairing_detects_duplicate_call_id(tmp_path: Path) -> None:
    records = paired_history()
    records[1]["content_blocks"].append(
        {
            "type": "tool_use",
            "id": "call_1",
            "name": "Bash",
            "input": {"command": "ls -l"},
        }
    )
    view = view_of(tmp_path, records)
    with pytest.raises(HistoryAssertionError) as excinfo:
        view.assert_tool_pairing()
    text = str(excinfo.value)
    assert "chain[1]" in text and "uuid=a1" in text
    assert "tool_calls[2] call 'call_1': duplicated call_id" in text


def test_tool_pairing_detects_tool_message_without_id(tmp_path: Path) -> None:
    records = [
        message("user", uuid="u1", content="跑"),
        message("tool", uuid="t1", parent="u1", content="???"),
    ]
    view = view_of(tmp_path, records)
    with pytest.raises(HistoryAssertionError) as excinfo:
        view.assert_tool_pairing()
    assert "tool message without tool_call_id" in str(excinfo.value)


# ── 瞬态记录不落盘 ──────────────────────────────────────────────


@pytest.mark.parametrize("type_", sorted(DELTA_EVENT_TYPES))
def test_transient_records_detected(tmp_path: Path, type_: str) -> None:
    records = linear_history()
    records.append(event("e2", parent="u2", type_=type_, content="delta"))
    view = view_of(tmp_path, records)
    with pytest.raises(HistoryAssertionError) as excinfo:
        view.assert_no_transient_records()
    text = str(excinfo.value)
    assert f"transient record type={type_!r}" in text
    assert "line 5" in text
    assert "on active chain" in text


def test_transient_records_detected_off_chain(tmp_path: Path) -> None:
    """链外（被移出链）的瞬态记录同样违规——落盘即违约，不因后续操作消失。"""
    records = linear_history()
    records.append(event("e2", parent="u2", type_="text", text="delta"))
    records.append(message("user", uuid="u3", parent="u2", content="重新开始"))
    view = view_of(tmp_path, records)
    with pytest.raises(HistoryAssertionError) as excinfo:
        view.assert_no_transient_records()
    text = str(excinfo.value)
    assert "transient record type='text' detached (链外)" in text
    assert "uuid=e2" in text


def test_fact_events_are_not_flagged(tmp_path: Path) -> None:
    records = linear_history()
    records.extend(
        [
            event("e2", parent="u2", type_="ask", tool_call_id="call_1"),
            event("e3", parent="e2", type_="interrupted"),
            event("e4", parent="e3", type_="compact_done", original_tokens=1),
        ]
    )
    view = view_of(tmp_path, records)
    view.assert_no_transient_records()
    view.assert_chain_invariants()


# ── 落盘规范形：派生字段 / null 不落盘 ──────────────────────────


def test_derive_flat_fields_defaults_only_omitted_tool_input() -> None:
    blocks = [
        {"type": "tool_use", "id": str(i), "name": "Read", **fields}
        for i, fields in enumerate(
            [{}, {"input": None}, {"input": []}, {"input": {"key": None}}]
        )
    ]
    record = {"role": "assistant", "content_blocks": blocks}
    calls = derive_flat_fields(record)["tool_calls"]
    assert [c["arguments"] for c in calls] == [{}, None, [], {"key": None}]


def test_derive_flat_fields_mirrors_message_accessors() -> None:
    """派生口径：text 拼 content、非 redacted thinking 拼 reasoning、tool_use 出 calls。"""
    record = message(
        "assistant",
        uuid="a1",
        content="hello",
        reasoning="think",
        tool_calls=[call("call_1", "Bash", {"command": "ls"})],
    )
    assert "content" not in record  # 规范形：只存 blocks
    assert derive_flat_fields(record) == {
        "content": "hello",
        "reasoning_content": "think",
        "tool_calls": [
            {
                "id": "call_1",
                "name": "Bash",
                "arguments": {"command": "ls"},
                "arguments_error": None,
            }
        ],
    }
    # 没有 blocks 的记录没有派生物（扁平字段就是它的事实）
    assert derive_flat_fields({"role": "assistant", "content": "x"}) == {}
    # redacted thinking 不进 reasoning（payload 不是推理文本）
    redacted = {
        "role": "assistant",
        "content_blocks": [
            {"type": "thinking", "thinking": "enc", "redacted": True, "signature": "s"}
        ],
    }
    assert derive_flat_fields(redacted)["reasoning_content"] is None


def test_facts_views_fill_derived_fields_from_blocks(tmp_path: Path) -> None:
    """事实视图按 blocks 现算派生字段（records 保持原始形态）。"""
    canonical = message(
        "assistant", uuid="a1", parent="u1", content="hello", reasoning="think"
    )
    user = message("user", uuid="u1", content="hi")
    view = view_of(tmp_path, [user, canonical])

    assert view.messages()[1]["content"] == "hello"
    record = view.find("a1")
    assert record is not None
    assert node_semantics(record)["reasoning_content"] == "think"
    # 原始记录仍是落盘形态（形状断言只看这个）
    assert "content" not in view.records[1]


def test_record_shape_passes_on_canonical_records(tmp_path: Path) -> None:
    records = linear_history()
    view = view_of(tmp_path, records)
    view.assert_record_shape()


def test_record_shape_detects_stored_derived_fields(tmp_path: Path) -> None:
    offending = message("assistant", uuid="a1", parent="u1", content="ok")
    offending["content"] = "ok"  # 派生字段不该落盘
    records = [message("user", uuid="u1", content="hi"), offending]
    view = view_of(tmp_path, records)
    with pytest.raises(HistoryAssertionError) as excinfo:
        view.assert_record_shape()
    text = str(excinfo.value)
    assert "stores derived field(s) ['content']" in text
    assert "line 2" in text


def test_record_shape_detects_null_valued_keys(tmp_path: Path) -> None:
    records = [
        message("user", uuid="u1", content="hi"),
        {
            **message("assistant", uuid="a1", parent="u1", content="ok"),
            "stop_reason": None,
        },
    ]
    view = view_of(tmp_path, records)
    with pytest.raises(HistoryAssertionError) as excinfo:
        view.assert_record_shape()
    assert "null-valued key(s) ['stop_reason']" in str(excinfo.value)


def test_record_shape_flags_flat_fields_on_assistant_records(tmp_path: Path) -> None:
    """assistant 记录带派生扁平字段即违规（块数组是唯一存储）。"""
    records = [
        message("user", uuid="u1", content="hi"),
        {
            "role": "assistant",
            "uuid": "a1",
            "parent_uuid": "u1",
            "content": "ok",
            "content_blocks": [{"type": "text", "text": "ok"}],
        },
    ]
    view = view_of(tmp_path, records)
    with pytest.raises(HistoryAssertionError, match="derived field"):
        view.assert_record_shape()


def test_record_shape_flags_blocks_on_non_assistant_records(tmp_path: Path) -> None:
    """非 assistant 记录带块数组即违规（正文是扁平 content）。"""
    records = [
        {
            "role": "user",
            "uuid": "u1",
            "content_blocks": [{"type": "text", "text": "hi"}],
        },
    ]
    view = view_of(tmp_path, records)
    with pytest.raises(HistoryAssertionError) as excinfo:
        view.assert_record_shape()
    text = str(excinfo.value)
    assert "non-assistant record stores content_blocks" in text
    assert "line 1" in text


# ── aux kv 通道 ─────────────────────────────────────────────────


def test_aux_reads_session_dir_kv(tmp_path: Path) -> None:
    """aux kv：``<session_dir>/<key>.json`` 每次访问重新读盘（待生效状态观测点）。"""
    session_dir = tmp_path / "sessions" / "sid-1"
    session_dir.mkdir(parents=True)
    (session_dir / "history.jsonl").write_text("", encoding="utf-8")
    view = HistoryView(session_dir)

    assert view.aux_path("pending_compact") == session_dir / "pending_compact.json"
    assert view.aux("pending_compact") is None, "缺失即 None（不是错误）"

    payload = {"compact_content": "[Compact] x", "start_uuid": "a", "end_uuid": "b"}
    (session_dir / "pending_compact.json").write_text(
        json.dumps(payload), encoding="utf-8"
    )
    assert view.aux("pending_compact") == payload

    # 快照语义只作用于 history.jsonl：aux 是"当下"的观测点。
    (session_dir / "pending_compact.json").unlink()
    assert view.aux("pending_compact") is None


def test_aux_corrupt_or_unknown_shape_is_none(tmp_path: Path) -> None:
    """损坏 / 非对象 aux：返回 None（镜像后端"损坏数据丢弃"的口径，不抛）。"""
    session_dir = tmp_path / "sessions" / "sid-1"
    session_dir.mkdir(parents=True)

    (session_dir / "broken.json").write_text("{not json", encoding="utf-8")
    assert HistoryView(session_dir).aux("broken") is None

    (session_dir / "scalar.json").write_text("[1, 2]", encoding="utf-8")
    assert HistoryView(session_dir).aux("scalar") is None


@pytest.mark.parametrize("key", ["", "..", "../escape", ".hidden", "a/b"])
def test_aux_key_must_be_flat_identifier(tmp_path: Path, key: str) -> None:
    """aux key 是扁平标识符：越界（路径分隔 / 隐藏 / 空）直接报错，不静默越界。"""
    view = HistoryView(tmp_path / "sessions" / "sid-1")

    with pytest.raises(HistoryAssertionError, match="flat identifier"):
        view.aux(key)
    with pytest.raises(HistoryAssertionError, match="flat identifier"):
        view.aux_path(key)
