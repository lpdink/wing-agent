"""fork 的读路径：不可读的记录不搬进子会话，坏目标点明确失败。

被守的语义（session/fork.py + session/manager.py::fork_session）：

- 复制是**记录前缀**的 uuid 全量重映射副本，但**先过一遍可读性**：缺内容块的
  assistant 记录（没有 ``content_blocks``）、未知事件类型一律跳过——否则子会话
  会带着「合法但内容全空」的记录，甚至一个孤儿 tool 结果；
- 被跳过的 assistant 的 ``tool_calls`` 配对 tool 记录**一并跳过**（不留孤儿）；
- fork 点是**事件记录**或**链上不存在的 uuid** → 404（明确失败，不是 500）；
- 源会话不在内存（被逐出）→ 404（fork 不做隐式水合）；
- 记录引用的媒体对象在源会话里缺失 → 子会话不带该对象（降级为占位），fork 照常成功。
"""

from __future__ import annotations

import json
import hashlib

import pytest

from wing_probe import DriverHttpError, Probe, Turn

MODEL = "probe/fork-malformed"
SOURCE_ID = "seeded-malformed-source"

pytestmark = [pytest.mark.asyncio, pytest.mark.probe_env(models=[MODEL])]

#: 一个 1x1 PNG（媒体复制路径的素材；id 由字节现算——内容寻址）。
PNG_BYTES = bytes.fromhex(
    "89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4"
    "89000000090a49444154789c6360000002000154a24f5f0000000049454e44ae"
    "426082"
)
PNG_ID = hashlib.sha256(PNG_BYTES).hexdigest()


def _line(record: dict) -> str:
    return json.dumps(record) + "\n"


def _seed_malformed_session(probe: Probe, *, extra_media: bool = False) -> list[dict]:
    """落一个带「坏记录 / 未知类型 / 媒体引用」的会话目录，返回磁盘记录。"""
    directory = probe.env.session_dir(SOURCE_ID)
    directory.mkdir(parents=True, exist_ok=True)
    (directory / "metadata.json").write_text(
        json.dumps({"session_name": "malformed source", "tags": ["seeded"]}),
        encoding="utf-8",
    )
    media = (
        [
            {
                "id": PNG_ID,
                "mime": "image/png",
                "bytes": len(PNG_BYTES),
                "width": 1,
                "height": 1,
            }
        ]
        if extra_media
        else []
    )
    records = [
        {"role": "user", "content": "hello", "uuid": "u1", "media": media},
        {
            "role": "assistant",
            "content_blocks": [{"type": "text", "text": "reply"}],
            "uuid": "a1",
            "parent_uuid": "u1",
        },
        # 已知类型的事件：可读、随行（fork 之后子会话里也看得到）。
        {
            "role": "event",
            "type": "compact_done",
            "uuid": "e-compact",
            "parent_uuid": "a1",
            "original_tokens": 10,
            "compressed_tokens": 4,
        },
        # 缺内容块的 assistant 记录（没有 content_blocks）→ 加载路径拒绝 → fork 跳过。
        {
            "role": "assistant",
            "content": "malformed reply",
            "uuid": "malformed-a2",
            "parent_uuid": "e-compact",
            "tool_calls": [{"id": "call-1", "name": "Bash", "arguments": "{}"}],
        },
        # 上面那条的配对 tool 结果：assistant 被跳过时它也必须一起消失（不留孤儿）。
        {
            "role": "tool",
            "tool_call_id": "call-1",
            "content": "orphan tool output",
            "uuid": "malformed-t1",
            "parent_uuid": "malformed-a2",
        },
        # 未知事件类型：读不回来（EVENT_TYPES 里没有），跳过时留一行 WARN。
        {
            "role": "event",
            "type": "no_such_event_type",
            "uuid": "e-unknown",
            "parent_uuid": "malformed-t1",
        },
        {
            "role": "user",
            "content": "fork here",
            "uuid": "u2",
            "parent_uuid": "e-unknown",
        },
    ]
    (directory / "history.jsonl").write_text(
        "".join(_line(record) for record in records), encoding="utf-8"
    )
    return records


async def _fork(probe: Probe, source_id: str, target_uuid: str) -> dict:
    """``POST /api/session/fork``（返回整个回执：``session_id`` 与 ``draft`` 都是契约）。"""
    payload = await probe.driver_required.http.request(
        "POST",
        "/api/session/fork",
        body={"source_session_id": source_id, "target_uuid": target_uuid},
    )
    session_id = payload["session_id"]
    assert isinstance(session_id, str) and session_id, payload
    return payload


@pytest.mark.timeout(120)
async def test_fork_drops_unreadable_and_orphaned_records(probe: Probe) -> None:
    """缺内容块的记录 / 未知事件类型 / 孤儿 tool 结果都不进子会话；链自洽。"""
    _seed_malformed_session(probe)
    http = probe.driver_required.http
    # 源会话必须先在内存（fork 不做隐式水合）；直接经 HTTP 水合，不经 driver 挂载
    # ——本场景断言的是 fork 的读路径，不把源会话拉进 teardown 的链不变量（它的
    # 盘上记录**故意**含坏记录，那是被守的输入）。
    await http.request("POST", "/api/session/resume", body={"session_id": SOURCE_ID})

    forked = await _fork(probe, SOURCE_ID, "u2")
    child_id = forked["session_id"]
    assert forked["draft"] == "fork here", forked
    child = probe.history(child_id)
    messages = child.messages()
    assert [message["role"] for message in messages] == ["user", "assistant"], messages
    assert messages[0]["content"] == "hello"
    assert messages[1]["content"] == "reply"

    # 被跳过的记录一条都没搬进来（子会话里不该出现它们的文本 / uuid）。
    raw = (probe.env.session_dir(child_id) / "history.jsonl").read_text(
        encoding="utf-8"
    )
    for needle in ("malformed reply", "orphan tool output", "no_such_event_type"):
        assert needle not in raw, needle
    kept_uuids = {record.get("uuid") for record in child.records}
    assert not kept_uuids & {"malformed-a2", "malformed-t1", "e-unknown"}
    # 已知类型的事件随行走（fork 到 u2 之前都在前缀里），并重映射到子会话空间。
    assert [event["type"] for event in child.events()] == ["compact_done"]
    assert child.tip_uuid == child.records[-1]["uuid"], child.describe()
    child.assert_chain_invariants()


@pytest.mark.timeout(120)
async def test_fork_target_pointing_at_unreadable_or_missing_nodes(
    probe: Probe,
) -> None:
    """fork 点是事件记录 / 不存在的 uuid / 已逐出的源会话 → 一律 404。"""
    probe.register(MODEL, Turn.of(text="reply"))
    session = await probe.session(model=MODEL)
    await session.chat("hello")
    http = probe.driver_required.http
    recorded = session.history.records

    targets = {
        "event-node": next(
            record["uuid"] for record in recorded if record.get("role") == "event"
        ),
        "missing-node": "no-such-uuid-at-all",
    }
    for label, target in targets.items():
        with pytest.raises(DriverHttpError) as excinfo:
            await http.request(
                "POST",
                "/api/session/fork",
                body={"source_session_id": session.session_id, "target_uuid": target},
            )
        assert excinfo.value.status == 404, (label, excinfo.value)
        assert excinfo.value.call.response["detail"] == "session or uuid not found"

    # 逐出之后 fork 不做隐式水合：源会话不在内存 → 同样 404。
    driver = probe.driver_required
    await driver.http.unsubscribe(session.session_id, driver.client_id)
    assert (await driver.http.release_session(session.session_id))["released"] is True
    with pytest.raises(DriverHttpError) as excinfo:
        await http.request(
            "POST",
            "/api/session/fork",
            body={
                "source_session_id": session.session_id,
                "target_uuid": session.history.messages()[0]["uuid"],
            },
        )
    assert excinfo.value.status == 404, excinfo.value


@pytest.mark.timeout(120)
async def test_fork_with_a_missing_media_object_still_succeeds(probe: Probe) -> None:
    """记录引用的媒体对象不在源目录：子会话不带它，fork 照常成功（降级为占位）。"""
    _seed_malformed_session(probe, extra_media=True)
    http = probe.driver_required.http
    await http.request("POST", "/api/session/resume", body={"session_id": SOURCE_ID})

    forked = await _fork(probe, SOURCE_ID, "u2")
    child_id = forked["session_id"]
    assert forked["draft"] == "fork here", forked
    child = probe.history(child_id)
    # 引用随行（记录不变），字节没有：子会话不因此失败，也不凭空造对象。
    assert child.messages()[0]["media"][0]["id"] == PNG_ID
    media_dir = probe.env.session_dir(child_id) / "media"
    assert not media_dir.exists() or not any(media_dir.iterdir())

    # 对照面：对象在源会话里时会被复制进子目录（fork 自包含）。
    (probe.env.session_dir(SOURCE_ID) / "media").mkdir(exist_ok=True)
    (probe.env.session_dir(SOURCE_ID) / "media" / PNG_ID).write_bytes(PNG_BYTES)
    second_child = (await _fork(probe, SOURCE_ID, "u2"))["session_id"]
    assert (
        probe.env.session_dir(second_child) / "media" / PNG_ID
    ).read_bytes() == PNG_BYTES


@pytest.mark.timeout(120)
async def test_fork_edge_targets(probe: Probe) -> None:
    """fork 在边角目标上：首条记录（空前缀）/ 不可读记录（draft 降级）/ 前缀外父引用。"""
    _seed_malformed_session(probe)
    http = probe.driver_required.http
    await http.request("POST", "/api/session/resume", body={"session_id": SOURCE_ID})

    # ① 第一条记录就是 fork 点：前缀为空 → 子会话没有任何记录（不写空日志文件）。
    empty_fork = await _fork(probe, SOURCE_ID, "u1")
    assert empty_fork["draft"] == "hello", empty_fork
    empty_view = probe.history(empty_fork["session_id"])
    assert empty_view.records == [], empty_view.describe()
    assert not (
        probe.env.session_dir(empty_fork["session_id"]) / "history.jsonl"
    ).exists()

    # ② 目标是**不可读**的缺少内容块的记录：draft 降级为空串（不当成可发送文本），前缀照常复制。
    dirty_fork = await _fork(probe, SOURCE_ID, "malformed-a2")
    assert dirty_fork["draft"] == "", dirty_fork
    dirty_view = probe.history(dirty_fork["session_id"])
    assert [message["role"] for message in dirty_view.messages()] == [
        "user",
        "assistant",
    ], dirty_view.describe()
    dirty_view.assert_chain_invariants()


@pytest.mark.timeout(120)
async def test_fork_drops_a_parent_reference_outside_the_prefix(probe: Probe) -> None:
    """前缀外的父引用被删键（子会话里成为根），而不是留下跨会话 uuid。"""
    directory = probe.env.session_dir("seeded-out-of-prefix")
    directory.mkdir(parents=True)
    (directory / "metadata.json").write_text(
        json.dumps({"session_name": "out of prefix", "tags": ["seeded"]}),
        encoding="utf-8",
    )
    records = [
        # 父指向**后面**的记录（损坏日志的形态）：fork 到末条时父在前缀之外。
        {"role": "user", "content": "orphan root", "uuid": "u1", "parent_uuid": "a9"},
        {
            "role": "assistant",
            "content_blocks": [{"type": "text", "text": "reply"}],
            "uuid": "a1",
            "parent_uuid": "u1",
        },
        {"role": "user", "content": "fork here", "uuid": "u2", "parent_uuid": "a1"},
    ]
    (directory / "history.jsonl").write_text(
        "".join(_line(record) for record in records), encoding="utf-8"
    )
    http = probe.driver_required.http
    await http.request(
        "POST", "/api/session/resume", body={"session_id": "seeded-out-of-prefix"}
    )
    child = probe.history(
        (await _fork(probe, "seeded-out-of-prefix", "u2"))["session_id"]
    )
    first = child.messages()[0]
    assert first["content"] == "orphan root", first
    assert "parent_uuid" not in first, first
    # 子会话自洽：没有跨会话 uuid 引用（重映射后全部落在子记录集内）。
    known = {record.get("uuid") for record in child.records}
    for record in child.records:
        parent = record.get("parent_uuid")
        assert parent is None or parent in known, record
    probe.check_invariants([child])
