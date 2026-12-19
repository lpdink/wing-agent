#!/usr/bin/env python3
"""Measure a synthetic memory corpus through an isolated real Gateway."""

from __future__ import annotations

import argparse
import asyncio
import json
import os
import platform
import sqlite3
import subprocess
import sys
from collections import Counter, defaultdict
from collections.abc import AsyncGenerator
from contextlib import asynccontextmanager, closing
from dataclasses import asdict, dataclass
from itertools import pairwise, product
from pathlib import Path
from random import Random
from tempfile import TemporaryDirectory
from time import monotonic
from typing import Any
from uuid import NAMESPACE_URL, uuid5

import httpx
import yaml
from wing.memory.analyzer import index_text
from wing.memory.service import MemoryService
from wing.memory.sqlite import SQLiteKernel
from wing.memory.types import CONTENT_LIMIT, Document, Source
from wing.schema import Message
from wing_probe import Probe, ProbeEnv, Turn
from wing_probe.env import render_config_yaml
from wing_probe.metrics_text import parse as parse_metrics
from wing_probe.procsample import percentiles, write_json
from wing_probe.sqlite import read_only_connect

MODEL = "probe/default"
TS = "2026-06-01T12:00:00"
DB = "core/memory/memory.db"
SOURCES: tuple[Source, ...] = ("explicit", "dream", "trace")
TERMS = {
    "zh": "归档还原|路径引号|缓存刷新|会话逐出|增量回填|工具配对|重复索引|快照偏移|过长分段|主链回退",
    "en": "repair catalog|pin compiler|rotate fixtures|flush spool|prune artifacts|regenerate summary|resume crawler|reset renderer|verify replicas|refresh manifests",
    "mixed": "归档 ArchiveReader|压缩 LogWriter|路径 PathResolver|回退 applyRollback|站点 TenantRouter|线程 WorkerQueue|延迟 TimingProbe|补偿 replayBatch|缺失 archive_root|转义 escapeArgument",
    "symbol": "--session-id|C++|foo.py|history.jsonl.gz|FileMessageLog|wing::store|/api/session/aside|HTTPServer2|project_aside_event|--dry-run",
    "errors": "connection refused|disk quota exceeded|unexpected end of file|invalid gzip header|fixture lock expired|checksum mismatch|archive permission denied|stderr pipe closed|cache key too long|unknown model alias",
}
DECOYS = {"--session-id": "session_id", "C++": "C", "foo.py": "foo_test.py"}
PADDING = (
    "fixture checksum verified",
    "executor loaded cache for an archive",
    "索引更新完成，保留历史记录",
    "retry due to a temporary worker delay",
    "session closed after the health task",
    "打开拼接日志后确认输出完整",
)


@dataclass(frozen=True)
class Question:
    group: str
    text: str
    relevant: tuple[str, ...]
    answer: str = ""
    outdated: str = ""


@dataclass(frozen=True)
class Settings:
    records: int = 100_000
    mixed_requests: int = 120
    frequent_requests: int = 48
    backlog: int = 640
    overlap_seconds: float = 8
    long_zh: bool = False


def document(
    identifier: str, source: Source, content: str, summary: str = ""
) -> Document:
    if source == "explicit":
        return Document(
            id=identifier, source=source, content=content, summary=summary, ts=TS
        )
    return Document(
        id=identifier,
        source=source,
        content=content,
        summary=summary if source == "dream" else None,
        ts=TS,
        session_id=f"synthetic-{source}",
        message_uuid=str(uuid5(NAMESPACE_URL, identifier)),
        model_name=MODEL,
        workspace="/synthetic/benchmark",
    )


def corpus(count: int) -> tuple[list[Document], list[Question]]:
    rows, questions = [], []
    for group, terms in TERMS.items():
        for index, term in enumerate(terms.split("|")):
            prefix = f"m_eval_{group}_{index}"
            answer = f"resolution-{group}-{index}"
            summary = f"{term} confirmed procedure {answer}"
            sources = SOURCES[index % len(SOURCES) :]
            relevant = tuple(f"{prefix}_{source}" for source in sources)
            outdated = f"{prefix}_old"
            questions.append(Question(group, term, relevant, answer, outdated))
            for identifier, source in zip(relevant, sources, strict=True):
                rows.append(
                    document(
                        identifier,
                        source,
                        f"Bash · 成功\n{summary}\nSynthetic verification finished with exit 0.",
                        summary,
                    )
                )
            decoy = DECOYS.get(term, term)
            rows.append(
                document(
                    outdated,
                    "trace",
                    f"Bash · 失败\n{decoy} obsolete procedure\nSynthetic retry failed with exit 1.",
                )
            )
    questions.extend(
        Question("unanswerable", f"{term} rosemaryforbidden", ())
        for term in TERMS["en"].split("|")
    )
    source_cycle: tuple[Source, ...] = ("trace",) * 18 + ("explicit", "dream")
    for index in range(count - len(rows)):
        key = f"fixture shard {index % 257} region {index % 31}"
        body = " ".join(
            PADDING[(index + step) % len(PADDING)] for step in range(3 + index % 19)
        )
        heading = "Assistant" if index % 2 else "Bash · 成功"
        rows.append(
            document(
                f"m_fill_{index}",
                source_cycle[index % len(source_cycle)],
                f"{heading}\n{key}\n{body}",
                f"{key} maintenance recorded",
            )
        )
    return rows, questions


async def seed(path: Path, rows: list[Document]) -> dict[str, Any]:
    start = monotonic()
    kernel = SQLiteKernel(path)
    service = MemoryService(kernel, index_history=True)
    try:
        for row in rows:
            await service.save(row)
    finally:
        await kernel.close()
    elapsed = monotonic() - start
    raw_bytes = sum(
        len(row.content.encode()) + len((row.summary or "").encode()) for row in rows
    )
    return dict(
        sources=Counter(row.source for row in rows),
        raw_bytes=raw_bytes,
        db_bytes=path.stat().st_size,
        seconds=elapsed,
        records_per_second=len(rows) / elapsed,
    )


@asynccontextmanager
async def gateway(
    env: ProbeEnv, *, trace: bool
) -> AsyncGenerator[tuple[Probe, httpx.AsyncClient]]:
    probe = Probe(env)
    try:
        await env.start_provider()
        config = yaml.safe_load(
            render_config_yaml(
                provider_base_url=env.provider.base_url, gateway_port=32523
            )
        )
        config["gateway"]["metrics"] = {"enabled": True}
        config["memory"] = {"index_history": trace}
        env.config_text = yaml.safe_dump(config)
        await env.start_gateway()
        await probe.connect_driver()
        async with httpx.AsyncClient(
            base_url=env.gateway_url, trust_env=False, timeout=15
        ) as http:
            yield probe, http
    finally:
        await probe.shutdown()


async def query(http: httpx.AsyncClient, **selector: str) -> dict[str, Any]:
    response = await http.post("/api/memory/query", json=selector)
    return response.raise_for_status().json()


async def quality(
    http: httpx.AsyncClient, questions: list[Question], rows: list[Document]
) -> dict[str, Any]:
    visible = {row.id for row in rows}
    evidence = []
    scores: defaultdict[str, float] = defaultdict(float)
    for question in questions:
        hits = (await query(http, text=question.text))["items"]
        evidence.append({"question": asdict(question), "hits": hits})
        if not question.relevant:
            scores["unanswerable"] += 1
            scores["false_positive"] += bool(hits)
            continue
        scores["answerable"] += 1
        scores["available"] += not visible.isdisjoint(question.relevant)
        scores["recall_ceiling"] += min(
            5, len(visible.intersection(question.relevant))
        ) / len(question.relevant)
        ranks = [
            rank for rank, hit in enumerate(hits, 1) if hit["id"] in question.relevant
        ]
        scores["hit"] += bool(ranks)
        scores["recall"] += len(ranks) / len(question.relevant)
        scores["mrr"] += 1 / ranks[0] if ranks else 0
        scores["answer_marker"] += any(
            question.answer in hits[rank - 1]["summary"] for rank in ranks
        )
        scores["outdated_first"] += bool(hits and hits[0]["id"] == question.outdated)
    score = {
        key: scores[key] / scores["answerable"]
        for key in (
            "hit",
            "recall",
            "recall_ceiling",
            "mrr",
            "answer_marker",
            "outdated_first",
        )
    }
    return {
        "scores": score,
        "available": scores["available"],
        "answerable": scores["answerable"],
        "false_positive": scores["false_positive"],
        "unanswerable": scores["unanswerable"],
        "questions": evidence,
    }


def han_text(count: int, seed: int) -> str:
    return "".join(map(chr, Random(seed).choices(range(0x4E00, 0xA000), k=count)))


def write_backlog(root: Path, label: str, count: int, *, long_zh: bool) -> list[str]:
    sessions = [f"memory-bench-{label}-{number}" for number in range(4)]
    for number, session in enumerate(sessions):
        path = root / session
        path.mkdir()
        (path / "metadata.json").write_text(
            json.dumps({"session_name": session}), encoding="utf-8"
        )
        parent = None
        with (path / "staged.jsonl").open("w", encoding="utf-8") as staged:
            for index in range(number, count, len(sessions)):
                identifier = str(uuid5(NAMESPACE_URL, f"{session}/{index}"))
                marker = f"--benchmark-{label}-{index}"
                if long_zh:
                    length = CONTENT_LIMIT - len("User\n") - len(marker) - 1
                    content = f"{han_text(length, index)}\n{marker}"
                else:
                    content = f"backfill progress {index} 队列追赶 {marker} finished with exit 0"
                record = Message(
                    role="user",
                    sender="user",
                    uuid=identifier,
                    parent_uuid=parent,
                    content=content,
                    ts=TS,
                )
                staged.write(
                    json.dumps(record.dump_for_history(), ensure_ascii=False) + "\n"
                )
                parent = identifier
        (path / "staged.jsonl").replace(path / "history.jsonl")
    return sessions


def progress(path: Path, sessions: list[str], initial: int) -> int:
    with closing(read_only_connect(path)) as db:
        return int(
            db.execute(
                "SELECT count(*) FROM memory_documents WHERE rowid > ? AND session_id IN (?, ?, ?, ?)",
                (initial, *sessions),
            ).fetchone()[0]
        )


async def wait_progress(
    path: Path, sessions: list[str], initial: int, target: int
) -> int:
    async with asyncio.timeout(180):
        while (
            seen := await asyncio.to_thread(progress, path, sessions, initial)
        ) < target:
            await asyncio.sleep(0.2)
        return seen


def distribution(values: list[float]) -> dict[str, Any]:
    return {
        "count": len(values),
        **percentiles(values, (("p50_ms", 50), ("p95_ms", 95), ("p99_ms", 99))),
    }


def measure_dense_analyzer() -> dict[str, Any]:
    durations, token_counts, token_bytes = [], [], []
    for seed in range(30):
        text = han_text(CONTENT_LIMIT, seed)
        started = monotonic()
        _, words = index_text(None, text)
        durations.append((monotonic() - started) * 1000)
        token_counts.append(len(words.split()))
        token_bytes.append(len(words.encode("utf-8")))
    return {
        "han_chars": CONTENT_LIMIT,
        "tokens_min": min(token_counts),
        "tokens_max": max(token_counts),
        "token_bytes_max": max(token_bytes),
        "latency": distribution(durations),
    }


async def stream(probe: Probe, origin: float) -> dict[str, Any]:
    text = "z" * 2400
    session = await probe.session(tools=[])
    done = await session.chat("Replay the control stream.")
    assert done.data["result"] == text
    frames = [
        probe.env.started_at + frame.at - origin
        for frame in session.watch.events("text")
    ]
    return {
        "frames_s": frames,
        **distribution([(last - first) * 1000 for first, last in pairwise(frames)]),
    }


async def measure(
    http: httpx.AsyncClient,
    probe: Probe,
    settings: Settings,
    questions: list[str],
    ids: list[str],
    *,
    readers: int,
    frequent: bool,
    catchup: bool,
) -> dict[str, Any]:
    path = probe.env.wing_home / DB
    label = f"{'frequent' if frequent else 'mixed'}-{readers}"
    started = monotonic()
    sessions = (
        await asyncio.to_thread(
            write_backlog,
            probe.env.sessions_path,
            label,
            settings.backlog,
            long_zh=settings.long_zh,
        )
        if catchup
        else []
    )
    # Scraping resets the event loop lag maximum.
    (await http.get("/metrics")).raise_for_status()
    before = await wait_progress(path, sessions, settings.records, 1) if catchup else 0
    if catchup and before >= settings.backlog:
        raise RuntimeError("trace catchup finished before the read window opened")
    samples: dict[str, list[dict[str, Any]]] = (
        {"frequent": []} if frequent else {"search": [], "lookup": []}
    )
    observations = []
    saw_write, ended = asyncio.Event(), asyncio.Event()
    origin = monotonic()

    async def watch_index() -> None:
        while not ended.is_set():
            indexed = await asyncio.to_thread(
                progress, path, sessions, settings.records
            )
            observations.append({"at_s": monotonic() - origin, "indexed": indexed})
            if indexed > before:
                saw_write.set()
            await asyncio.sleep(0.25)

    async def reader(offset: int) -> None:
        minimum = settings.frequent_requests if frequent else settings.mixed_requests
        iteration = 0
        while iteration < minimum or (
            catchup
            and (
                not saw_write.is_set()
                or monotonic() - origin < settings.overlap_seconds
            )
        ):
            if frequent:
                kind, selector = "frequent", {"text": "fixture"}
            else:
                index = offset + readers * (iteration // 2)
                kind = "lookup" if iteration % 2 else "search"
                selector = (
                    {"id": ids[index % len(ids)]}
                    if kind == "lookup"
                    else {"text": questions[index % len(questions)]}
                )
            start = monotonic() - origin
            items = (await query(http, **selector))["items"]
            end = monotonic() - origin
            if kind == "lookup" and [hit["id"] for hit in items] != [selector["id"]]:
                raise AssertionError((selector, items))
            samples[kind].append(
                {
                    "reader": offset,
                    "selector": selector,
                    "start_s": start,
                    "end_s": end,
                    "items": len(items),
                }
            )
            iteration += 1

    async with asyncio.timeout(60), asyncio.TaskGroup() as group:
        if catchup:
            group.create_task(watch_index())
        streaming = (
            group.create_task(stream(probe, origin))
            if catchup and not frequent
            else None
        )
        workers = [group.create_task(reader(offset)) for offset in range(readers)]
        for worker in workers:
            await worker
        elapsed = monotonic() - origin
        if streaming is not None:
            await streaming
        ended.set()
    values = parse_metrics((await http.get("/metrics")).raise_for_status().text)
    names = (
        "wing_process_resident_memory_peak_bytes",
        "wing_event_loop_lag_max_seconds",
    )
    result = {
        "workload": label,
        "catchup": catchup,
        "readers": readers,
        "seconds": elapsed,
        "requests_per_second": sum(map(len, samples.values())) / elapsed,
        "latency": {
            kind: distribution(
                [(row["end_s"] - row["start_s"]) * 1000 for row in series]
            )
            for kind, series in samples.items()
        },
        "http_samples": samples,
        "gateway_metrics": {name: values.value(name) for name in names},
    }
    if catchup:
        result["index_samples"] = observations
        result["indexed_before"] = before
        assert (
            await wait_progress(path, sessions, settings.records, settings.backlog)
            == settings.backlog
        )
        final = (await query(http, text=f"--benchmark-{label}-{settings.backlog - 1}"))[
            "items"
        ]
        assert len(final) == 1 and final[0]["session_id"] in sessions, final
        result["catchup_seconds"] = monotonic() - started
        result["catchup_records_per_second"] = (
            settings.backlog / result["catchup_seconds"]
        )
    if streaming is not None:
        result["stream"] = streaming.result()
    return result


async def run(root: Path, settings: Settings) -> dict[str, Any]:
    documents, questions = corpus(settings.records)
    dense_analyzer = measure_dense_analyzer() if settings.long_zh else None
    reports: dict[str, dict[str, Any]] = {}
    for name, layers in (("l1", 1), ("l1_l2", 2), ("all", 3)):
        rows = [row for row in documents if row.source in SOURCES[:layers]]
        env = ProbeEnv(
            root / name, gateway_bin=Path(sys.executable).parent / "wing-gateway"
        )
        storage = await seed(env.wing_home / DB, rows)
        async with gateway(env, trace=name == "all") as (probe, http):
            reports[name] = {
                "storage": storage,
                "quality": await quality(http, questions, rows),
            }
            if name == "all":
                probe.register(
                    MODEL,
                    *(Turn.of(text="z" * 2400, chunk=4, delay=0.01) for _ in range(2)),
                )
                texts = [question.text for question in questions if question.relevant]
                ids = [row.id for row in documents[:: max(1, len(documents) // 101)]]
                workloads = (
                    ((False, False, 8), (True, False, 8))
                    if settings.long_zh
                    else product((False, True), (False, True), (1, 8))
                )
                if dense_analyzer is not None:
                    reports[name]["analyzer_8192_han"] = dense_analyzer
                reports[name]["windows"] = [
                    await measure(
                        http,
                        probe,
                        settings,
                        texts,
                        ids,
                        readers=width,
                        frequent=frequent,
                        catchup=catchup,
                    )
                    for catchup, frequent, width in workloads
                ]
                assert not probe.check_invariants()
    return reports


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    profiles = parser.add_mutually_exclusive_group()
    profiles.add_argument(
        "--quick",
        action="store_true",
        help="run the same Gateway paths with a small synthetic corpus",
    )
    profiles.add_argument(
        "--long-zh",
        action="store_true",
        help="measure 8192 Han characters and eight readers during dense trace backfill",
    )
    parser.add_argument(
        "--out",
        type=Path,
        required=True,
        help="write the summary and raw samples as JSON",
    )
    args = parser.parse_args()
    if args.long_zh:
        settings = Settings(records=500, mixed_requests=12, backlog=48, long_zh=True)
    elif args.quick:
        settings = Settings(500, 12, 8, 256, 0.1)
    else:
        settings = Settings()
    repo = Path(__file__).resolve().parents[2]
    revision = subprocess.run(
        ["git", "-C", str(repo), "rev-parse", "HEAD"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()
    initial_load = os.getloadavg()
    with TemporaryDirectory(prefix="wing-memory-bench-") as directory:
        reports = asyncio.run(run(Path(directory), settings))
    write_json(
        args.out,
        {
            "revision": revision,
            "platform": platform.platform(),
            "python": platform.python_version(),
            "sqlite": sqlite3.sqlite_version,
            "initial_load": initial_load,
            "final_load": os.getloadavg(),
            "settings": asdict(settings),
            "layers": reports,
        },
    )


if __name__ == "__main__":
    main()
