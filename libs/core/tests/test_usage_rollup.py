"""tests/test_usage_rollup.py — 用量卷（``usage_rollup``）：对拍、不变量、幂等、失败回退。

卷是审计流水的**派生投影**：写侧由 ``audit/recorder.py`` 在同一个事务里 upsert，
读侧 ``MetricsStore`` 换源（``ensure_usage_rollup()`` 为 False 时回退现算）。本文件钉四件事：

- **对拍**（核心）：同一批流水，卷源与现算源（回退路径）在 7 个维度 × 11 个度量的
  ``totals`` / ``rows`` / ``range`` / ``truncated`` 上逐字段相等。流水显式混入：
  空会话（NULL ``session_id``）、跨天、同会话多模型多工具、窗口边界日（``since`` 当天 /
  ``until`` 当天）、**带 ``tool_call_id`` 的定向答复**、**``duration_ms=None`` 的合成
  工具结果**，以及作用域两态（``session_id`` 单点 / ``tree=true``）。
- **不变量**：卷的度量和 == 审计行数（卷不多算也不少算）。
- **幂等**：``ensure_usage_rollup`` 重跑不翻倍（``built=1`` 短路）；卷被清空 / ``force``
  重建结果逐值相同。
- **失败回退**：库降级 / 写锁被占 / 卷表缺失 → 返回 False → 端点仍给出**非零**且与现算
  一致的读数（任何情况下都不返回全零）。

播种一律走生产写入路径（``_support.seed_*`` → ``AuditRecorder.on_event`` 或
``AuditRecorder.record_user_message``），与 ``test_metrics_store.py`` 同一条纪律。
"""

from __future__ import annotations

import asyncio
import sqlite3
from contextlib import closing, contextmanager
from datetime import date, timedelta
from pathlib import Path
from typing import Any

import pytest

from wing.audit.recorder import AuditRecorder
from wing.db import Database, get_database
from wing.event import ToolCallResultEvent
from wing.metrics import (
    MEASURE_FIELDS,
    MetricsStore,
    Window,
    record_session_created,
    usage_report,
)
from wing.metrics import store as store_module
from wing.metrics.report import GROUP_BY_VALUES
from wing.metrics.usage_rollup import ensure_usage_rollup
from wing.telemetry.registry import registry

from _support import local_time, seed_llm_call, seed_tool_call, seed_user_message

TODAY = date.today()
YESTERDAY = TODAY - timedelta(days=1)
TWO_DAYS_AGO = TODAY - timedelta(days=2)
#: 窗口起点：落在边界日上的那行流水用它当 ``since``。
SINCE_DAY = TODAY - timedelta(days=6)

SINCE = SINCE_DAY.isoformat()
UNTIL = TODAY.isoformat()


def _dump() -> list[tuple[Any, ...]]:
    """卷的全部行（稳定排序）——「重建结果逐值相同」的比较基准。"""
    return [
        tuple(row)
        for row in get_database().query(
            "SELECT day, session_id, provider, model, tool_name, llm_calls,"
            " tool_calls, tool_errors, user_messages, human_messages,"
            " prompt_tokens, completion_tokens, cached_tokens, llm_time_ms,"
            " tool_time_ms FROM usage_rollup"
            " ORDER BY day, session_id, provider, model, tool_name"
        )
    ]


def _built() -> int | None:
    rows = get_database().query("SELECT built FROM usage_rollup_meta WHERE id = 1")
    return rows[0]["built"] if rows else None


def _delta(before: dict[str, float], sample: str) -> float:
    now = {
        key: float(value)
        for line in registry.render().splitlines()
        if not line.startswith("#")
        for key, value in (line.rsplit(" ", 1),)
    }
    return now.get(sample, 0) - before.get(sample, 0)


def _samples() -> dict[str, float]:
    return {
        key: float(value)
        for line in registry.render().splitlines()
        if not line.startswith("#")
        for key, value in (line.rsplit(" ", 1),)
    }


def _live(monkeypatch: pytest.MonkeyPatch, fn: Any) -> Any:
    """强制走**现算源**跑一次（把「卷可用吗」钉成 False）。"""
    with monkeypatch.context() as m:
        m.setattr(store_module, "ensure_usage_rollup", lambda *a, **k: False)
        return fn()


def _seed_mixed() -> None:
    """一批覆盖各口径的流水（对拍素材）。

    - 血缘树 ``root-1 → child-1 → grand-1`` + 另一棵树 ``other-1``（作用域两态）；
    - 跨天：``SINCE`` 边界日 / 前天 / 昨天 / 今天（``until`` 边界日）；
    - 同会话多模型多 provider、多工具、失败的工具调用；
    - **空会话**：一条 ``session_id=None`` 的 LLM 调用（进 ``llm_calls`` / token，
      不进任何会话桶，``sessions`` 也不计）；
    - **两类不进用量的行**：带 ``tool_call_id`` 的定向 Ask 答复（审计照写、卷不写）、
      ``duration_ms=None`` 的合成工具结果（审计与卷都不写）；
    - **退化键**：``model`` / ``provider`` 为空串的 LLM 行 + ``tool_name`` 为空的工具行
      （``LLMUsage.model`` 缺省就是 ``""``）——它们的格子与消息格同键，所以三侧事实
      会合并成一行；两条源必须给出同一个桶（`/` 与 `''`），不能把这行过滤掉；
    - 窗口外的一行（``until`` 的次日）：窗口过滤必须把它挡掉。
    """
    record = AuditRecorder()
    record_session_created("root-1", workspace="/proj/a", template_name="coder")
    record_session_created(
        "child-1",
        parent_session_id="root-1",
        workspace="/proj/a",
        template_name="coder",
    )
    record_session_created("grand-1", parent_session_id="child-1", workspace="/proj/b")
    record_session_created("other-1", workspace="/proj/b")

    # 昨天：root-1 两个模型 + 一个工具，child-1 一个失败工具 + 一条消息
    seed_llm_call(
        "root-1",
        local_time(YESTERDAY, 9),
        model="m1",
        provider="p1",
        prompt=100,
        completion=10,
        cached=40,
        duration_ms=500,
    )
    seed_llm_call(
        "root-1",
        local_time(YESTERDAY, 10),
        model="m2",
        provider="p1",
        prompt=50,
        completion=5,
        cached=0,
        duration_ms=0,
    )
    seed_tool_call("root-1", local_time(YESTERDAY, 11), tool_name="Bash")
    seed_tool_call(
        "child-1",
        local_time(YESTERDAY, 11),
        tool_name="Edit",
        success=False,
        duration_ms=7,
    )
    seed_user_message("child-1", local_time(YESTERDAY, 12))
    # 今天：grand-1 用另一个 provider，other-1 一条 wake 发送方的消息
    seed_llm_call(
        "grand-1",
        local_time(TODAY, 9),
        model="m1",
        provider="p2",
        prompt=10,
        completion=1,
        cached=0,
    )
    seed_tool_call(
        "other-1", local_time(TWO_DAYS_AGO, 8), tool_name="Bash", duration_ms=30
    )
    record.record_user_message(
        "other-1",
        created_at=local_time(TODAY, 10),
        origin_session_id="sched",
        sender="wake",
        tool_call_id=None,
    )
    # 边界日：since 当天 23:00 与 until 当天 23:00 各一条；until 次日一条（窗口外）
    seed_llm_call(
        "edge-since", local_time(SINCE_DAY, 23), prompt=7, completion=0, cached=0
    )
    seed_user_message("edge-until", local_time(TODAY, 23))
    seed_llm_call("edge-after", local_time(TODAY + timedelta(days=1), 0), prompt=1)
    # 空会话（NULL session_id）
    seed_llm_call(None, local_time(TODAY, 8), prompt=3, completion=0, cached=0)
    # 退化键：model / provider 为空串的 LLM 行 + tool_name 为空的工具行 + 一条消息，
    # 三者同一格（day × session × '' × '' × ''）
    seed_llm_call(
        "deg-1",
        local_time(YESTERDAY, 16),
        model="",
        provider="",
        prompt=2,
        completion=0,
        cached=0,
    )
    seed_tool_call("deg-1", local_time(YESTERDAY, 16), tool_name="")
    seed_user_message("deg-1", local_time(YESTERDAY, 16))
    # 定向 Ask 答复：审计照写，用量口径不收
    record.record_user_message(
        "root-1",
        created_at=local_time(YESTERDAY, 13),
        origin_session_id=None,
        sender="user",
        tool_call_id="ask-1",
    )
    # 合成工具结果（未真实执行）：两张表都不写
    record.on_event(
        ToolCallResultEvent(
            session_id="root-1",
            request_id="req",
            tool_name="Bash",
            tool_args={},
            tool_call_id="tc-synth",
            tool_result="interrupted",
            tool_success=False,
            tool_media=[],
            duration_ms=None,
            created_at=local_time(YESTERDAY, 14),
        )
    )


#: 对拍的窗口 / 作用域矩阵：缺省窗口、单日边界窗、`since=all`、作用域两态、截断。
_PARITY_CASES: tuple[dict[str, Any], ...] = (
    {"since": SINCE, "until": UNTIL},
    {"since": SINCE, "until": UNTIL, "limit": 2},
    {"since": SINCE_DAY.isoformat(), "until": SINCE_DAY.isoformat()},
    {"since": TODAY.isoformat(), "until": TODAY.isoformat()},
    {"since": "all", "until": UNTIL},
    {"since": SINCE, "until": UNTIL, "session_id": "root-1"},
    {"since": SINCE, "until": UNTIL, "session_id": "root-1", "tree": True},
    {"since": "all", "until": UNTIL, "session_id": "child-1", "tree": True},
)


# ============================================================
# 对拍：卷源 ≡ 现算源
# ============================================================


class TestParity:
    @pytest.mark.parametrize("group_by", GROUP_BY_VALUES)
    def test_both_sources_agree_field_by_field(
        self, group_by: str, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """7 个维度 × 8 组窗口/作用域，``totals`` / ``rows`` / ``range`` 逐字段相等。"""
        _seed_mixed()

        for case in _PARITY_CASES:
            rollup = usage_report(group_by=group_by, **case)
            live = _live(
                monkeypatch, lambda c=case: usage_report(group_by=group_by, **c)
            )
            assert rollup == live, (group_by, case)

    def test_store_level_reads_agree(self, monkeypatch: pytest.MonkeyPatch) -> None:
        """``MetricsStore`` 的聚合结果和 ``earliest_day`` 在两源间逐值相同。"""
        _seed_mixed()
        window = Window(since=SINCE_DAY, until=TODAY)
        rollup_store = MetricsStore()
        built = rollup_store.earliest_day()

        def _reads() -> dict[str, Any]:
            store = MetricsStore()
            return {
                "totals": store.totals(window),
                "by_day": store.by_day(window),
                "by_session": store.by_session(window),
                "by_origin": store.by_origin(window),
                "by_model": store.by_model(window),
                "by_tool": store.by_tool(window),
                "earliest_day": store.earliest_day(),
            }

        rolled = _reads()
        lived = _live(monkeypatch, _reads)

        assert rolled == lived
        assert rolled["earliest_day"] == built == SINCE_DAY.isoformat()

    def test_degenerate_keys_are_merged_not_dropped(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """``model`` / ``provider`` / ``tool_name`` 为空串的行：与消息格同键，合并后仍可归因。

        用 ``model <> ''`` / ``tool_name <> ''`` 过滤会把这行**整行丢掉**（现算源却有
        ``/`` 与 ``''`` 两个桶）——按事实列（``llm_calls > 0`` / ``tool_calls > 0``）
        过滤两条源才同解。
        """
        _seed_mixed()

        def _models() -> dict:
            return usage_report(since=SINCE, until=UNTIL, group_by="model", limit=200)

        def _tools() -> dict:
            return usage_report(since=SINCE, until=UNTIL, group_by="tool", limit=200)

        rolled_models, lived_models = _models(), _live(monkeypatch, _models)
        rolled_tools, lived_tools = _tools(), _live(monkeypatch, _tools)

        assert rolled_models == lived_models
        assert rolled_tools == lived_tools
        assert "/" in {row["key"] for row in rolled_models["rows"]}
        assert "" in {row["key"] for row in rolled_tools["rows"]}

    def test_empty_session_rows_are_counted_but_never_bucketed(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """``session_id=NULL`` 的调用：进 ``llm_calls`` / token，不进 ``sessions`` 与行。"""
        seed_llm_call(None, local_time(TODAY, 8), prompt=3, completion=0, cached=0)
        seed_llm_call("s1", local_time(TODAY, 9), prompt=1, completion=0, cached=0)

        assert ensure_usage_rollup()
        rows = get_database().query(
            "SELECT session_id FROM usage_rollup ORDER BY session_id"
        )
        assert [row["session_id"] for row in rows] == ["", "s1"]

        rollup = usage_report(since=UNTIL, until=UNTIL, group_by="session")
        live = _live(
            monkeypatch,
            lambda: usage_report(since=UNTIL, until=UNTIL, group_by="session"),
        )
        assert rollup == live
        assert rollup["totals"]["llm_calls"] == 2
        assert rollup["totals"]["sessions"] == 1
        assert [row["key"] for row in rollup["rows"]] == ["s1"]


# ============================================================
# 不变量与格子形状
# ============================================================


class TestInvariants:
    def test_measure_sums_equal_audit_row_counts(self) -> None:
        """卷的度量和 == 审计行数（含 token / 耗时与两类不进用量的行）。"""
        _seed_mixed()
        assert ensure_usage_rollup() is True
        assert _built() == 1

        db = get_database()
        rollup = db.query(
            "SELECT SUM(llm_calls) AS llm_calls, SUM(tool_calls) AS tool_calls,"
            " SUM(tool_errors) AS tool_errors, SUM(user_messages) AS user_messages,"
            " SUM(human_messages) AS human_messages,"
            " SUM(prompt_tokens) AS prompt_tokens,"
            " SUM(completion_tokens) AS completion_tokens,"
            " SUM(cached_tokens) AS cached_tokens,"
            " SUM(llm_time_ms) AS llm_time_ms,"
            " SUM(tool_time_ms) AS tool_time_ms FROM usage_rollup"
        )[0]
        audit = db.query(
            "SELECT (SELECT COUNT(*) FROM audit_llm_call) AS llm_calls,"
            " (SELECT COUNT(*) FROM audit_tool_call) AS tool_calls,"
            " (SELECT COUNT(*) FROM audit_tool_call WHERE success = 0)"
            "   AS tool_errors,"
            " (SELECT COUNT(*) FROM audit_user_message"
            "   WHERE tool_call_id IS NULL) AS user_messages,"
            " (SELECT COUNT(*) FROM audit_user_message"
            "   WHERE tool_call_id IS NULL AND sender_kind = 'user')"
            "   AS human_messages,"
            " (SELECT SUM(prompt_tokens) FROM audit_llm_call) AS prompt_tokens,"
            " (SELECT SUM(completion_tokens) FROM audit_llm_call)"
            "   AS completion_tokens,"
            " (SELECT SUM(cached_tokens) FROM audit_llm_call) AS cached_tokens,"
            " (SELECT SUM(COALESCE(duration_ms, 0)) FROM audit_llm_call)"
            "   AS llm_time_ms,"
            " (SELECT SUM(COALESCE(duration_ms, 0)) FROM audit_tool_call)"
            "   AS tool_time_ms"
        )[0]

        for name in MEASURE_FIELDS:
            if name == "sessions":
                continue
            assert rollup[name] == audit[name], name
        # 定向答复行没被算进用户消息（两条 tool_call_id 非 NULL 的行在审计里）
        assert (
            db.query(
                "SELECT COUNT(*) AS n FROM audit_user_message"
                " WHERE tool_call_id IS NOT NULL"
            )[0]["n"]
            == 1
        )
        assert rollup["user_messages"] == audit["user_messages"]

    def test_cells_are_one_row_per_day_session_model_or_tool(self) -> None:
        """格子的键：LLM 格 ``tool_name=''``、工具格 ``provider=model=''``、消息格全空。"""
        _seed_mixed()
        assert ensure_usage_rollup() is True

        rows = get_database().query(
            "SELECT * FROM usage_rollup WHERE day = ? AND session_id = 'root-1'"
            " ORDER BY provider, model, tool_name",
            (YESTERDAY.isoformat(),),
        )
        cells = {(row["provider"], row["model"], row["tool_name"]): row for row in rows}
        assert set(cells) == {("p1", "m1", ""), ("p1", "m2", ""), ("", "", "Bash")}

        llm = cells[("p1", "m1", "")]
        assert (llm["llm_calls"], llm["prompt_tokens"], llm["completion_tokens"]) == (
            1,
            100,
            10,
        )
        assert (llm["cached_tokens"], llm["llm_time_ms"]) == (40, 500)
        assert llm["tool_calls"] == llm["user_messages"] == 0

        tool = cells[("", "", "Bash")]
        assert (tool["tool_calls"], tool["tool_errors"], tool["tool_time_ms"]) == (
            1,
            0,
            30,
        )
        assert tool["llm_calls"] == 0

        # 同一个格子的多次事实累加成一行（root-1 昨天两次 Bash 才有第二行；这里用
        # 直接再写一条同格事件验证累加）
        seed_llm_call(
            "root-1",
            local_time(YESTERDAY, 15),
            model="m1",
            provider="p1",
            prompt=5,
            completion=1,
            cached=0,
        )
        rows = get_database().query(
            "SELECT * FROM usage_rollup WHERE day = ? AND session_id = 'root-1'"
            " AND provider = 'p1' AND model = 'm1' AND tool_name = ''",
            (YESTERDAY.isoformat(),),
        )
        assert len(rows) == 1
        assert rows[0]["llm_calls"] == 2
        assert rows[0]["prompt_tokens"] == 105

    def test_gated_rows_do_not_touch_the_rollup(self) -> None:
        """定向答复（``tool_call_id``）与合成工具结果（``duration_ms=None``）不进卷。"""
        seed_llm_call("s1", local_time(TODAY, 9), prompt=10, completion=1, cached=0)
        assert ensure_usage_rollup() is True
        before = _dump()

        AuditRecorder().record_user_message(
            "s1",
            created_at=local_time(TODAY, 10),
            origin_session_id=None,
            sender="user",
            tool_call_id="ask-1",
        )
        AuditRecorder().on_event(
            ToolCallResultEvent(
                session_id="s1",
                request_id="req",
                tool_name="Bash",
                tool_args={},
                tool_call_id="tc-synth",
                tool_result="interrupted",
                tool_success=False,
                tool_media=[],
                duration_ms=None,
                created_at=local_time(TODAY, 11),
            )
        )

        assert _dump() == before
        totals = usage_report(since=UNTIL, until=UNTIL, group_by="day")["totals"]
        assert totals["user_messages"] == 0
        assert totals["human_messages"] == 0
        assert totals["tool_calls"] == 0
        assert totals["llm_calls"] == 1


# ============================================================
# 幂等与重建
# ============================================================


class TestBuild:
    def test_second_call_short_circuits(self) -> None:
        """``built=1`` 时再调只有一条 meta 读，卷一行不动。"""
        _seed_mixed()
        assert ensure_usage_rollup() is True
        before = _dump()

        assert ensure_usage_rollup() is True
        assert ensure_usage_rollup() is True
        assert _dump() == before

    def test_force_rebuild_gives_the_same_rows(self) -> None:
        """``force=True`` 先清空再回填，结果逐值相同（不翻倍）。"""
        _seed_mixed()
        assert ensure_usage_rollup() is True
        before = _dump()

        assert ensure_usage_rollup(force=True) is True

        assert _dump() == before

    def test_clearing_the_rollup_rebuilds_to_the_same_rows(self) -> None:
        """卷被清空（+ 标记重置）后重建：与清空前逐值相同。"""
        _seed_mixed()
        assert ensure_usage_rollup() is True
        before = _dump()

        db = get_database()
        assert db.execute("DELETE FROM usage_rollup")
        assert db.execute("DELETE FROM usage_rollup_meta")
        assert _built() is None

        assert ensure_usage_rollup() is True
        assert _dump() == before

    def test_a_later_write_lands_in_the_already_built_rollup(self) -> None:
        """卷建好之后的新事件仍走写侧 upsert（不再触发重建）。"""
        seed_llm_call("s1", local_time(TODAY, 9), prompt=10, completion=1, cached=0)
        assert ensure_usage_rollup() is True

        seed_llm_call("s2", local_time(TODAY, 10), prompt=20, completion=2, cached=0)

        totals = usage_report(since=UNTIL, until=UNTIL, group_by="day")["totals"]
        assert totals["llm_calls"] == 2
        assert totals["prompt_tokens"] == 30
        assert totals["sessions"] == 2


# ============================================================
# 失败路径：必须回退现算，不许静默全零
# ============================================================


class TestFallback:
    def test_blocked_write_lock_falls_back_to_live_readings(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """另一个连接攥着写锁 → 建不起来（``txn.live=False``）→ 读侧仍给出非零读数。

        并且它 == 现算源的结果（回退路径就是「数字仍然正确，只是慢」）。
        """
        _seed_mixed()
        monkeypatch.setattr("wing.metrics.usage_rollup.DIAGNOSTIC_BUSY_TIMEOUT_MS", 50)
        db = get_database()
        before = _samples()

        blocker = sqlite3.connect(db.path, isolation_level=None)
        try:
            blocker.execute("BEGIN IMMEDIATE")
            assert ensure_usage_rollup() is False
            report = usage_report(since=SINCE, until=UNTIL, group_by="day")
            assert _built() is None, "半份事务不该留下 built=1"
        finally:
            blocker.execute("COMMIT")
            blocker.close()

        assert report["totals"]["llm_calls"] > 0
        assert report["totals"]["prompt_tokens"] > 0
        # 失败可见：每一次「想建没建成」都要留计数（读侧这时会回退现算）
        assert (
            _delta(
                before,
                'wing_errors_total{component="db",kind="usage_rollup_build_failed"}',
            )
            >= 1
        )
        live = _live(
            monkeypatch, lambda: usage_report(since=SINCE, until=UNTIL, group_by="day")
        )
        assert report == live

    def test_missing_rollup_tables_fall_back_to_live_readings(self) -> None:
        """卷表还不存在（迁移没跑成）：``_built`` 当作没建，最后走回退——不是 500。"""
        _seed_mixed()
        db = get_database()
        assert db.execute("DROP TABLE usage_rollup")
        assert db.execute("DROP TABLE usage_rollup_meta")

        assert ensure_usage_rollup() is False
        report = usage_report(since=SINCE, until=UNTIL, group_by="day")

        assert report["totals"]["llm_calls"] > 0
        assert len(report["rows"]) == 7

    def test_degraded_database_builds_nothing(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """库打不开（``ready=False``）：``ensure_usage_rollup`` 返回 False，不抛。"""
        blocked = tmp_path / "wing.db"
        blocked.mkdir()
        degraded = Database(blocked)
        assert not degraded.ready

        assert ensure_usage_rollup(degraded) is False
        assert ensure_usage_rollup(degraded, force=True) is False


# ============================================================
# 写侧：审计行与卷格同事务，但事实源优先
# ============================================================


class TestWriteTransaction:
    def test_rollup_and_audit_row_land_together(self) -> None:
        """正常情况：一条事件 → 审计行 + 卷格同一个事务，两处都在。"""
        db = get_database()

        seed_llm_call("s1", local_time(TODAY, 9), prompt=10, completion=1, cached=0)

        assert len(db.query("SELECT * FROM audit_llm_call")) == 1
        assert _dump() == [
            (
                TODAY.isoformat(),
                "s1",
                "default",
                "gpt-4",
                "",
                1,
                0,
                0,
                0,
                0,
                10,
                1,
                0,
                500,
                0,
            )
        ]

    @pytest.mark.parametrize("marker_failure", [None, "rollback", "ignore"])
    def test_failed_projection_invalidates_built_rollup(
        self, marker_failure: str | None
    ) -> None:
        db = get_database()
        at = local_time(TODAY, 9)
        seed_llm_call("s1", at, prompt=10)
        assert ensure_usage_rollup()
        assert db.execute(
            "CREATE TRIGGER fail_projection BEFORE INSERT ON usage_rollup "
            "BEGIN SELECT RAISE(ABORT, 'projection unavailable'); END"
        )
        if marker_failure == "rollback":
            for op in ("UPDATE", "DELETE"):
                assert db.execute(
                    f"CREATE TRIGGER fail_{op} BEFORE {op} ON usage_rollup_meta "
                    "BEGIN SELECT RAISE(ROLLBACK, 'marker unavailable'); END"
                )
        elif marker_failure == "ignore":
            assert db.execute(
                "CREATE TRIGGER ignore_update BEFORE UPDATE ON usage_rollup_meta "
                "BEGIN SELECT RAISE(IGNORE); END"
            )

        seed_llm_call("s1", at, prompt=20)
        assert [
            r[0]
            for r in db.query("SELECT prompt_tokens FROM audit_llm_call ORDER BY id")
        ] == [10, 20]
        assert _built() == 0
        assert not ensure_usage_rollup()
        assert db.execute("DROP TRIGGER fail_projection")
        assert ensure_usage_rollup()
        assert _built() == 1
        assert [
            tuple(r)
            for r in db.query("SELECT llm_calls, prompt_tokens FROM usage_rollup")
        ] == [(2, 30)]
        rebuilt = _dump()
        assert ensure_usage_rollup(force=True)
        assert _dump() == rebuilt

    @pytest.mark.parametrize(
        "blocked",
        [{1}, {1, 2}, {2}, {2, 3}, {3}],
        ids=["batch", "batch-twice", "retry", "retry-twice", "replace"],
    )
    def test_begin_failure_preserves_fact(
        self, monkeypatch: pytest.MonkeyPatch, blocked: set[int]
    ) -> None:
        db = get_database()
        assert ensure_usage_rollup()
        assert db.execute("DROP TABLE usage_rollup")
        if blocked == {3}:
            assert db.execute(
                "CREATE TRIGGER ignore_update BEFORE UPDATE ON usage_rollup_meta "
                "BEGIN SELECT RAISE(IGNORE); END"
            )
        transaction = db.transaction
        missed = set()
        attempts = 0

        @contextmanager
        def contend():
            nonlocal attempts
            attempts += 1
            with closing(sqlite3.connect(db.path, isolation_level=None)) as blocker:
                if attempts in blocked:
                    blocker.execute("BEGIN IMMEDIATE")
                with transaction(busy_timeout_ms=0) as txn:
                    if not txn.live:
                        missed.add(attempts)
                    yield txn

        monkeypatch.setattr(db, "transaction", contend)
        seed_llm_call("s1", local_time(TODAY, 9), prompt=20)
        assert missed == blocked
        assert [r[0] for r in db.query("SELECT prompt_tokens FROM audit_llm_call")] == [
            20
        ]
        if len(blocked) == 1:
            assert _built() == 0

    @pytest.mark.parametrize("fail_projection", [False, True])
    def test_unconfirmed_commit_never_replays_fact(
        self, monkeypatch: pytest.MonkeyPatch, fail_projection: bool
    ) -> None:
        db = get_database()
        assert ensure_usage_rollup()
        if fail_projection:
            assert db.execute("DROP TABLE usage_rollup")
        transaction = db.transaction
        commits = 0

        @contextmanager
        def lose_confirmation():
            nonlocal commits
            with transaction() as txn:
                yield txn
            if txn.committed:
                commits += 1
                txn.committed = False

        monkeypatch.setattr(db, "transaction", lose_confirmation)
        seed_user_message("s1", local_time(TODAY, 9))
        assert commits == 1
        assert db.query("SELECT COUNT(*) FROM audit_user_message")[0][0] == 1
        assert _built() == (0 if fail_projection else 1)

    def test_marker_fallback_does_not_reset_extra_columns(self) -> None:
        db = get_database()
        assert ensure_usage_rollup()
        assert db.execute("DROP TABLE usage_rollup")
        assert db.execute(
            "ALTER TABLE usage_rollup_meta ADD generation INTEGER DEFAULT 0"
        )
        assert db.execute("UPDATE usage_rollup_meta SET generation = 42")
        assert db.execute(
            "CREATE TRIGGER ignore_update BEFORE UPDATE ON usage_rollup_meta "
            "BEGIN SELECT RAISE(IGNORE); END"
        )
        seed_user_message("s1", local_time(TODAY, 9))
        assert db.query("SELECT COUNT(*) FROM audit_user_message")[0][0] == 1
        assert db.query("SELECT generation FROM usage_rollup_meta")[0][0] == 42

    def test_unwritable_marker_preserves_facts_for_forced_rebuild(self) -> None:
        db = get_database()
        at = local_time(TODAY, 9)
        seed_user_message("s1", at)
        assert ensure_usage_rollup()
        assert db.execute(
            "CREATE TRIGGER fail_projection BEFORE INSERT ON usage_rollup "
            "BEGIN SELECT RAISE(ROLLBACK, 'projection unavailable'); END"
        )
        for op in ("UPDATE", "DELETE", "INSERT"):
            assert db.execute(
                f"CREATE TRIGGER fail_{op} BEFORE {op} ON usage_rollup_meta "
                "BEGIN SELECT RAISE(ROLLBACK, 'marker unavailable'); END"
            )

        seed_user_message("s1", at)
        assert db.query("SELECT COUNT(*) FROM audit_user_message")[0][0] == 2
        assert _built() == 1
        for op in ("UPDATE", "DELETE", "INSERT", "projection"):
            assert db.execute(f"DROP TRIGGER fail_{op}")
        assert ensure_usage_rollup(force=True)
        assert db.query("SELECT SUM(user_messages) FROM usage_rollup")[0][0] == 2

    def test_failed_fact_retry_rolls_back_invalidation(self) -> None:
        db = get_database()
        assert ensure_usage_rollup()
        assert db.execute(
            "CREATE TRIGGER fail_fact BEFORE INSERT ON audit_llm_call "
            "BEGIN SELECT RAISE(ROLLBACK, 'fact unavailable'); END"
        )
        seed_llm_call("s1", local_time(TODAY, 9))
        assert _built() == 1
        assert db.query("SELECT * FROM audit_llm_call") == []

    def test_unprojected_retry_leaves_built_rollup_alone(self) -> None:
        db = get_database()
        assert ensure_usage_rollup()
        attempts = iter([1, 2])
        assert db._conn is not None
        db._conn.create_function("attempt", 0, lambda: next(attempts))
        assert db.execute(
            "CREATE TRIGGER fail_once BEFORE INSERT ON audit_user_message "
            "WHEN attempt() = 1 BEGIN SELECT RAISE(ROLLBACK, 'retry'); END"
        )
        AuditRecorder(db).record_user_message(
            "s1",
            created_at=local_time(TODAY, 9),
            origin_session_id=None,
            sender="user",
            tool_call_id="ask",
        )
        assert db.query("SELECT tool_call_id FROM audit_user_message")[0][0] == "ask"
        assert _built() == 1
        assert _dump() == []

    def test_missing_projection_tables_still_allow_audit_facts(self) -> None:
        db = get_database()
        assert db.execute("DROP TABLE usage_rollup")
        assert db.execute("DROP TABLE usage_rollup_meta")
        seed_llm_call("s1", local_time(TODAY, 9), prompt=10)
        assert db.query("SELECT prompt_tokens FROM audit_llm_call")[0][0] == 10

    def test_a_broken_rollup_never_costs_the_audit_row(self) -> None:
        """卷表缺失（投影坏了）→ 审计行**照样落**（回退成只写审计行），卷格没有。

        事实源的持久性不该依赖一张可随时重建的派生投影：卷少算由下一次重建补回。
        """
        db = get_database()
        assert db.execute("DROP TABLE usage_rollup")

        seed_llm_call("s1", local_time(TODAY, 9), prompt=10, completion=1, cached=0)

        assert len(db.query("SELECT * FROM audit_llm_call")) == 1
        assert _built() is None

        # 表回来了（等价于重新迁移）：重建把这条流水补进卷，数值与审计行一致
        assert db.execute(
            "CREATE TABLE usage_rollup ("
            " day TEXT NOT NULL, session_id TEXT NOT NULL DEFAULT '',"
            " provider TEXT NOT NULL DEFAULT '', model TEXT NOT NULL DEFAULT '',"
            " tool_name TEXT NOT NULL DEFAULT '',"
            " llm_calls INTEGER NOT NULL DEFAULT 0,"
            " tool_calls INTEGER NOT NULL DEFAULT 0,"
            " tool_errors INTEGER NOT NULL DEFAULT 0,"
            " user_messages INTEGER NOT NULL DEFAULT 0,"
            " human_messages INTEGER NOT NULL DEFAULT 0,"
            " prompt_tokens INTEGER NOT NULL DEFAULT 0,"
            " completion_tokens INTEGER NOT NULL DEFAULT 0,"
            " cached_tokens INTEGER NOT NULL DEFAULT 0,"
            " llm_time_ms INTEGER NOT NULL DEFAULT 0,"
            " tool_time_ms INTEGER NOT NULL DEFAULT 0,"
            " PRIMARY KEY (day, session_id, provider, model, tool_name)"
            ") WITHOUT ROWID"
        )
        assert ensure_usage_rollup() is True
        assert _dump() == [
            (
                TODAY.isoformat(),
                "s1",
                "default",
                "gpt-4",
                "",
                1,
                0,
                0,
                0,
                0,
                10,
                1,
                0,
                500,
                0,
            )
        ]

    def test_degraded_database_drops_the_event_without_raising(
        self, tmp_path: Path
    ) -> None:
        """库降级：整笔 no-op（审计行也不写）——与今天 ``execute()`` 返 False 同口径。"""
        blocked = tmp_path / "wing.db"
        blocked.mkdir()
        degraded = Database(blocked)
        recorder = AuditRecorder(degraded)

        recorder.record_user_message(
            "s1",
            created_at=local_time(TODAY, 9),
            origin_session_id=None,
            sender="user",
        )
        recorder.on_event(
            ToolCallResultEvent(
                session_id="s1",
                request_id="req",
                tool_name="Bash",
                tool_args={},
                tool_call_id="tc",
                tool_result="ok",
                tool_success=True,
                tool_media=[],
                duration_ms=5,
                created_at=local_time(TODAY, 9),
            )
        )

        assert degraded.query("SELECT * FROM audit_user_message") == []
        assert degraded.query("SELECT * FROM audit_tool_call") == []


# ============================================================
# 调用点：读侧每实例只问一次；后台 job 的 runtime 入口
# ============================================================


class TestCallSites:
    def test_one_report_asks_the_rollup_once(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """一次 ``/api/usage`` 只触发一次「卷可用吗」——四个读方法不各问一遍。

        ``built=0`` 且建不起来时每次问都要等一次写锁（诊断档 250 ms），四次就是四倍。
        """
        _seed_mixed()
        calls: list[int] = []
        real = store_module.ensure_usage_rollup

        def _counting(*args: Any, **kwargs: Any) -> bool:
            calls.append(1)
            return real(*args, **kwargs)

        monkeypatch.setattr(store_module, "ensure_usage_rollup", _counting)

        usage_report(since=SINCE, until=UNTIL, group_by="day")
        assert len(calls) == 1

        calls.clear()
        usage_report(since="all", until=UNTIL, group_by="session", session_id="root-1")
        assert len(calls) == 1

    def test_runtime_job_entry_builds_once_and_then_short_circuits(
        self, isolated_runtime: Any
    ) -> None:
        """后台 job 的入口（``WingRuntime.ensure_usage_rollup``）：建一次，之后短路。"""
        _seed_mixed()
        assert _built() is None

        assert asyncio.run(isolated_runtime.ensure_usage_rollup()) is True
        assert _built() == 1
        before = _dump()

        # 第二次只是 `built=1` 短路（不再 DELETE + 重扫三张审计表）
        assert asyncio.run(isolated_runtime.ensure_usage_rollup()) is True
        assert _dump() == before
