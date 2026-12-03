"""磁盘退化状态的契约：坏行 / 坏文件 / 名字被占 / 写不进去时产品怎么活。

被守的语义（store/file.py + session/session.py + session/usage.py）：

- **历史里的坏行被跳过**（空行 / 非 JSON / 合法 JSON 但非 dict）：列表标题回退与
  恢复照常工作，链上只出现可读记录；
- **读不动的历史仍能列出会话**（``history.jsonl`` 是个目录）：名称为 null，不 500；
- 存储根里的**杂物文件不成会话**；
- **损坏的 aux**（``pending_compact.json``）被丢弃并删除——恢复不是「炸掉」；
- ``files/<name>`` 被目录占住时上传改名 ``stem-2.ext``（绝不覆盖既有条目）；
- 媒体对象读不动（同名对象是目录）时按「读不到」降级成 404；
- **metadata 写不进去**时显式动作仍在进程内生效、回合仍能收口、送不出去的消息
  不落成标题（一次大声失败），修复磁盘后照常工作。
"""

from __future__ import annotations

import asyncio
import json
from pathlib import Path

import pytest

from wing_probe import DriverHttpError, Probe, Turn

MODEL = "probe/degraded-store"
OTHER_MODEL = "probe/degraded-store-alt"

pytestmark = [
    pytest.mark.asyncio,
    pytest.mark.probe_env(models=[MODEL, OTHER_MODEL]),
]


def _seed_session(
    probe: Probe, session_id: str, *, metadata: dict, history: str
) -> Path:
    """落盘一个「已存在」的会话目录（文档化的磁盘格式：metadata + history）。"""
    directory = probe.env.session_dir(session_id)
    directory.mkdir(parents=True, exist_ok=True)
    (directory / "metadata.json").write_text(json.dumps(metadata), encoding="utf-8")
    (directory / "history.jsonl").write_text(history, encoding="utf-8")
    return directory


def _line(record: dict) -> str:
    return json.dumps(record, ensure_ascii=False) + "\n"


@pytest.mark.timeout(120)
async def test_unparsable_history_lines_are_skipped(probe: Probe) -> None:
    """坏行（空行 / 非 JSON / 非 dict）被跳过：标题回退与恢复都不受它们影响。"""
    session_id = "seeded-bad-lines"
    _seed_session(
        probe,
        session_id,
        metadata={"tags": ["seeded"]},
        history="".join(
            [
                _line({"role": "user", "content": "first question", "uuid": "u1"}),
                "\n",  # 空行
                "{this is not json\n",  # 坏 JSON
                "123\n",  # 合法 JSON，但不是 dict
                _line(
                    {
                        "role": "assistant",
                        "content_blocks": [{"type": "text", "text": "answer"}],
                        "uuid": "a1",
                        "parent_uuid": "u1",
                    }
                ),
            ]
        ),
    )
    http = probe.driver_required.http

    listing = await http.list_sessions()
    row = next(row for row in listing["sessions"] if row["id"] == session_id)
    # 标题回退来自第一条可读 user 记录；坏行一条都没进投影。
    assert row["name"] == "first question", row
    assert row["tags"] == ["seeded"], row

    resumed = await http.request(
        "POST", "/api/session/resume", body={"session_id": session_id}
    )
    assert resumed["session_id"] == session_id, resumed
    info = await http.get_session_info(session_id)
    assert info["context_stats"]["message_count"] == 2, info
    branches = await http.get_branches(session_id)
    # 只有可读的 user 消息成为回退目标（坏行一条都没进链）。
    assert [target["uuid"] for target in branches["targets"]] == ["u1", "current"], (
        branches
    )


@pytest.mark.timeout(120)
async def test_unreadable_history_still_lists_the_session(probe: Probe) -> None:
    """``history.jsonl`` 读不动（此处是目录）时仍列出会话，名称为 null。"""
    session_id = "seeded-broken-history"
    directory = probe.env.session_dir(session_id)
    directory.mkdir(parents=True)
    (directory / "metadata.json").write_text(
        json.dumps({"tags": ["seeded"]}), encoding="utf-8"
    )
    # 「是会话」的判据是 history 存在或 metadata 带标签——一个同名目录也算存在，
    # 但读标题必须优雅降级，而不是把整个列表打成 500。
    (directory / "history.jsonl").mkdir()

    listing = await probe.driver_required.http.list_sessions()
    row = next(row for row in listing["sessions"] if row["id"] == session_id)
    assert row["name"] is None, row
    assert row["tags"] == ["seeded"], row


@pytest.mark.timeout(120)
async def test_corrupt_pending_compact_is_dropped_on_reload(probe: Probe) -> None:
    """损坏的 aux 数据在会话重建时被丢弃并删除，恢复照常可用。"""
    probe.register(MODEL, Turn.of(text="reply"), Turn.of(text="after reload"))
    session = await probe.session(model=MODEL)
    await session.chat("seed")

    driver = probe.driver_required
    await driver.http.unsubscribe(session.session_id, driver.client_id)
    released = await driver.http.release_session(session.session_id)
    assert released["released"] is True, released

    aux = probe.env.session_dir(session.session_id) / "pending_compact.json"
    aux.write_text("{ definitely not json", encoding="utf-8")

    # 重新订阅 = 按需水合（新的 ContextManager 构造时读 aux）。
    await driver.http.subscribe(session.session_id, driver.client_id)
    # 丢弃是**删除**，不是留着等下一次：读路径自愈（下次写入是干净状态）。
    assert not aux.exists(), "corrupt aux must be dropped, not kept around"
    assert session.history.aux("pending_compact") is None
    assert (await session.chat("after reload")).data["result"] == "after reload"


@pytest.mark.timeout(120)
async def test_file_upload_skips_names_occupied_by_a_directory(probe: Probe) -> None:
    """``files/<name>`` 被目录占住 → 换 ``stem-2.ext``，不碰既有条目。"""
    probe.register(MODEL, Turn.of(text="reply"))
    session = await probe.session(model=MODEL)
    driver = probe.driver_required
    files_dir = probe.env.session_dir(session.session_id) / "files"
    files_dir.mkdir(parents=True, exist_ok=True)
    (files_dir / "taken.txt").mkdir()

    response = await driver.http.request(
        "POST",
        "/api/session/files",
        content=b"payload",
        params={"session_id": session.session_id, "name": "taken.txt"},
    )
    uploaded = response["file"]
    assert uploaded["name"] == "taken-2.txt", uploaded
    assert Path(uploaded["path"]).read_bytes() == b"payload"
    assert (files_dir / "taken.txt").is_dir(), (
        "the occupying directory must be left alone"
    )

    # 同名同字节幂等：第二次上传复用同一份（不新造 taken-3.txt）。
    again = await driver.http.request(
        "POST",
        "/api/session/files",
        content=b"payload",
        params={"session_id": session.session_id, "name": "taken.txt"},
    )
    assert again["file"]["name"] == "taken-2.txt", again
    assert sorted(entry.name for entry in files_dir.iterdir()) == [
        "taken-2.txt",
        "taken.txt",
    ]


@pytest.mark.timeout(120)
async def test_a_file_name_too_long_to_disambiguate_is_rejected(probe: Probe) -> None:
    """同名异字节且加后缀越界 → 400，既有文件与目录都不动（不静默改名）。"""
    probe.register(MODEL, Turn.of(text="reply"))
    session = await probe.session(model=MODEL)
    driver = probe.driver_required
    name = "n" * 124 + ".txt"  # 恰好 128 字节 = 上限：合法
    first = await driver.http.request(
        "POST",
        "/api/session/files",
        content=b"one",
        params={"session_id": session.session_id, "name": name},
    )
    assert first["file"]["name"] == name

    # 同名同字节幂等（不触发改名，因此不会撞上新名字的上限）。
    same = await driver.http.request(
        "POST",
        "/api/session/files",
        content=b"one",
        params={"session_id": session.session_id, "name": name},
    )
    assert same["file"]["name"] == name
    # 异字节再来一份：候选名 <stem>-2.txt 顶出 128 字节上限 → 显式 400（不截断 stem）。
    with pytest.raises(DriverHttpError) as excinfo:
        await driver.http.request(
            "POST",
            "/api/session/files",
            content=b"three",
            params={"session_id": session.session_id, "name": name},
        )
    assert excinfo.value.status == 400, excinfo.value
    assert "too long to disambiguate" in excinfo.value.call.response["detail"]
    files_dir = probe.env.session_dir(session.session_id) / "files"
    assert sorted(entry.name for entry in files_dir.iterdir()) == [name]
    assert (files_dir / name).read_bytes() == b"one"


@pytest.mark.timeout(120)
async def test_media_object_that_cannot_be_read_is_a_404(probe: Probe) -> None:
    """媒体对象读不动（同名对象是个目录）→ 404，不打 500。"""
    probe.register(MODEL, Turn.of(text="reply"))
    session = await probe.session(model=MODEL)
    media_id = "0" * 64
    (probe.env.session_dir(session.session_id) / "media" / media_id).mkdir(parents=True)

    with pytest.raises(DriverHttpError) as excinfo:
        await probe.driver_required.http.request(
            "GET",
            "/api/session/media",
            params={"session_id": session.session_id, "media_id": media_id},
        )
    assert excinfo.value.status == 404, excinfo.value
    assert excinfo.value.call.response["detail"] == "media not found"


@pytest.mark.timeout(120)
async def test_unwritable_metadata_degrades_to_in_process_state(probe: Probe) -> None:
    """metadata 写不进去：回合仍收口、显式动作在进程内生效、消息不落成标题。"""
    probe.register(MODEL, Turn.of(text="first"), Turn.of(text="slow"))
    # 模型切换后的一轮由新模型（同一 provider 的另一条剧本）承担。
    probe.register(OTHER_MODEL, Turn.of(text="recovered"))
    session = await probe.session(model=MODEL)
    await session.chat("seed")
    session_id = session.session_id
    metadata_path = probe.env.session_dir(session_id) / "metadata.json"
    assert metadata_path.is_file()

    # 回合在飞时把 metadata.json 换成目录：此后每次 metadata 写都必然 OSError。
    with probe.provider.hold_first_content(MODEL) as reached:
        task = asyncio.create_task(session.chat("slow turn"))
        await reached.wait()
        metadata_path.unlink()
        metadata_path.mkdir()
    # 退出 with 即放行（首正文帧之后）；回合收口照常发生。
    result = await task
    assert result.data["result"] == "slow", result.data
    # 回合收口成功（用量账本落盘失败只留 warning，绝不拖垮回合）。
    assert probe.history(session).messages()[-1]["role"] == "assistant"

    # 显式动作在进程内生效（落盘失败只 WARN，切换 / 开关都算已生效）。
    updated = await probe.driver_required.http.request(
        "POST",
        "/api/session/update",
        body={"session_id": session_id, "yolo": True},
    )
    assert updated["ok"] is True
    info = await probe.driver_required.http.get_session_info(session_id)
    assert info["yolo"] is True, info

    switched = await probe.driver_required.http.request(
        "POST",
        "/api/session/update",
        body={"session_id": session_id, "model_id": OTHER_MODEL},
    )
    assert switched["ok"] is True
    info = await probe.driver_required.http.get_session_info(session_id)
    assert info["model_id"] == OTHER_MODEL, info

    # 送不出去的消息：写盘失败 → 一次大声失败，且**不**把这条消息落成标题。
    before = probe.history(session).records
    with pytest.raises(DriverHttpError) as excinfo:
        await probe.driver_required.http.request(
            "POST",
            "/api/session/send",
            body={"session_id": session_id, "content": "never delivered"},
            # 500 由未捕获异常直接形成，响应后连接被关闭；显式要求不复用，
            # 免得下一请求撞上 keep-alive 竞态（与本场景的断言无关的噪声）。
            headers={"connection": "close"},
        )
    assert excinfo.value.status == 500, excinfo.value
    assert probe.history(session).records == before, "failed send must not append"
    info = await probe.driver_required.http.get_session_info(session_id)
    assert info["session_name"] != "never delivered", info

    # 修复磁盘后照常工作：新消息拿到自动标题，回合正常收口。
    metadata_path.rmdir()
    assert (await session.chat("recovered")).data["result"] == "recovered"
    # 标题仍是第一条真正送出的消息（失败那条没有顶掉它）。
    metadata = probe.history(session).metadata()
    assert metadata is not None
    assert metadata["session_name"] == "seed"
    assert metadata_path.is_file()


@pytest.mark.timeout(120)
async def test_metadata_record_survives_a_partially_unreadable_file(
    probe: Probe,
) -> None:
    """metadata 里的垃圾标签 / 标签记录在读取路径上被清洗，不把列表打挂。"""
    _seed_session(
        probe,
        "seeded-dirty-tags",
        metadata={
            "session_name": "Dirty",
            "tags": ["ok-tag", "bad tag", "-leading"],
            "tag_meta": {
                "ok-tag": {"added_at": "2020-01-01T00:00:00"},
                "ghost": {"added_at": "2020-01-01T00:00:00"},
                "ok-broken": "not-a-record",
            },
        },
        history=_line({"role": "user", "content": "hello", "uuid": "u1"}),
    )
    _seed_session(
        probe,
        "seeded-dirty-tag-meta",
        metadata={"session_name": "Dirty2", "tags": ["ok-tag"], "tag_meta": "nope"},
        history=_line({"role": "user", "content": "hello", "uuid": "u1"}),
    )
    listing = await probe.driver_required.http.list_sessions()
    rows = {row["id"]: row for row in listing["sessions"]}
    assert rows["seeded-dirty-tags"]["tags"] == ["ok-tag"], rows["seeded-dirty-tags"]
    assert rows["seeded-dirty-tags"]["tag_meta"] == {
        "ok-tag": {"added_at": "2020-01-01T00:00:00"}
    }, rows["seeded-dirty-tags"]
    # 非 dict 的 tag_meta 整体降级为「没有记录」。
    assert rows["seeded-dirty-tag-meta"]["tag_meta"] in (None, {}), rows[
        "seeded-dirty-tag-meta"
    ]
    assert rows["seeded-dirty-tag-meta"]["tags"] == ["ok-tag"]


@pytest.mark.timeout(120)
async def test_create_over_a_path_occupied_by_a_file(probe: Probe) -> None:
    """id 指向的位置被**文件**占住时 create 仍返回该 id（写失败留给写路径）。"""
    occupied = "occupied-by-file"
    blocker = probe.env.sessions_path / occupied
    blocker.write_text("not a session dir", encoding="utf-8")

    created = await probe.driver_required.http.request(
        "POST", "/api/session/create", body={"session_id": occupied}
    )
    assert created["session_id"] == occupied, created
    # 幂等：再要一次还是同一个 id（不因为占位文件而每次造新会话）。
    again = await probe.driver_required.http.request(
        "POST", "/api/session/create", body={"session_id": occupied}
    )
    assert again["session_id"] == occupied, again
    # 存储根里的杂物文件同样不成会话（同名 id 除外，那是上一段的占用场景）。
    (probe.env.sessions_path / "notes.txt").write_text("stray", encoding="utf-8")
    listing = await probe.driver_required.http.list_sessions()
    assert "notes.txt" not in {row["id"] for row in listing["sessions"]}
    assert blocker.read_text(encoding="utf-8") == "not a session dir"
    assert not blocker.is_dir()
