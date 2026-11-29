"""``Probe`` 门面的纯逻辑自测。

覆盖：逃生舱的理由校验与禁用语义、三个内置不变量的聚合（含 session id 与不变量
名）、不变量在 driver 关掉之后按磁盘兜底、失败报告渲染（来源标注 / 转储路径 /
逃生舱理由）、``dump()`` 的产物清单（时间线全帧 / 原始帧 / HTTP 留档 / 请求留档 /
落盘拷贝 / 网关日志 / 摘要）、两条收尾路径的调用次序与选路。

整机路径（自举 env + 真网关）由 ``scenarios/`` 覆盖；这里只压门面自己的逻辑——
dump 与不变量不依赖网关活着，收尾顺序则用「假 env + 假 driver」把调用次序钉死。
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from wing_probe import Driver, ProbeEnv
from wing_probe.probe import (
    DUMP_FRAMES,
    DUMP_HTTP,
    DUMP_LOG,
    DUMP_LOG_TAIL,
    DUMP_REQUESTS,
    DUMP_SUMMARY,
    DUMP_TIMELINE,
    Probe,
    ProbeError,
    ProbeInvariantError,
    invariant_checks,
    run_invariants,
)
from wing_probe.history import HistoryView

SESSION_ID = "20260101-000000-abcdef01"


def write_history(session_dir: Path, records: list[dict]) -> None:
    session_dir.mkdir(parents=True, exist_ok=True)
    body = "".join(json.dumps(record, ensure_ascii=False) + "\n" for record in records)
    (session_dir / "history.jsonl").write_text(body, encoding="utf-8")


def build_probe(tmp_path: Path) -> Probe:
    """构造（不启动）一个 probe：env 可读路径 / provider 留档，driver 未连接。"""
    env = ProbeEnv(tmp_path / "probe-root")
    probe = Probe(env, driver=None, workspace=tmp_path / "probe-root" / "workspace")
    probe.workspace.mkdir(parents=True, exist_ok=True)
    return probe


# ── 逃生舱 ──────────────────────────────────────────────────


def test_without_invariants_requires_reason(tmp_path: Path) -> None:
    """逃生舱必须说明理由。"""
    probe = build_probe(tmp_path)
    assert probe.invariants_enabled is True

    for bad in ("", "   ", "\n"):
        with pytest.raises(ProbeError) as failure:
            probe.without_invariants(bad)
        assert "requires a non-empty reason" in str(failure.value)
    with pytest.raises(ProbeError):
        probe.without_invariants(None)  # ty: ignore[invalid-argument-type]
    assert probe.invariants_enabled is True, "非法调用不得改变状态"

    probe.without_invariants("  检查 rewind 中间态：链此刻故意不自洽  ")
    assert probe.invariants_enabled is False
    assert probe.invariants_reason == "检查 rewind 中间态：链此刻故意不自洽"


def test_allow_arguments_error_requires_reason_and_is_scoped(tmp_path: Path) -> None:
    """窄口径放开：只放开 tool 配对的 arguments_error，其余不变量照旧。"""
    probe = build_probe(tmp_path)
    for bad in ("", "   ", "\n"):
        with pytest.raises(ProbeError) as failure:
            probe.allow_arguments_error(bad)
        assert "requires a non-empty reason" in str(failure.value)
    assert probe.arguments_error_reason is None

    probe.allow_arguments_error("  非法 args 短路场景：模型有意吐坏参数  ")
    assert probe.arguments_error_reason == "非法 args 短路场景：模型有意吐坏参数"
    assert probe.invariants_enabled is True, "只放开一个口径，不整体关闭"

    session_dir = tmp_path / "scenario" / SESSION_ID
    write_history(
        session_dir,
        [
            {"uuid": "u1", "role": "user", "content": "hi"},
            {
                "uuid": "a1",
                "parent_uuid": "u1",
                "role": "assistant",
                "content_blocks": [
                    {
                        "type": "tool_use",
                        "id": "call_1",
                        "name": "Bash",
                        "input": {},
                        "input_error": "boom",
                    }
                ],
            },
            {
                "uuid": "t1",
                "parent_uuid": "a1",
                "role": "tool",
                "tool_call_id": "call_1",
                "content": "not executed",
            },
        ],
    )
    view = HistoryView(session_dir)
    strict = run_invariants([view])
    assert len(strict) == 1 and strict[0].startswith("[tool_pairing]"), strict
    assert run_invariants([view], allow_arguments_error=True) == []

    report = probe.invariant_report([])
    assert "allow_arguments_error" in report and "有意吐坏参数" in report


def test_invariant_report_carries_source_reason_and_dump(tmp_path: Path) -> None:
    """失败报告标注来源、session id、不变量名、逃生舱理由与转储路径。"""
    probe = build_probe(tmp_path)
    session_dir = probe.env.session_dir(SESSION_ID)
    write_history(
        session_dir,
        [
            {"uuid": "u1", "role": "user", "content": "hi"},
            {
                "uuid": "u2",
                "parent_uuid": "u1",
                "role": "event",
                "type": "text",
                "content": "delta",
            },
        ],
    )
    probe.without_invariants("仅演示报告渲染")
    probe._last_dump = tmp_path / "artifacts"

    problems = probe.check_invariants([HistoryView(session_dir)])
    report = probe.invariant_report(problems)

    assert problems, "构造的坏 history 必须被检出"
    assert "built-in invariants (source: wing_probe fixture teardown)" in report
    assert SESSION_ID in report
    assert "[no_transient_records]" in report
    assert "仅演示报告渲染" in report
    assert f"artifacts: {tmp_path / 'artifacts'}" in report


def test_check_invariants_without_driver_is_empty(tmp_path: Path) -> None:
    """磁盘上也没有 session 时无东西可查（teardown 之后调用也安全）。"""
    probe = build_probe(tmp_path)

    assert probe.check_invariants() == []
    assert probe.invariant_report([]).startswith(
        "--- built-in invariants (source: wing_probe fixture teardown) ---"
    )
    with pytest.raises(ProbeError):
        probe.sessions


def test_check_invariants_falls_back_to_disk_after_the_driver_is_gone(
    tmp_path: Path,
) -> None:
    """driver 不在（``shutdown()`` / ``stop()`` 之后）⇒ 按磁盘 session 兜底。

    场景体里调 ``probe.shutdown()`` 是观察停机语义的推荐写法，它先关 driver；若此时
    把「没有 driver」当成「没有 session」，四条不变量对该场景创建的会话一条都不跑、
    还不报错——那就成了免理由的逃生舱。这里用一条坏 history 证明兜底真的在查。
    """
    probe = build_probe(tmp_path)
    session_dir = probe.env.sessions_path / SESSION_ID
    write_history(
        session_dir,
        [
            {"uuid": "u1", "role": "user", "content": "hi"},
            {
                "uuid": "e1",
                "parent_uuid": "u1",
                "role": "event",
                "type": "text",
                "content": "delta",
            },
        ],
    )

    problems = probe.check_invariants()

    assert probe.driver is None
    assert problems, "无 driver 时必须按磁盘兜底，而不是静默返回空清单"
    assert problems[0].startswith("[no_transient_records]"), problems
    assert SESSION_ID in problems[0]


def test_check_invariants_disk_fallback_skips_store_namespaces(tmp_path: Path) -> None:
    """磁盘兜底只查会话目录：``.media`` / ``.archive`` 是存储保留的点命名空间。

    它们与 session 目录同级（``store/file.py``），混进来会让报告里的 session 清单多出
    假条目（``.archive`` 里还有归档会话的目录层级）。这里放一个点目录干扰项，确认
    「被检查的 session id」里没有它。
    """
    probe = build_probe(tmp_path)
    write_history(
        probe.env.sessions_path / SESSION_ID,
        [{"uuid": "u1", "role": "user", "content": "hi"}],
    )
    (probe.env.sessions_path / ".media" / "ab").mkdir(parents=True)
    (probe.env.sessions_path / ".archive" / "old-session").mkdir(parents=True)

    assert probe.check_invariants() == []
    assert probe._checked_session_ids == [SESSION_ID]


# ── 两条收尾路径（门面层的 driver 顺序） ──────────────────────


class _FakeDriver:
    def __init__(self, events: list[str]) -> None:
        self._events = events
        self.closed = False
        self.sessions: list[Any] = []
        self.timeline = None
        self.http = None
        self.frames = None

    async def close(self) -> None:
        self.closed = True
        self._events.append("driver.close")


class _FakeEnv:
    """只记「哪个停止入口被调用」的 ``ProbeEnv`` 替身（门面接线用）。"""

    def __init__(self, root: Path, events: list[str]) -> None:
        self.root = root
        self.sessions_path = root / "sessions"
        self.artifacts_path = root / "artifacts"
        self.log_path = root / "gateway.log"
        self._events = events

    async def stop(self) -> None:
        self._events.append("env.stop")

    async def shutdown(self) -> None:
        self._events.append("env.shutdown")


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("entry", "expected"),
    [("stop", "env.stop"), ("shutdown", "env.shutdown")],
)
async def test_facade_stop_and_shutdown_close_the_driver_then_pick_the_env_path(
    tmp_path: Path, entry: str, expected: str
) -> None:
    """``Probe.stop`` / ``Probe.shutdown``：**先**关 driver，**再**走对应那条 env 路径。

    两件事都是契约、且整机侧都看不出来（场景只断言网关侧可观察量）：路径选错 =
    「想观察停机语义却拿到 SIGKILL」；顺序颠倒 = 网关停掉时 WS 读任务还挂在一个已死的
    连接上（收尾噪声，且 driver 的关闭发生在 env 之后）。这里用同一张事件表把
    「哪个先」也钉住——只断言"两边都被调过"的话，把顺序写反也照样绿。
    """
    events: list[str] = []
    env = _FakeEnv(tmp_path / "probe-root", events)
    driver = _FakeDriver(events)
    probe = Probe(env, driver=driver, workspace=tmp_path / "ws")  # ty: ignore[invalid-argument-type]

    await getattr(probe, entry)()

    assert events == ["driver.close", expected], events
    assert probe.driver is None


def test_probe_invariant_error_is_assertion_error() -> None:
    """不变量失败是 ``AssertionError``（pytest 当断言失败报告，而非测试自身出错）。"""
    error = ProbeInvariantError("boom")
    assert isinstance(error, AssertionError)
    assert error.report == "boom"


# ── 不变量聚合 ──────────────────────────────────────────────


def test_run_invariants_aggregates_named_checks(tmp_path: Path) -> None:
    """内置不变量逐条运行，问题带不变量名与 session id（构造历史）。"""
    healthy = tmp_path / "healthy"
    write_history(
        healthy / SESSION_ID,
        [
            {"uuid": "u1", "role": "user", "content": "hi"},
            {
                "uuid": "u2",
                "parent_uuid": "u1",
                "role": "assistant",
                "content_blocks": [{"type": "text", "text": "ok"}],
            },
        ],
    )
    assert run_invariants([HistoryView(healthy / SESSION_ID)]) == []

    broken = tmp_path / "broken"
    write_history(
        broken / SESSION_ID,
        [
            {"uuid": "u1", "role": "user", "content": "hi"},
            # 瞬态 delta 落盘
            {
                "uuid": "u2",
                "parent_uuid": "u1",
                "role": "event",
                "type": "reasoning",
                "content": "thinking…",
            },
            # 断链：parent 不存在
            {
                "uuid": "u3",
                "parent_uuid": "missing",
                "role": "assistant",
                "content_blocks": [{"type": "text", "text": "ok"}],
            },
            # 孤儿 tool 消息
            {
                "uuid": "u4",
                "parent_uuid": "u3",
                "role": "tool",
                "tool_call_id": "call_x",
                "content": "result",
            },
        ],
    )
    problems = run_invariants([HistoryView(broken / SESSION_ID)])

    names = {problem.split("]")[0].lstrip("[") for problem in problems}
    assert names == {"chain_topology", "tool_pairing", "no_transient_records"}, problems
    assert all(SESSION_ID in problem for problem in problems)
    assert all("history.jsonl" in problem for problem in problems)


def test_record_shape_is_registered_as_builtin_check(tmp_path: Path) -> None:
    """``record_shape`` 接入内置检查：带派生扁平字段的 assistant 记录被点名报出。

    注册这一行是"落盘只存事实"的执行点——它被误删时其余不变量仍全绿，因此
    这里既断言名字在册，也断言真能报到问题上。
    """
    names = {name for name, _ in invariant_checks()}
    assert names == {
        "chain_topology",
        "tool_pairing",
        "no_transient_records",
        "record_shape",
    }, names

    session_dir = tmp_path / SESSION_ID
    write_history(
        session_dir,
        [
            {"uuid": "u1", "role": "user", "content": "hi"},
            {
                "uuid": "u2",
                "parent_uuid": "u1",
                "role": "assistant",
                "content_blocks": [{"type": "text", "text": "ok"}],
                "content": "ok",  # 派生物落盘 → 违规
            },
        ],
    )
    problems = run_invariants([HistoryView(session_dir)])
    assert any(problem.startswith("[record_shape]") for problem in problems), problems
    assert any("stores derived field(s) ['content']" in p for p in problems), problems


def test_run_invariants_checks_every_view(tmp_path: Path) -> None:
    """多 session：每个视图都跑一遍，问题各归各的 session id。"""
    views = []
    for session_id in ("sid-a", "sid-b"):
        session_dir = tmp_path / session_id / session_id
        write_history(
            session_dir,
            [
                {"uuid": f"{session_id}-1", "role": "user", "content": "hi"},
                {
                    "uuid": f"{session_id}-2",
                    "parent_uuid": f"{session_id}-1",
                    "role": "event",
                    "type": "text",
                    "content": "delta",
                },
            ],
        )
        views.append(HistoryView(session_dir))

    problems = run_invariants(views)

    assert len(problems) == 2, problems
    assert any("sid-a" in problem for problem in problems)
    assert any("sid-b" in problem for problem in problems)


# ── 连接与 API key ──────────────────────────────────────────


@pytest.mark.asyncio
async def test_start_passes_api_key_to_driver_and_env_knobs_to_env(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """``Probe.start`` 的接线缝：``api_key`` 进 driver，其余 kwargs 进 env。

    auth 场景（scenarios/test_gateway_auth.py）靠这条缝把 ``api_key`` 交给
    driver、把 ``auth=…`` 交给 ``ProbeEnv``；两者串线（例如 key 落进 env、
    auth 落进 driver）会让场景 401/启动失败，但错误信息离根因很远——这里用
    假 ``ProbeEnv.start`` / 假 ``Driver.connect`` 在进程内把两个去向钉死。
    """
    connects: list[dict] = []
    env_starts: list[dict] = []

    async def fake_env_start(root: str | Path, **kwargs: Any) -> ProbeEnv:
        env_starts.append({"root": root, **kwargs})
        env = ProbeEnv(root, **kwargs)
        env.root.mkdir(parents=True, exist_ok=True)
        return env

    async def fake_connect(env: ProbeEnv, **kwargs: Any) -> Driver | None:
        connects.append({"env": env, **kwargs})
        return None

    monkeypatch.setattr(ProbeEnv, "start", fake_env_start)
    monkeypatch.setattr(Driver, "connect", fake_connect)

    probe = await Probe.start(
        tmp_path / "probe", api_key="probe-admin-key", auth={"enabled": True}
    )

    assert env_starts == [{"root": tmp_path / "probe", "auth": {"enabled": True}}]
    assert len(connects) == 1 and connects[0]["api_key"] == "probe-admin-key"
    assert connects[0]["env"] is probe.env
    assert probe.api_key == "probe-admin-key"

    # 重启复用同一把 key（重连与首次连接是同一条路径）。
    async def fake_restart(self: ProbeEnv) -> None:
        return None

    monkeypatch.setattr(ProbeEnv, "restart_gateway", fake_restart)
    await probe.restart_gateway()
    assert [call["api_key"] for call in connects] == [
        "probe-admin-key",
        "probe-admin-key",
    ]


@pytest.mark.asyncio
async def test_connect_driver_without_key(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """缺省连接（auth 关闭）不带 key：``api_key=None`` 原样透传。"""
    connects: list[dict] = []

    async def fake_connect(env: ProbeEnv, **kwargs: Any) -> Driver | None:
        connects.append(kwargs)
        return None

    monkeypatch.setattr(Driver, "connect", fake_connect)
    probe = build_probe(tmp_path)
    await probe.connect_driver()
    assert connects == [{"api_key": None}]


# ── 现场转储 ────────────────────────────────────────────────


@pytest.mark.asyncio
async def test_dump_writes_artifacts_inventory(tmp_path: Path) -> None:
    """``dump()`` 写出时间线 / 原始帧 / HTTP / 请求 / 日志 / 摘要，返回目录。"""
    probe = build_probe(tmp_path)
    probe.env.provider.requests.record(
        {"model": "probe/x", "messages": [{"role": "user", "content": "hi"}]},
        model="probe/x",
    )
    probe.env.root.mkdir(parents=True, exist_ok=True)
    probe.env.log_path.write_text("--- gateway log line ---\n", encoding="utf-8")

    target = await probe.dump()

    assert target == probe.env.artifacts_path, "默认落到 <env.root>/artifacts"
    assert target.is_dir()
    written = {path.name for path in target.iterdir()}
    assert {
        DUMP_SUMMARY,
        DUMP_TIMELINE,
        DUMP_FRAMES,
        DUMP_HTTP,
        DUMP_REQUESTS,
        DUMP_LOG,
        DUMP_LOG_TAIL,
        "sessions",
    } <= written, sorted(written)

    summary = (target / DUMP_SUMMARY).read_text(encoding="utf-8")
    assert "--- wing-probe artifacts ---" in summary
    assert f"workspace: {probe.workspace}" in summary
    assert "probe/x×1" in summary
    requests = json.loads((target / DUMP_REQUESTS).read_text(encoding="utf-8"))
    assert requests[0]["model"] == "probe/x"
    assert requests[0]["body"]["messages"] == [{"role": "user", "content": "hi"}]
    assert "gateway log line" in (target / DUMP_LOG_TAIL).read_text(encoding="utf-8")
    assert (target / DUMP_TIMELINE).read_text(encoding="utf-8") == ""
    assert (target / DUMP_FRAMES).read_text(encoding="utf-8") == ""
    assert (target / DUMP_HTTP).read_text(encoding="utf-8") == ""


@pytest.mark.asyncio
async def test_dump_accepts_explicit_path_and_records_reason(tmp_path: Path) -> None:
    """``dump(path=...)`` 可指定目录；逃生舱理由写进摘要。"""
    probe = build_probe(tmp_path)
    probe.without_invariants("演练 rewind 半程状态")
    target = tmp_path / "custom-artifacts"

    returned = await probe.dump(target)

    assert returned == target.resolve()
    summary = (target / DUMP_SUMMARY).read_text(encoding="utf-8")
    assert "built-in invariants DISABLED" in summary
    assert "演练 rewind 半程状态" in summary
    assert probe.artifacts_path not in {path for path in target.iterdir()}, (
        "自定义目录不得写进默认 artifacts"
    )


@pytest.mark.asyncio
async def test_dump_copies_session_files(tmp_path: Path) -> None:
    """落盘拷贝：session 的 history.jsonl / metadata.json 进 ``sessions/<id>/``。"""
    probe = build_probe(tmp_path)
    session_dir = probe.env.session_dir(SESSION_ID)
    write_history(
        session_dir,
        [{"uuid": "u1", "role": "user", "content": "hi"}],
    )
    (session_dir / "metadata.json").write_text(
        json.dumps({"workspace": str(probe.workspace)}), encoding="utf-8"
    )

    target = await probe.dump()

    copied = target / "sessions" / SESSION_ID
    assert (copied / "history.jsonl").read_text(encoding="utf-8") == (
        session_dir / "history.jsonl"
    ).read_text(encoding="utf-8")
    assert json.loads((copied / "metadata.json").read_text(encoding="utf-8")) == {
        "workspace": str(probe.workspace)
    }


@pytest.mark.asyncio
async def test_dump_copies_aux_kv_files(tmp_path: Path) -> None:
    """落盘拷贝带上 aux kv（``<key>.json``）——"待生效状态"的现场不能缺。"""
    probe = build_probe(tmp_path)
    session_dir = probe.env.session_dir(SESSION_ID)
    write_history(session_dir, [{"uuid": "u1", "role": "user", "content": "hi"}])
    pending = {"compact_content": "[Compact] x", "start_uuid": "u1", "end_uuid": "u1"}
    (session_dir / "pending_compact.json").write_text(
        json.dumps(pending), encoding="utf-8"
    )

    target = await probe.dump()

    copied = target / "sessions" / SESSION_ID / "pending_compact.json"
    assert json.loads(copied.read_text(encoding="utf-8")) == pending


# ── 文件断言器解析的 workspace ─────────────────


def test_files_of_session_id_reads_metadata_workspace(tmp_path: Path) -> None:
    """只给 session id 时，workspace 从落盘 metadata 回读（不落到默认目录）。"""
    probe = build_probe(tmp_path)
    session_dir = probe.env.session_dir(SESSION_ID)
    write_history(session_dir, [{"uuid": "u1", "role": "user", "content": "hi"}])
    other = tmp_path / "elsewhere"
    other.mkdir()
    (session_dir / "metadata.json").write_text(
        json.dumps({"workspace": str(other)}), encoding="utf-8"
    )

    files = probe.files_of(SESSION_ID)

    assert files.root == other.resolve()
    (other / "out.txt").write_text("done\n", encoding="utf-8")
    files.assert_content("out.txt", equals="done\n")


def test_files_of_falls_back_to_default_workspace(tmp_path: Path) -> None:
    """metadata 缺失 / 无 workspace 时回退默认 workspace（而不是指向不存在目录）。"""
    probe = build_probe(tmp_path)

    assert probe.files_of(SESSION_ID).root == probe.workspace

    session_dir = probe.env.session_dir(SESSION_ID)
    session_dir.mkdir(parents=True)
    (session_dir / "metadata.json").write_text(json.dumps({}), encoding="utf-8")
    assert probe.files_of(SESSION_ID).root == probe.workspace
