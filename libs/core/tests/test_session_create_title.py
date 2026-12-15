"""创建即带名（``create_session(title=...)``）与自动标题的单行规则。

被守的语义（``SessionManager.create_session`` / ``Session.initialize_creation`` /
``Session._check_first_message_metadata``）：

- **出生即带名**：创建请求里的 ``title`` 在同一次 metadata 落盘里写进
  ``session_name``——没有"会话已能被 ``wing ps`` 看见、名字还是首条消息切片"的窗口；
  创建 hook（``before_session_start``）**看得到**它，也能用常规 setter 覆盖；
- **首条用户消息不覆盖它**：``_check_first_message_metadata`` 的守卫是
  ``session_name is not None``，手给的标题必须把它挡住；
- **空标题 400**：空串 / 纯空白 / 不可编码为 UTF-8 都在**任何副作用之前** raise
  （不留已认领的空会话目录，也不留半份 metadata）；写进空串会永久挡住自动标题；
- **先校验、后收养**：id 已存在时非法标题**仍然** 400；合法但已存在则**忽略 + warn**
  （名字是创建时写一次的事实，改名走 ``wing update --title``）；
- **不带 title 行为不变**：首条用户消息仍是自动标题，取法 = ``title_line``
  （见 ``test_title_line.py``；第一条非空行 → 折叠空白 → 截 100 字符）。
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from wing.hooks import hooks
from wing.session import SessionManager
from wing.session.session import Session
from wing.store import FileSessionStore

#: 创建即带名用的标题（含空格与中文：原样落盘，不折叠）。
TITLE = "p-46 提案"


@pytest.fixture
def root(tmp_path: Path) -> Path:
    return tmp_path / "sessions"


@pytest.fixture
def sm(root: Path) -> SessionManager:
    return SessionManager({"file": FileSessionStore(root)})


def _raw(root: Path, session_id: str) -> dict[str, Any]:
    return json.loads((root / session_id / "metadata.json").read_text(encoding="utf-8"))


def _session_dirs(root: Path) -> list[str]:
    if not root.exists():
        return []
    return sorted(p.name for p in root.iterdir() if p.is_dir())


async def _post(session: Session, content: str) -> None:
    """投递一条用户消息（停掉 worker：这些用例不跑 turn、不打网络）。"""
    session.agent._worker.cancel()
    await session.post(content)


# ============================================================
# 创建即带名
# ============================================================


class TestCreateWithTitle:
    """``POST /api/session/create {title}`` 的核心语义。"""

    @pytest.mark.asyncio
    async def test_title_lands_in_metadata_at_creation(
        self, sm: SessionManager, root: Path
    ):
        session = sm.create_session(title=TITLE)

        assert session.session_name == TITLE
        assert _raw(root, session.session_id)["session_name"] == TITLE

    @pytest.mark.asyncio
    async def test_first_user_message_does_not_override_the_given_title(
        self, sm: SessionManager, root: Path
    ):
        """守卫 ``session_name is not None``：手给的标题挡住自动标题。"""
        session = sm.create_session(title=TITLE)

        await _post(session, "首条消息\n第二行")

        assert session.session_name == TITLE
        assert _raw(root, session.session_id)["session_name"] == TITLE

    @pytest.mark.asyncio
    async def test_without_a_title_the_first_message_still_names_the_session(
        self, sm: SessionManager, root: Path
    ):
        """不带 title → 行为照旧，只是自动标题收成了首行。"""
        session = sm.create_session()
        assert session.session_name is None

        await _post(session, "第一行\n第二行")

        assert session.session_name == "第一行"
        assert _raw(root, session.session_id)["session_name"] == "第一行"

    @pytest.mark.asyncio
    async def test_blank_first_message_leaves_the_name_unset_for_later_text(
        self, sm: SessionManager, root: Path
    ):
        """全空白的首条消息不写标题（写进空串会永久挡住后续自动标题）。"""
        session = sm.create_session()

        await _post(session, "  \n  ")
        assert session.session_name is None

        await _post(session, "后来的文本")
        assert session.session_name == "后来的文本"
        assert _raw(root, session.session_id)["session_name"] == "后来的文本"

    @pytest.mark.asyncio
    async def test_creation_hook_sees_the_title_and_can_override_it(
        self, sm: SessionManager, root: Path
    ):
        """标题写在 ``before_session_start`` 之前：hook 看得到、可用 setter 覆盖。"""
        seen: list[str | None] = []

        def hook(session: Session, **_: object) -> None:
            seen.append(session.session_name)
            session.set_title("hook 起的名字")

        hooks.on("before_session_start")(hook)
        try:
            session = sm.create_session(title=TITLE)
        except BaseException:
            hooks.off("before_session_start", hook)
            raise
        assert hooks.off("before_session_start", hook)

        assert seen == [TITLE]
        assert session.session_name == "hook 起的名字"
        assert _raw(root, session.session_id)["session_name"] == "hook 起的名字"


# ============================================================
# 校验：空 / 纯空白 / 非 UTF-8 都必须在任何副作用之前 400
# ============================================================


class TestInvalidTitle:
    @pytest.mark.parametrize("title", ["", "   ", "\n\t "])
    def test_blank_title_is_rejected_without_leaving_anything(
        self, sm: SessionManager, root: Path, title: str
    ):
        with pytest.raises(ValueError, match="session title must not be blank"):
            sm.create_session(title=title)

        assert _session_dirs(root) == []
        assert sm.list_sessions() == []

    def test_non_utf8_title_is_rejected_before_claiming_the_id(
        self, sm: SessionManager, root: Path
    ):
        """孤立代理字符：合法 JSON，但落盘就会炸——所以先在闸门里 400。"""
        bad = "标题\ud800"
        with pytest.raises(ValueError, match="UTF-8"):
            sm.create_session(session_id="20250102-030405-abcdef", title=bad)

        # 先校验、后认领：连会话目录都不该出现（否则下次 create 会收养空壳）。
        assert _session_dirs(root) == []
        assert not FileSessionStore(root).exists("20250102-030405-abcdef")

    @pytest.mark.asyncio
    async def test_a_valid_title_is_stored_verbatim(
        self, sm: SessionManager, root: Path
    ):
        """原样写入调用方的字符串——创建期不改写它（折叠是自动标题的事）。"""
        title = "  p-46 提案   带  空格  "
        session = sm.create_session(title=title)

        assert session.session_name == title
        assert _raw(root, session.session_id)["session_name"] == title

    @pytest.mark.parametrize(
        "title",
        [
            "第一行\n第二行",  # 换行
            "行尾\r\n",  # CRLF
            "带制表符\t的名字",  # 控制字符
            "带\u2028行分隔符",  # Unicode 行分隔符
        ],
    )
    def test_a_multi_line_title_is_rejected(
        self, sm: SessionManager, root: Path, title: str
    ):
        """名字是一行展示字段：换行会把 `wing ps` 的列与 `wing info` 的键值表撑开。"""
        with pytest.raises(ValueError, match="single line"):
            sm.create_session(title=title)

        assert _session_dirs(root) == []

    def test_a_title_is_capped_at_the_auto_title_length(
        self, sm: SessionManager, root: Path
    ):
        """与自动标题同一条口径：≤ 100 字符（它已经占 ``/api/session/list`` 的三成字节）。"""
        with pytest.raises(ValueError, match="at most 100 characters"):
            sm.create_session(title="x" * 101)

        assert _session_dirs(root) == []


# ============================================================
# create-or-adopt：先校验、后收养；合法但已存在 → 忽略 + warn
# ============================================================


class TestAdoptIgnoresTitle:
    @pytest.mark.asyncio
    async def test_existing_title_wins_and_the_ignored_one_is_logged(
        self, sm: SessionManager, wing_warnings: list[str]
    ):
        existing = sm.create_session(session_id="20250102-030405-abcdef")
        existing.set_title("既有名字")

        adopted = sm.create_session(
            session_id="20250102-030405-abcdef", title="被忽略的名字"
        )

        assert adopted is existing
        assert adopted.session_name == "既有名字"
        text = "\n".join(wing_warnings)
        assert "create-or-adopt ignores title" in text, wing_warnings
        assert "被忽略的名字" in text, wing_warnings

    @pytest.mark.asyncio
    async def test_a_blank_title_is_still_400_when_the_id_exists(
        self, sm: SessionManager
    ):
        """先校验、后收养：非法标题不被"已存在 → 收养"吞成 200。"""
        existing = sm.create_session(session_id="20250102-030405-abcdef")
        existing.set_title("既有名字")

        with pytest.raises(ValueError, match="session title must not be blank"):
            sm.create_session(session_id="20250102-030405-abcdef", title="  ")

        assert existing.session_name == "既有名字"
