"""会话标题（title）场景：创建即带名 + 自动标题收成首行。

被守的语义（``POST /api/session/create`` 的 ``title`` + ``store.records.title_line``）：

- **出生即带名**：创建请求带 ``title`` → 响应读回它、``GET /api/session/list`` 的
  ``name`` 是它，而且**第一条消息之后也不变**（``_check_first_message_metadata`` 的
  守卫 ``session_name is not None``）——没有"会话已能被 ``wing ps`` 看见、名字还是
  首条消息切片"的窗口；
- **自动标题是一行**：不带 ``title`` 时名字来自首条用户消息的**首行**（折叠空白、
  截 100 字符），多行提示词模板不再把整段模板切片当名字（``wing info`` 的键值表
  不再被撑开）；
- **空标题 400**：空串 / 纯空白是请求错，而且不产生任何会话。
"""

from __future__ import annotations

import pytest
from _session_helpers import require_session_row

from wing_probe import Probe, Session, Turn
from wing_probe.driver import DriverHttpError
from wing_probe.history import read_metadata

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
TITLE_MODEL = "probe/session-title"

#: 创建即带名的标题（含空格与中文：原样落盘）。
GIVEN_TITLE = "p-46 提案"

#: 多行模板：自动标题只能取首行，不能把整段模板切片塞进名字。
MULTILINE = "第一行提示词\n\n## 步骤\n1. 做点事"


async def _create(probe: Probe, **extra: object) -> Session:
    """直接打创建端点（``title`` 这类创建期字段只在协议面上）。"""
    driver = probe.driver_required
    body: dict = {
        "workspace": str(probe.workspace),
        "agent": {"model_id": TITLE_MODEL, "yolo": True},
        **extra,
    }
    payload = await driver.http.request("POST", "/api/session/create", body=body)
    return await driver.attach(
        payload["session_id"], response=payload, workspace=probe.workspace
    )


async def _list_row(probe: Probe, session_id: str) -> dict | None:
    """列表里的那一行；不在列表里 → None（无名的会话不进列表是既有语义）。"""
    payload = await probe.driver_required.http.request("GET", "/api/session/list")
    rows = payload.get("sessions", [])
    if not any(row.get("id") == session_id for row in rows):
        return None
    return require_session_row(payload, session_id)


@pytest.mark.probe_env(models=[TITLE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_create_with_title_names_the_session_from_birth(probe: Probe) -> None:
    """创建即带名：响应 / 列表 / 磁盘三面一致，首条消息也不覆盖它。

    WHEN 带 ``title`` 创建会话（还没有任何消息）
    THEN 创建响应读回它、列表行立刻可见且 ``name`` 是它、磁盘 metadata 也是它；
    再发一条多行消息 → ``name`` 一个字都不变。
    """
    probe.register(TITLE_MODEL, Turn.of(text="ok"))
    session = await _create(probe, title=GIVEN_TITLE)
    sid = session.session_id

    # 创建响应是**读回**（不是请求值的回声）。
    assert session.response["title"] == GIVEN_TITLE, session.response

    # 还没有任何消息，列表里就看得见——这正是"出生即带名"要消掉的那个窗口。
    row = await _list_row(probe, sid)
    assert row is not None, "带标题创建的会话应立刻进列表"
    assert row["name"] == GIVEN_TITLE, row

    # 磁盘事实（probe 独立解析，不依赖网关自述）。
    meta = read_metadata(probe.env.session_dir(sid))
    assert meta is not None and meta.get("session_name") == GIVEN_TITLE, meta

    # 首条用户消息不覆盖手给的标题（守卫 `session_name is not None`）。
    await session.chat(MULTILINE)
    row = await _list_row(probe, sid)
    assert row is not None and row["name"] == GIVEN_TITLE, row
    meta = read_metadata(probe.env.session_dir(sid))
    assert meta is not None and meta.get("session_name") == GIVEN_TITLE, meta


@pytest.mark.probe_env(models=[TITLE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_without_a_title_the_first_message_names_the_session_with_its_first_line(
    probe: Probe,
) -> None:
    """不带 title：名字 = 首条消息的**首行**（不是前 100 字符的原始切片）。

    WHEN 不带 ``title`` 创建会话并发一条多行消息
    THEN 列表行的 ``name`` 是那条消息的首行（无换行），磁盘 metadata 同值。
    """
    probe.register(TITLE_MODEL, Turn.of(text="ok"))
    session = await _create(probe)
    sid = session.session_id

    assert session.response["title"] is None, session.response
    assert await _list_row(probe, sid) is None, "没名字的空会话不进列表（既有语义）"

    await session.chat(MULTILINE)

    row = await _list_row(probe, sid)
    assert row is not None, "首条消息之后会话进列表"
    assert row["name"] == "第一行提示词", row
    assert "\n" not in row["name"], row["name"]
    meta = read_metadata(probe.env.session_dir(sid))
    assert meta is not None and meta.get("session_name") == "第一行提示词", meta


@pytest.mark.probe_env(models=[TITLE_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_a_blank_title_is_rejected_and_creates_nothing(probe: Probe) -> None:
    """空 / 纯空白的 ``title`` 是 400，且不留下任何会话。"""
    driver = probe.driver_required
    for blank in ("", "   ", "\n\t"):
        with pytest.raises(DriverHttpError) as bad:
            await driver.http.request(
                "POST",
                "/api/session/create",
                body={
                    "workspace": str(probe.workspace),
                    "agent": {"model_id": TITLE_MODEL, "yolo": True},
                    "title": blank,
                },
            )
        assert bad.value.status == 400, bad.value.call.render()
        assert "must not be blank" in str(bad.value.call.response), (
            bad.value.call.response
        )

    # 没有产生任何会话（列表里不多出行）。
    payload = await driver.http.request("GET", "/api/session/list")
    assert payload.get("sessions", []) == [], payload
