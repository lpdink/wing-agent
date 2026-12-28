#!/usr/bin/env python3
"""perf harness 的共用工具层：side 描述符（契约 §1）、suite 输出（§3）、
阈值与判定（§8 / §5）、JSON 与子进程。

`suite_<name>.py`（测量本体）与 `ab.py`（编排）都 import 本模块，所以这里的 API 是
三个 suite 的共同依赖面——这些形状就是「契约」。全部代码里写的
「契约 §N」都指下面这张编号表（编号只是这张表的索引，不是另一份文档）：

- §1 side 描述符：两侧各自的绝对路径集合（``SIDE_FIELDS``）。
- §2 suite 的调用形态与已知套件（``ab.SUITE_NAMES``）。
- §3 suite 单轮输出 JSON，低置信也必须写进 ``meta``（``SuiteOutput``）。
- §4 指标 id 与单位 ``<suite>.<area>.<case>.<stat>_<unit>``（``UNIT_SUFFIXES``）；
  各族 id 与 quick 子集以 ``suite_<name>.py`` 的常量为准（例如 ``suite_rust.py`` 的
  ``BENCHES[*].quick_cases``）。
- §5 A/B 编排与四档判定 flat / improved / watch / regression（``verdict_for``）。
- §6 ``ab.json`` 顶层字段、``failures[]`` 与退出码（``ab.RunContext``）。
- §7 评论渲染与「逐轮原始值」折叠块（``report.py``）。
- §8 ``thresholds.json`` 的形状与匹配顺序，未知键忽略（``thresholds.json``）。

只用标准库（``write_json`` 除外：它与容量扫描共用 ``wing_probe.procsample``，
本模块把 ``libs/wing-probe`` 放进 ``sys.path`` 再取它）。
"""

from __future__ import annotations

import fnmatch
import json
import math
import os
import re
import shlex
import subprocess
import sys
import time
from collections.abc import Iterable, Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[1]
#: harness 代码永远来自 head 树；``wing_probe`` 只在 head 树的同仓目录里（venv 里的
#: editable 安装指向 head，但 suite 脚本自己也是这么挂的，这里保持一致）。
_PROBE_ROOT = REPO_ROOT / "libs" / "wing-probe"
if str(_PROBE_ROOT) not in sys.path:
    sys.path.insert(0, str(_PROBE_ROOT))


def write_json(path: Path, payload: Any) -> None:
    # 渲染报告不需要加载 Probe 及其第三方依赖。
    from wing_probe.procsample import write_json as write

    write(path, payload)


def gateway_problem(worktree: Path, binary: Path) -> str | None:
    """核对每侧实际 Go 包与 Git 版本，防止 --no-prepare 误用另一侧的二进制。"""
    if (
        not binary.is_file()
        or not os.access(binary, os.X_OK)
        or binary.resolve() != worktree / "target/go/wing-gateway"
    ):
        return f"expected an executable at {worktree}/target/go/wing-gateway (make build-go)"
    ci = str(REPO_ROOT / "scripts/ci")
    if ci not in sys.path:
        sys.path.insert(0, ci)
    from go_probe import GATEWAY_PACKAGE

    revision = subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=worktree, text=True
    ).strip()
    build = subprocess.run(
        ["go", "version", "-m", binary], cwd=worktree, capture_output=True, text=True
    )
    lines = build.stdout.splitlines()
    if (
        build.returncode
        or f"\tpath\t{GATEWAY_PACKAGE}" not in lines
        or f"\tbuild\tvcs.revision={revision}" not in lines
    ):
        return f"{binary} is not a Go gateway built at {revision} (make build-go)"
    return None


#: side 描述符（契约 §1）的必填字段。
SIDE_FIELDS: tuple[str, ...] = (
    "name",
    "worktree",
    "wing_bin",
    "gateway_bin",
    "wing_home",
)

#: metric id 的单位后缀（契约 §4）；报告按它选显示单位。`_ms_per_1k` 放在 `_ms` 前面。
UNIT_SUFFIXES: tuple[str, ...] = (
    "_ms_per_1k",
    "_ns",
    "_us",
    "_ms",
    "_ratio",
    "_pct",
)

#: 单位后缀 → 显示单位（`_ratio` 无量纲）。
_UNIT_DISPLAY: Mapping[str, str] = {
    "_ms_per_1k": "ms/1k",
    "_ns": "ns",
    "_us": "µs",
    "_ms": "ms",
    "_ratio": "",
    "_pct": "%",
}

#: 日志尾部带给错误信息的字符数上限。
LOG_TAIL_CHARS = 1200

#: ANSI CSI 转义序列（`\x1b[…` 到 0x40–0x7e 的终止字节）：cargo 的彩色 stderr 等。
ANSI_RE = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]")


def strip_ansi(text: str) -> str:
    """去掉 ANSI CSI 转义：进 PR 评论的文本必须是纯文本（CI 里 cargo 输出带色）。"""
    return ANSI_RE.sub("", text)


class CommandError(RuntimeError):
    """子进程无法执行（可执行文件缺失等）——错误信息要能直接照做。"""


# ── JSON ──────────────────────────────────────────────────────


def read_json(path: Path) -> Any:
    """读 JSON；错误信息带路径，方便在 CI 日志里定位。"""
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as exc:
        raise CommandError(f"cannot read {path}: {exc}") from exc
    try:
        return json.loads(text)
    except json.JSONDecodeError as exc:
        raise ValueError(f"{path}: invalid JSON: {exc}") from exc


# ── 数值 ──────────────────────────────────────────────────────


def median(values: Sequence[float]) -> float:
    """中位数；偶数个取中间两个的均值。空序列 → ValueError。"""
    ordered = sorted(values)
    if not ordered:
        raise ValueError("median() of an empty sequence")
    mid = len(ordered) // 2
    if len(ordered) % 2:
        return float(ordered[mid])
    return float((ordered[mid - 1] + ordered[mid]) / 2.0)


def finite(values: Iterable[Any]) -> list[float]:
    """转成 float 并丢掉非有限 / 非数值条目（NaN、Infinity、布尔、字符串）。

    坏样本不参与中位数——静默当 0 会把噪声写成结论。
    """
    out: list[float] = []
    for value in values:
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            continue
        number = float(value)
        if math.isfinite(number):
            out.append(number)
    return out


def metric_unit(metric_id: str) -> str:
    """metric id → 显示单位（未知后缀返回空串，不猜）。"""
    for suffix in UNIT_SUFFIXES:
        if metric_id.endswith(suffix):
            return _UNIT_DISPLAY[suffix]
    return ""


# ── side 描述符（契约 §1） ─────────────────────────────────────


@dataclass(frozen=True)
class Side:
    """一侧（base / head）的启动描述：同一 launch 机制，只允许代码来源不同。"""

    name: str
    worktree: Path
    wing_bin: Path
    gateway_bin: Path
    wing_home: Path

    @classmethod
    def load(cls, path: Path) -> Side:
        payload = read_json(path)
        if not isinstance(payload, Mapping):
            raise ValueError(f"{path}: side descriptor must be a JSON object")
        missing = [key for key in SIDE_FIELDS if key not in payload]
        if missing:
            raise ValueError(f"{path}: side descriptor missing {', '.join(missing)}")
        return cls(
            name=str(payload["name"]),
            worktree=Path(str(payload["worktree"])),
            wing_bin=Path(str(payload["wing_bin"])),
            gateway_bin=Path(str(payload["gateway_bin"])),
            wing_home=Path(str(payload["wing_home"])),
        )

    def to_json(self) -> dict[str, str]:
        return {key: str(getattr(self, key)) for key in SIDE_FIELDS}

    def write(self, path: Path) -> None:
        write_json(path, self.to_json())


# ── suite 输出（契约 §3） ──────────────────────────────────────


@dataclass
class SuiteOutput:
    """suite 侧的输出构造器：`suite_<name>.py` 用它落盘契约 §3 的 JSON。"""

    suite: str
    side: str
    round: int
    quick: bool = False
    started: float = field(default_factory=time.monotonic)
    metrics: dict[str, float] = field(default_factory=dict)
    samples: dict[str, list[float]] = field(default_factory=dict)
    notes: list[str] = field(default_factory=list)
    config: dict[str, Any] = field(default_factory=dict)

    def metric(self, metric_id: str, value: float, *samples: float) -> None:
        """记一条本轮的代表值（通常是样本中位数）；`samples` 可选，只作证据。"""
        self.metrics[metric_id] = float(value)
        if samples:
            self.samples.setdefault(metric_id, []).extend(float(x) for x in samples)

    def sample(self, metric_id: str, value: float) -> None:
        """只记原始样本：ab.py 会退化成"样本中位数 = 本轮代表值"。"""
        self.samples.setdefault(metric_id, []).append(float(value))

    def note(self, text: str) -> None:
        self.notes.append(str(text))

    def setting(self, key: str, value: Any) -> None:
        """进 `meta.config`：置信信息 / 配置（契约 §2 要求低置信也写进 meta）。"""
        self.config[key] = value

    def payload(self, *, ok: bool = True, error: str | None = None) -> dict[str, Any]:
        config = dict(self.config)
        config.setdefault("quick", self.quick)
        return {
            "suite": self.suite,
            "side": self.side,
            "round": self.round,
            "ok": ok,
            "error": error,
            "metrics": dict(self.metrics),
            "samples": {key: list(values) for key, values in self.samples.items()},
            "meta": {
                "duration_s": round(time.monotonic() - self.started, 3),
                "notes": list(self.notes),
                "config": config,
            },
        }

    def write(self, path: Path, *, ok: bool = True, error: str | None = None) -> None:
        write_json(path, self.payload(ok=ok, error=error))


@dataclass(frozen=True)
class SuiteResult:
    """ab 侧解析 / 校验过的 suite 输出。"""

    suite: str
    side: str
    round: int
    ok: bool
    error: str | None
    metrics: Mapping[str, float]
    samples: Mapping[str, Sequence[float]]
    meta: Mapping[str, Any]

    @classmethod
    def parse(cls, payload: Any, path: Path) -> SuiteResult:
        if not isinstance(payload, Mapping):
            raise ValueError(f"{path}: suite output must be a JSON object")
        missing = [
            key
            for key in ("suite", "side", "round", "ok", "metrics", "samples")
            if key not in payload
        ]
        if missing:
            raise ValueError(f"{path}: suite output missing {', '.join(missing)}")
        metrics = payload["metrics"]
        samples = payload["samples"]
        if not isinstance(metrics, Mapping) or not isinstance(samples, Mapping):
            raise ValueError(f"{path}: 'metrics' and 'samples' must be JSON objects")
        meta = payload.get("meta")
        return cls(
            suite=str(payload["suite"]),
            side=str(payload["side"]),
            round=int(payload["round"]),
            ok=bool(payload["ok"]),
            error=None if payload.get("error") is None else str(payload["error"]),
            metrics=metrics,
            samples=samples,
            meta=meta if isinstance(meta, Mapping) else {},
        )

    @property
    def notes(self) -> tuple[str, ...]:
        raw = self.meta.get("notes")
        if not isinstance(raw, Sequence) or isinstance(raw, (str, bytes)):
            return ()
        return tuple(str(item) for item in raw)

    def round_value(self, metric_id: str) -> float | None:
        """本轮代表值：`metrics` 优先；缺失 / 非有限则退化为样本中位数。"""
        direct = finite([self.metrics.get(metric_id)])
        if direct:
            return direct[0]
        return _median_or_none(finite(self.samples.get(metric_id, ())))


def _median_or_none(values: Sequence[float]) -> float | None:
    return median(values) if values else None


# ── 失败条目（ab 输出 JSON 的 failures[]） ─────────────────────


@dataclass(frozen=True)
class Failure:
    """一次可归因的失败：suite 非 0 退出、prepare 失败、输出不合契约等。"""

    suite: str
    side: str | None
    round: int | None
    error: str
    exit_code: int | None = None
    log: str | None = None
    log_tail: str | None = None

    def to_json(self) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "suite": self.suite,
            "side": self.side,
            "round": self.round,
            "error": self.error,
        }
        if self.exit_code is not None:
            payload["exit_code"] = self.exit_code
        if self.log is not None:
            payload["log"] = self.log
        if self.log_tail is not None:
            payload["log_tail"] = self.log_tail
        return payload


# ── 阈值与判定（契约 §8 / §5） ─────────────────────────────────

#: 轮间极差 / 中位数超过它 → 该指标的"逐轮漂移大"（判定仅供参考）。
#: ab 用它产聚合 note、report 用它给逐轮原始值折叠块加 ⚠️ —— 两边共用一个数。
ROUND_SPREAD_NOTE_PCT = 30.0


@dataclass(frozen=True)
class Thresholds:
    """噪声带 / 回归线 / 方向约定；`overrides` 键可以是 suite 名或 metric 模式。

    `higher_better` / `info_only` 都是 metric 模式列表（`fnmatch`）：前者翻转方向
    判定的语义（越大越好），后者把指标降级为"只给数值、不判档"（例：TUI 覆盖率——
    它衡量的是测量质量，下降既不是改善也不是回归）。`overrides` 按书写顺序先命中
    先胜，所以更具体的模式要写在更宽的模式前面。
    """

    noise_pct: float = 6.0
    regress_pct: float = 20.0
    overrides: Mapping[str, Mapping[str, float]] = field(default_factory=dict)
    higher_better: tuple[str, ...] = ()
    info_only: tuple[str, ...] = ()

    @classmethod
    def load(cls, path: Path) -> Thresholds:
        payload = read_json(path)
        if not isinstance(payload, Mapping):
            raise ValueError(f"{path}: thresholds must be a JSON object")
        default = payload.get("default") or {}
        if not isinstance(default, Mapping):
            raise ValueError(f"{path}: 'default' must be a JSON object")
        raw_overrides = payload.get("overrides") or {}
        if not isinstance(raw_overrides, Mapping):
            raise ValueError(f"{path}: 'overrides' must be a JSON object")
        overrides: dict[str, dict[str, float]] = {}
        for key, value in raw_overrides.items():
            if not isinstance(value, Mapping):
                raise ValueError(f"{path}: override {key!r} must be a JSON object")
            unknown = [k for k in value if k not in ("noise_pct", "regress_pct")]
            if unknown:
                raise ValueError(
                    f"{path}: override {key!r} has unknown keys {', '.join(map(str, unknown))}"
                )
            overrides[str(key)] = {
                str(k): float(v)
                for k, v in value.items()
                if k in ("noise_pct", "regress_pct")
            }
        higher_better = payload.get("higher_better") or []
        if not isinstance(higher_better, Sequence) or isinstance(
            higher_better, (str, bytes)
        ):
            raise ValueError(
                f"{path}: 'higher_better' must be a list of metric patterns"
            )
        info_only = payload.get("info_only") or []
        if not isinstance(info_only, Sequence) or isinstance(info_only, (str, bytes)):
            raise ValueError(f"{path}: 'info_only' must be a list of metric patterns")
        return cls(
            noise_pct=float(default.get("noise_pct", cls.noise_pct)),
            regress_pct=float(default.get("regress_pct", cls.regress_pct)),
            overrides=overrides,
            higher_better=tuple(str(item) for item in higher_better),
            info_only=tuple(str(item) for item in info_only),
        )

    def for_metric(self, metric: str, suite: str) -> tuple[float, float]:
        """返回该 metric 的 (noise_pct, regress_pct)；metric 模式优先于 suite 名。"""
        for key, override in self.overrides.items():
            if fnmatch.fnmatchcase(metric, key):
                return (
                    float(override.get("noise_pct", self.noise_pct)),
                    float(override.get("regress_pct", self.regress_pct)),
                )
        suite_override = self.overrides.get(suite)
        if suite_override is not None:
            return (
                float(suite_override.get("noise_pct", self.noise_pct)),
                float(suite_override.get("regress_pct", self.regress_pct)),
            )
        return (self.noise_pct, self.regress_pct)

    def is_higher_better(self, metric: str) -> bool:
        return any(
            fnmatch.fnmatchcase(metric, pattern) for pattern in self.higher_better
        )

    def is_info_only(self, metric: str) -> bool:
        """信息项：数值照常给（含 Δ%），但不判档（verdict 记 n/a + note）。"""
        return any(fnmatch.fnmatchcase(metric, pattern) for pattern in self.info_only)


def verdict_for(
    delta_pct: float, *, noise_pct: float, regress_pct: float, higher_better: bool
) -> str:
    """契约 §5 的四档判定：flat / improved / watch / regression（|Δ| = regress 算回归）。"""
    magnitude = abs(delta_pct)
    if delta_pct == 0 or magnitude < noise_pct:
        return "flat"
    better = delta_pct > 0 if higher_better else delta_pct < 0
    if better:
        return "improved"
    return "regression" if magnitude >= regress_pct else "watch"


# ── 子进程 ────────────────────────────────────────────────────


@dataclass(frozen=True)
class CommandResult:
    rc: int
    seconds: float
    log: Path | None
    tail: str


def run_command(
    cmd: Sequence[str],
    *,
    cwd: Path | None = None,
    log_path: Path | None = None,
    env: Mapping[str, str] | None = None,
    timeout: float | None = None,
    echo: bool = False,
) -> CommandResult:
    """跑一条命令，输出合并到 `log_path`（无则收进内存），返回退出码与日志尾部。"""
    display = " ".join(shlex.quote(str(part)) for part in cmd)
    if echo:
        print(f"[perf] $ {display}", flush=True)
    started = time.monotonic()
    handle = None
    captured = ""
    try:
        if log_path is not None:
            log_path.parent.mkdir(parents=True, exist_ok=True)
            handle = log_path.open("w", encoding="utf-8", errors="replace")
            handle.write(f"$ {display}\n")
            handle.flush()
        try:
            proc = subprocess.run(
                [str(part) for part in cmd],
                cwd=None if cwd is None else str(cwd),
                env=None if env is None else dict(env),
                stdout=handle if handle is not None else subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=timeout,
                check=False,
            )
            rc = proc.returncode
            captured = proc.stdout or ""
        except subprocess.TimeoutExpired:
            # subprocess.run 超时会杀掉子进程；这里只把它记成明确的非 0。
            rc = 124
            if handle is not None:
                handle.write(f"\n[perf] timeout after {timeout}s\n")
    except OSError as exc:
        raise CommandError(f"cannot execute {cmd[0]!r}: {exc}") from exc
    finally:
        if handle is not None:
            handle.close()
    tail = captured[-LOG_TAIL_CHARS:]
    if log_path is not None:
        tail = _tail(log_path)
    return CommandResult(
        rc=rc, seconds=round(time.monotonic() - started, 3), log=log_path, tail=tail
    )


def _tail(path: Path, max_chars: int = LOG_TAIL_CHARS) -> str:
    try:
        text = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return ""
    return text[-max_chars:].strip()
