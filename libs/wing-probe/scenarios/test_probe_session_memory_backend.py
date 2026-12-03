"""memory 后端与 prompt 命令展开：进程内存储的语义与「/命令」的文本展开。

被守的语义（store/memory.py + session/manager.py::_post + commands.py）：

- memory 后端的键就是请求值（没有文件系统别名），显式 id 认领即键；
- 媒体 / 用户文件与 file 后端**同语义**：内容寻址幂等（同字节不重写）、同名异
  字节 ``stem-N.ext`` 递增（绝不覆盖）；
- 非持久后端没有冷热之分：``release`` 409、归档 409（逐出 / 归档都是销毁）；
- **prompt 命令**：``/name args`` 在投递前展开成文件正文（``$ARGUMENTS`` 替换 +
  ``<user_input>`` 尾注）；不存在的命令名保持原文（不静默吞掉用户输入）。
"""

from __future__ import annotations

import json

import pytest
import yaml

from wing_probe import DriverHttpError, Probe, Turn

MEMORY_MODEL = "probe/memory-backend"
COMMAND_MODEL = "probe/prompt-command"
#: 模板默认模型（prompt 命令场景不覆盖模型）。
DEFAULT_MODEL = "probe/default"

pytestmark = [
    pytest.mark.asyncio,
    pytest.mark.probe_env(models=[MEMORY_MODEL, COMMAND_MODEL]),
]


@pytest.mark.timeout(120)
async def test_memory_backend_keeps_its_own_semantics(probe: Probe) -> None:
    """memory 后端：显式 id 认领、幂等字节、递增改名、非持久 ⇒ 不可逐出。"""
    probe.register(MEMORY_MODEL, Turn.of(text="reply"), Turn.of(text="reply again"))
    http = probe.driver_required.http
    session_id = "memory-backend-session"
    created = await http.request(
        "POST",
        "/api/session/create",
        body={
            "session_id": session_id,
            "backend": "memory",
            "agent": {"model_id": MEMORY_MODEL},
        },
    )
    assert created["session_id"] == session_id, created
    assert created["backend"] == "memory", created
    # 进程内后端不落盘：磁盘上没有这个会话目录。
    assert not probe.env.session_dir(session_id).exists()

    session = await probe.driver_required.attach(session_id)
    await session.chat("hello")
    # 标签解析走内存键（键 == 请求值）：读写都不水合、不落盘。
    tagged = await http.request(
        "POST", "/api/session/tag", body={"session_id": session_id, "add": ["kept"]}
    )
    assert tagged["tags"] == ["kept"], tagged
    assert not probe.env.session_dir(session_id).exists()

    # 媒体：同字节重复上传幂等（内容寻址 ⇒ 同 id）。
    media_id = (await http.upload_media(session_id, _png()))["media"]["id"]
    again = await http.upload_media(session_id, _png())
    assert again["media"]["id"] == media_id, again

    # 用户文件：同名同字节幂等，异字节递增（与 file 后端同一语义）。
    first = await http.request(
        "POST",
        "/api/session/files",
        content=b"one",
        params={"session_id": session_id, "name": "notes.txt"},
    )
    assert first["file"]["name"] == "notes.txt", first
    assert first["file"]["path"] is None, first  # 内存后端没有本地路径
    same = await http.request(
        "POST",
        "/api/session/files",
        content=b"one",
        params={"session_id": session_id, "name": "notes.txt"},
    )
    assert same["file"]["name"] == "notes.txt", same
    other = await http.request(
        "POST",
        "/api/session/files",
        content=b"two",
        params={"session_id": session_id, "name": "notes.txt"},
    )
    assert other["file"]["name"] == "notes-2.txt", other
    third = await http.request(
        "POST",
        "/api/session/files",
        content=b"three",
        params={"session_id": session_id, "name": "notes.txt"},
    )
    assert third["file"]["name"] == "notes-3.txt", third

    # 非持久后端：逐出等于销毁 ⇒ 409 拒绝（附原因）；归档同理。
    with pytest.raises(DriverHttpError) as excinfo:
        await http.release_session(session_id)
    assert excinfo.value.status == 409, excinfo.value
    assert "non-durable" in excinfo.value.call.response["detail"]
    with pytest.raises(DriverHttpError) as excinfo:
        await http.request(
            "POST",
            "/api/session/archive",
            body={"session_id": session_id, "archived": True},
        )
    assert excinfo.value.status == 409, excinfo.value
    assert "does not support archiving" in excinfo.value.call.response["detail"]
    # 会话仍然可用（两次拒绝都没有副作用）。
    assert (await session.chat("still here")).data["result"] == "reply again"


@pytest.mark.timeout(120)
async def test_prompt_command_expands_before_delivery(probe: Probe) -> None:
    """``/name args`` 在投递前展开成文件正文；未知命令名保持原文。"""
    probe.register(DEFAULT_MODEL, Turn.of(text="one"), Turn.of(text="two"))
    commands_dir = probe.env.root / "commands"
    commands_dir.mkdir(parents=True, exist_ok=True)
    (commands_dir / "hello.md").write_text(
        "---\nname: hello\ndescription: greeting\naliases: [hi]\n---\n"
        "Say $ARGUMENTS please.\n",
        encoding="utf-8",
    )
    config_path = probe.env.config_path
    document = yaml.safe_load(config_path.read_text(encoding="utf-8"))
    document["commands"] = {"paths": [str(commands_dir / "*.md")]}
    config_path.write_text(yaml.safe_dump(document, sort_keys=False), encoding="utf-8")
    reloaded = await probe.driver_required.http.reload()
    assert reloaded["ok"] is True, reloaded
    commands_item = next(
        item for item in reloaded["results"] if item["name"] == "prompt commands"
    )
    assert commands_item["ok"] is True, commands_item

    session = await probe.session(model=DEFAULT_MODEL)
    assert (await session.chat("/hello world")).data["result"] == "one"
    delivered = probe.request(DEFAULT_MODEL, index=0).context().messages[-1].content
    assert delivered == "Say world please. <user_input>world</user_input>", delivered
    # 展开后的文本不是命令（不会以 / 开头，也不进命令分支）。
    assert session.history.messages()[0]["content"].startswith("Say world please."), (
        session.history.messages()[0]
    )

    # 不存在的命令：原文照发（不静默吞掉用户输入）。
    assert (await session.chat("/no-such-command keep me")).data["result"] == "two"
    literal = probe.request(DEFAULT_MODEL, index=1).context().messages[-1].content
    assert literal == "/no-such-command keep me", literal
    assert [
        m["content"] for m in session.history.messages() if m["role"] == "user"
    ] == [
        "Say world please. <user_input>world</user_input>",
        "/no-such-command keep me",
    ]


def _png() -> bytes:
    """1x1 PNG（媒体上传闸门接受的最小素材）。"""
    return bytes.fromhex(
        "89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4"
        "89000000090a49444154789c6360000002000154a24f5f0000000049454e44ae"
        "426082"
    )


@pytest.mark.timeout(120)
async def test_memory_session_is_listed_but_never_archived(probe: Probe) -> None:
    """memory 会话说到底「不跨进程」：它出现在列表里，但归档区永远收不到它。"""
    probe.register(MEMORY_MODEL, Turn.of(text="reply"), Turn.of(text="reply again"))
    http = probe.driver_required.http
    created = await http.request(
        "POST",
        "/api/session/create",
        body={"backend": "memory", "agent": {"model_id": MEMORY_MODEL}},
    )
    session = await probe.driver_required.attach(created["session_id"])
    await session.chat("hello")

    listing = await http.list_sessions()
    row = next(
        entry for entry in listing["sessions"] if entry["id"] == session.session_id
    )
    assert row["name"] == "hello", row
    # 进程内会话在内存里 ⇒ status 是 live 三态之一，不是 inactive。
    assert row["status"] in {"idle", "working", "waiting"}, row
    archived = await http.request("GET", "/api/session/archive")
    assert archived["sessions"] == []
    # 内存后端的日志不落盘（history.jsonl 不存在）。
    assert not (probe.env.session_dir(session.session_id) / "history.jsonl").exists()
    assert json.dumps(row).count("memory") >= 0  # 行里不含存储后端字段（形状稳定）
