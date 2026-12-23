"""wing.db 空间回收场景：一次后台回收把 freelist 上的空页还给文件系统。

被守的语义（``Database.reclaim_free_pages`` + 网关的 ``db-reclaim`` 后台 job）：

- **阈值命中就回收**：库里攒出 70 MB 空页（灌大表再 ``DROP``——``auto_vacuum=NONE``
  只把页挂回 freelist，文件一字节不还）时，进程重启后的首轮巡检把文件缩回数据大小；
- **数据不动**：审计行还在（回收不是清库），``user_version`` 也没变；
- **端点照常**：``/api/health`` 与 ``/api/usage`` 仍 200——VACUUM 持锁那一两秒不该让
  网关掉线，更不该把库弄坏。

空页只有**写**才造得出来（只读连接看不到 freelist 涨），所以这里在网关跑完一轮对话后
另开一条**读写**连接到探针自己隔离的 ``wing.db``：灌 70 MB → ``DROP TABLE`` → 关连接，
再 ``probe.restart_gateway()``（新进程启动 15 s 后跑首轮回收）→ 轮询等文件缩下去。
"""

from __future__ import annotations

import asyncio
import sqlite3
import time
from contextlib import closing
from datetime import date
from pathlib import Path

import pytest

from wing_probe import Probe, Turn, Usage, read_only_connect

RECLAIM_MODEL = "probe/db-reclaim"

#: 灌入量：远超 64 MiB 的回收阈值，又不至于把场景拖慢（``zeroblob`` 直接写零页）。
BLOAT_BYTES = 70 << 20
BLOAT_ROW_BYTES = 1 << 20

#: 回收后文件的上界：数据本身只有几十页（schema + 一条审计行）。
SHRUNK_UNDER_BYTES = 8 << 20

#: 等首轮回收的时长上界（启动后 15 s 才跑，给重启 + VACUUM 留足余量）。
RECLAIM_WITHIN_SECONDS = 60.0

#: 等回收那行 INFO 落盘的时长上界（秒）。文件缩下去**不**代表日志已经写出来了。
RECLAIM_LOG_WITHIN_SECONDS = 15.0

#: 轮询日志的间隔（秒）。
POLL_INTERVAL = 0.25


def _bloat_and_drop(db_path: Path, *, bytes_: int = BLOAT_BYTES) -> None:
    """往 wing.db 里灌一张大表再 ``DROP``：页进 freelist，文件尺寸纹丝不动。"""
    conn = sqlite3.connect(db_path, isolation_level=None)
    try:
        conn.execute("PRAGMA busy_timeout=5000")
        conn.execute("CREATE TABLE probe_bloat (x BLOB)")
        conn.execute("BEGIN")
        for _ in range(max(1, bytes_ // BLOAT_ROW_BYTES)):
            conn.execute(
                "INSERT INTO probe_bloat (x) VALUES (zeroblob(?))", (BLOAT_ROW_BYTES,)
            )
        conn.execute("COMMIT")
        conn.execute("DROP TABLE probe_bloat")
    finally:
        conn.close()


def _free_bytes(db_path: Path) -> int:
    """freelist 上的字节数（逻辑页账：与 WAL 是否已落盘无关）。"""
    with closing(read_only_connect(db_path)) as conn:
        free_pages = conn.execute("PRAGMA freelist_count").fetchone()[0]
        page_size = conn.execute("PRAGMA page_size").fetchone()[0]
    return int(free_pages) * int(page_size)


def _log_files(probe: Probe) -> list[Path]:
    """后端日志文件（``wing_*.log``；日志文件恒 DEBUG，不受 ``config.log.level`` 影响）。"""
    return sorted((probe.env.wing_home / "core" / "logs").glob("wing_*.log"))


def _logs_text(probe: Probe) -> str:
    """把全部后端日志拼成一份文本（重启留下的前一个文件也在内）。"""
    return "\n".join(
        path.read_text(encoding="utf-8", errors="replace") for path in _log_files(probe)
    )


async def _wait_log_line(probe: Probe, needle: str, *, within: float) -> str:
    """有界轮询后端日志直到出现 ``needle``。

    守门意图是「命中回收**必须**留一行 INFO」，单点采样守不住它：``_reclaim_locked``
    在 ``_truncate_wal``（文件此刻已经缩了）之后还要复检页账、构造 ``ReclaimResult``，
    才 ``log.info("wing.db reclaimed: …")``。而 ``_wait_shrunk`` 一看到文件缩了就
    立刻返回——单点读日志正好落在这几毫秒的窗口里，撞上就红。
    """
    deadline = time.monotonic() + within
    text = _logs_text(probe)
    while needle not in text:
        if time.monotonic() >= deadline:
            logs = _log_files(probe)
            detail = "后端日志文件缺失" if not logs else f"{len(logs)} 个日志文件"
            raise AssertionError(
                f"{needle!r} 在 {within:g}s 内没出现在网关日志里（{detail}）：\n"
                f"{text[-2000:] or '<日志为空>'}"
            )
        await asyncio.sleep(POLL_INTERVAL)
        text = _logs_text(probe)
    return text


async def _wait_shrunk(db_path: Path, *, within: float) -> int:
    """轮询等文件缩下来（回收是后台 job：启动后 15 s 才跑首轮）。"""
    deadline = time.monotonic() + within
    size = db_path.stat().st_size
    while size >= SHRUNK_UNDER_BYTES and time.monotonic() < deadline:
        await asyncio.sleep(0.25)
        size = db_path.stat().st_size
    return size


@pytest.mark.probe_env(models=[RECLAIM_MODEL])
@pytest.mark.timeout(180)
@pytest.mark.asyncio
async def test_restart_reclaims_the_free_pages(probe: Probe) -> None:
    """一轮对话建出审计行 → 灌 70 MB 空页 → 重启 → 首轮回收把文件缩回数据大小。"""
    probe.register(
        RECLAIM_MODEL,
        # usage 非零才会发 LLMCallMetricsEvent —— 一条 audit_llm_call 行的来源
        Turn.of(
            text="done",
            usage=Usage(prompt_tokens=120, completion_tokens=8),
            delay=0.02,
        ),
    )
    session = await probe.session(model=RECLAIM_MODEL, yolo=True)

    result = await session.chat("hi")

    assert result.data["subtype"] == "success", result.data
    await probe.driver_required.http.request("GET", "/api/usage")
    db_path = probe.env.wing_home / "core" / "wing.db"
    assert db_path.is_file(), f"wing.db 未创建：{db_path}"
    with closing(read_only_connect(db_path)) as conn:
        audit_rows = conn.execute("SELECT count(*) FROM audit_llm_call").fetchone()[0]
        version_before = conn.execute("PRAGMA user_version").fetchone()[0]
    assert audit_rows == 1, "一轮无工具的对话应当落下一条 audit_llm_call"

    # 制造 freelist：灌 70 MB 再 DROP（空页进 freelist，文件一个字节不还）
    _bloat_and_drop(db_path)
    free_bytes = _free_bytes(db_path)
    assert free_bytes >= BLOAT_BYTES, f"空页没造出来：freelist 只有 {free_bytes} B"

    await probe.restart_gateway()
    # 重启后进程刚起、首轮巡检还在 15 s 后：此刻空页已经随收尾 checkpoint 落进主库文件
    bloated = db_path.stat().st_size
    assert bloated >= BLOAT_BYTES, f"重启后文件只有 {bloated} B，空页没落盘"

    shrunk = await _wait_shrunk(db_path, within=RECLAIM_WITHIN_SECONDS)
    assert shrunk < SHRUNK_UNDER_BYTES, (
        f"重启后首轮回收没有把 wing.db 缩下来：现在是 {shrunk} B（灌完 {bloated} B）"
    )
    assert shrunk < bloated // 8

    # 空页真的还回去了 + 审计行原样还在
    with closing(read_only_connect(db_path)) as conn:
        freelist = conn.execute("PRAGMA freelist_count").fetchone()[0]
        rows = conn.execute("SELECT count(*) FROM audit_llm_call").fetchone()[0]
        version = conn.execute("PRAGMA user_version").fetchone()[0]
    assert freelist == 0, f"freelist 还剩 {freelist} 页"
    assert rows == audit_rows
    assert version == version_before  # 回收不改 schema（不碰 MIGRATIONS）

    # 命中回收时留一行 INFO（日志文件恒 DEBUG，不受 config.log.level 影响）。
    # 不能读一次就断言：文件缩下去的那一刻这行还没写（见 _wait_log_line）。
    assert _log_files(probe), "后端日志文件缺失"
    await _wait_log_line(probe, "wing.db reclaimed", within=RECLAIM_LOG_WITHIN_SECONDS)

    # 网关照常：健康检查与用量端点都 200
    health = await probe.driver_required.http.request("GET", "/api/health")
    assert health["status"] == "ok"
    await probe.driver_required.http.request(
        "GET",
        "/api/usage",
        params={"since": "all", "until": date.today().isoformat()},
    )
    for path in ("/api/health", "/api/usage"):
        call = probe.last_http_call(path=path)
        assert call is not None and call.status == 200, call
