"""ProbeEnv —— 确定性集成环境的自举与停止。

一次 ``ProbeEnv.start(root)`` 得到：

- 临时 ``WING_HOME``（``root/wing_home``，含生成的 ``core/config.yaml``，
  providers 指向假 Provider）与 ``WING_SESSIONS_PATH``（``root/sessions``）——
  绝不读写用户真实 ``~/.wing``；
- 进程内假 Provider（aiohttp，OS 分配端口，见 ``wing_probe.provider``）；
- 网关子进程 ``wing-gateway -p <port>``（stdout/stderr 落盘 ``root/gateway.log``），
  启动后轮询 ``/api/health`` 直至就绪。

停机有**两条显式路径**，默认是快的那条（判据与理由见 :meth:`ProbeEnv.stop` /
:meth:`ProbeEnv.shutdown`）：``stop()`` 直接 SIGKILL（不跑 lifespan），``shutdown()`` 走
``POST /api/shutdown`` → 等退出（≤5s）→ ``terminate`` → ``kill``。两条都幂等且不抛
（场景失败路径也要能安全收尾）。

端口策略：假 Provider 用 ``port=0`` 由 OS 分配后读回真实端口；网关端口
``bind(0)`` 预留（关闭 socket 后存在竞态）——启动即退出（典型端口冲突）时
换端口重试，最多 ``gateway_attempts`` 次。光靠"子进程退没退"不够：预留到 bind
之间端口可能被**别人的网关**占走，而 ``/api/health`` 无鉴权、照常 200——所以就绪
判定还有第二步**身份核对**（应答者读的那份配置是不是本 env 写的，见
:meth:`ProbeEnv._verify_identity`）。
"""

from __future__ import annotations

import asyncio
import hashlib
import logging
import os
import shutil
import signal
import socket
import subprocess
import sys
import time
from collections.abc import Awaitable, Callable, Mapping, Sequence
from pathlib import Path
from typing import IO, Any

import httpx
import yaml

from wing_probe.provider.script import Script
from wing_probe.provider.server import FakeProvider

_log = logging.getLogger("wing_probe.env")

DEFAULT_HOST = "127.0.0.1"
DEFAULT_HEALTH_TIMEOUT = 30.0
DEFAULT_GATEWAY_ATTEMPTS = 3
DEFAULT_SHUTDOWN_WAIT = 5.0

#: 覆盖率采集（``scripts/ci/probe_coverage.py`` 设置）：coverage 只在进程退出时落盘，
#: 而 probe 的收尾是 SIGKILL —— 不先刷盘的话每个网关收集到的数据整份丢掉。
#: 刷盘信号只发给 leader：网关的 Bash 工具子进程没有 bootstrap，默认处置（终止）
#: 恰好等于普通 kill，不会挂住收尾；bootstrap 缺席时同理退化成一次 kill。
COVERAGE_ENV = "WING_PROBE_COVERAGE"
COVERAGE_FLUSH_SIGNAL = signal.SIGUSR1
#: 等刷盘退出的上限（秒）：超时照旧 SIGKILL，收尾不为覆盖率延期。
COVERAGE_FLUSH_WAIT = 5.0
#: 健康检查的轮询间隔（秒）——纯延迟，不是节流。网关从 spawn 到监听通常
#: 200~250ms（解释器 + 导入占大头），50ms 的步长平均白等 25ms/例；10ms 只让每次
#: 启动多几次 ``connect()``（微秒级）。
HEALTH_POLL_INTERVAL = 0.01
HEALTH_REQUEST_TIMEOUT = 2.0
LOG_TAIL_LINES = 40
LOG_TAIL_CHARS = 4000

#: loopback 主机名：probe 的 HTTP 客户端只连本机网关 / 假 Provider，必须绕过
#: 环境与系统代理——`urllib.request.getproxies()` 会把 macOS 系统代理（scutil）
#: 喂给 httpx，连 `127.0.0.1` 也被送进代理（表现为 health 502，整组场景假红）。
#: 这不是"要不要走外网"的取舍：probe 的语义就是本机闭环。
LOOPBACK_HOSTS: tuple[str, ...] = ("127.0.0.1", "localhost")

#: agents[].model 占位（场景经 AgentOverride 覆盖为真实 probe 模型）。
DEFAULT_PROBE_MODEL = "probe/default"
DEFAULT_PROVIDER_NAME = "probe"
DEFAULT_PROVIDER_API_KEY = "probe-key"

#: 默认模板的 system prompt（**非空**：system 段要真的参与请求组装 / compact /
#: KV cache 前缀语义，"system + 摘要"这类断言才不是空串上的退化；内容固定，
#: 场景可直接与 ``probe.system_prompt`` 对照）。
DEFAULT_SYSTEM_PROMPT = (
    "You are wing's deterministic probe agent. Answer the user's request directly "
    "and keep the answer short."
)

#: 预置 default 模板的工具集（内置工具，无远程宿主依赖）。
DEFAULT_AGENT_TOOLS: tuple[str, ...] = (
    "Bash",
    "Read",
    "Write",
    "Edit",
    "Glob",
    "Grep",
    "AskUserQuestion",
    "TodoWrite",
)

#: 网关重试次数：语义重试场景（无效轮次）需要它 >0；保持有界、可数
#: （一次逻辑调用的剧本消费上界 = 1 + max_retries）。退避压到 1s
#: （``max_retry_delay``）保证场景快。
PROBE_MAX_RETRIES = 2

#: 模型声明的上下文窗口 / 保留区默认值（与产品默认同量级）。自动压缩场景用
#: ``@pytest.mark.probe_env(context_window_tokens=…, keep_recent_tokens=…)``
#: 压小它们（落到 ``providers[].models[]`` 的声明上），让 early trigger / apply
#: 在几轮对话内确定性触发。
DEFAULT_CONTEXT_WINDOW_TOKENS = 256_000
DEFAULT_KEEP_RECENT_TOKENS = 50_000


def orphan_scan_enabled() -> bool:
    """``WING_PROBE_ORPHAN_SCAN=1``：收尾前扫进程表，把会活下来的后代记进日志。"""
    value = os.environ.get("WING_PROBE_ORPHAN_SCAN", "").strip().lower()
    return value not in ("", "0", "false", "no")


def coverage_enabled(environ: Mapping[str, str] | None = None) -> bool:
    """``WING_PROBE_COVERAGE=1``：收尾走「先刷盘再杀」（见 :meth:`ProbeEnv._flush_coverage`）。

    与网关进程里的 coverage bootstrap 共用这个名字：采集器按它注册刷盘信号的处理
    函数，本模块按它决定收尾序。只由 ``scripts/ci/probe_coverage.py`` 设置。
    """
    source = os.environ if environ is None else environ
    value = source.get(COVERAGE_ENV, "").strip().lower()
    return value not in ("", "0", "false", "no")


def conflicting_config_knobs(**values: Any) -> list[str]:
    """``config_text`` 与「生成配置」旋钮互斥的判定（返回显式偏离默认值的旋钮名）。

    ``config_text`` 会**整份替换**生成的 ``config.yaml``——同一份启动参数里再给
    ``models=`` / ``auth=`` 之类的旋钮，它们会被静默忽略（场景作者会对着"自己明明
    声明了模型"的配置调试半天）。所以显式偏离默认值即报错，而不是静默丢弃。
    「显式传了与默认相同的值」不算冲突（无假红）：判定基准就是模块默认常量。
    """
    defaults: dict[str, Any] = {
        "model": DEFAULT_PROBE_MODEL,
        "models": None,
        "extra_providers": None,
        "images": None,
        "files": None,
        "provider_extra": None,
        "tools": DEFAULT_AGENT_TOOLS,
        "system_prompt": DEFAULT_SYSTEM_PROMPT,
        "context_window_tokens": DEFAULT_CONTEXT_WINDOW_TOKENS,
        "keep_recent_tokens": DEFAULT_KEEP_RECENT_TOKENS,
        "sessions": None,
        "hooks": (),
        "auth": None,
    }
    conflicts: list[str] = []
    for name, value in values.items():
        default = defaults[name]
        # 序列形态按元素比较（list/tuple 拼写差异不算冲突）。
        if isinstance(default, tuple) and isinstance(value, Sequence):
            differs = tuple(value) != default
        else:
            differs = value != default
        if differs:
            conflicts.append(name)
    return conflicts


class ProbeEnvError(RuntimeError):
    """环境自举失败（二进制缺失 / 进程提前退出 / 健康检查超时）。"""


class GatewayPortCollision(ProbeEnvError):
    """预留的端口上应答的是**别人的网关**（``reserve_port()`` 的窗口被抢了）。

    可重试：``start_gateway`` 见它即换端口重来。单列一个类型是因为「子进程死了」
    只是这一类的**常见**旁证而不是判据——身份核对可能在子进程还没走到端口检查时
    就否掉应答者（那时 ``poll()`` 仍是 ``None``，按"进程已退"判定会漏掉重试）。
    """


# ── 端口 ────────────────────────────────────────────────────────


def reserve_port(host: str = DEFAULT_HOST) -> int:
    """``bind(0)`` 预留一个当前空闲端口并立即释放（返回端口号）。

    释放到网关真正监听之间有竞态窗口，所以端口冲突不是错误路径：
    ``ProbeEnv.start_gateway`` 见进程提前退出即换端口重试。
    """
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind((host, 0))
        return int(sock.getsockname()[1])


def merge_no_proxy(*values: str | None) -> str:
    """把 loopback 主机并入 ``NO_PROXY`` 值（多来源取并集，保留既有条目，重复不追加）。

    调用方把 ``NO_PROXY`` / ``no_proxy`` 两个拼写都传进来——环境里两种拼写各占
    一半，只读其中一种会让另一种的既有条目丢失。网关子进程继承合并结果：子进程
    里的 httpx（provider 调用假 Provider）同样要绕开环境 / 系统代理（见
    :data:`LOOPBACK_HOSTS`）。``*`` 视为全豁免，原样保留。
    """
    entries: list[str] = []
    covered: set[str] = set()
    for value in values:
        for item in (value or "").split(","):
            entry = item.strip()
            if entry and entry not in covered:
                covered.add(entry)
                entries.append(entry)
    if "*" not in covered:
        for host in LOOPBACK_HOSTS:
            if host not in covered:
                entries.append(host)
    return ",".join(entries)


# ── 网关二进制解析 ──────────────────────────────────────────────


def repo_root() -> Path | None:
    """开发 checkout 下的仓库根；安装到 site-packages 时返回 None。"""
    for parent in Path(__file__).resolve().parents:
        if (parent / "libs" / "core" / "pyproject.toml").is_file():
            return parent
    return None


def candidate_gateway_binaries(
    *,
    executable: str | None = None,
    root: Path | None = None,
) -> list[Path]:
    """候选路径（按解析优先级）：``sys.executable`` 同目录 → 仓库 ``.venv/bin``。"""
    python = Path(executable if executable is not None else sys.executable)
    candidates = [python.parent / "wing-gateway"]
    checkout = root if root is not None else repo_root()
    if checkout is not None:
        candidates.append(checkout / ".venv" / "bin" / "wing-gateway")
    return candidates


def resolve_gateway_bin(
    *,
    env: Mapping[str, str] | None = None,
    executable: str | None = None,
    root: Path | None = None,
    which: Callable[[str], str | None] = shutil.which,
) -> Path:
    """解析 ``wing-gateway`` 可执行文件。

    顺序：``$WING_GATEWAY_BIN`` > ``sys.executable`` 同目录 > 仓库
    ``.venv/bin/wing-gateway`` > ``shutil.which("wing-gateway")``。
    全部失败抛 ``ProbeEnvError``（附解析过程与 ``uv sync`` 提示）。
    """
    environ: Mapping[str, str] = os.environ if env is None else env
    override = environ.get("WING_GATEWAY_BIN")
    tried: list[str] = []
    if override:
        path = Path(override).expanduser()
        if path.is_file():
            return path.resolve()
        raise ProbeEnvError(
            f"$WING_GATEWAY_BIN points to a missing file: {override}\n"
            "fix the variable or unset it to fall back to the search order"
        )
    for candidate in candidate_gateway_binaries(executable=executable, root=root):
        tried.append(str(candidate))
        if candidate.is_file():
            return candidate.resolve()
    found = which("wing-gateway")
    tried.append("shutil.which('wing-gateway')")
    if found:
        return Path(found).resolve()
    raise ProbeEnvError(
        "wing-gateway executable not found; searched:\n  "
        + "\n  ".join(tried)
        + "\nrun `uv sync` in the repository root (or set $WING_GATEWAY_BIN)"
    )


# ── config.yaml 生成 ────────────────────────────────────────────


def model_declaration_id(entry: str | Mapping[str, Any]) -> str:
    """模型声明的 **effective id**（``spec.id or spec.name``，与后端同一条规则）。

    str 形态（存量）= 自身；dict 形态 = ``id`` 非空取 ``id``，否则取 ``name``。
    仅用于配置生成期的「模板 model 是否已在 id 空间」判断（见
    :func:`render_config_yaml`），不是解析——运行期解析只发生在网关里。
    """
    if isinstance(entry, str):
        return entry
    name = entry.get("name")
    if not isinstance(name, str) or not name:
        raise ProbeEnvError(f"model declaration needs a non-empty name: {entry!r}")
    declared = entry.get("id")
    if isinstance(declared, str) and declared:
        return declared
    return name


def model_declaration_name(entry: str | Mapping[str, Any]) -> str:
    """模型声明的**调用名**（发给上游的值；str 形态 = 自身）。"""
    return entry if isinstance(entry, str) else str(entry.get("name") or "")


def _model_declaration(entry: str | Mapping[str, Any]) -> dict[str, Any]:
    """场景声明 → 对象形态（字符串是 probe 的场景简写，不是配置格式）。"""
    return {"name": entry} if isinstance(entry, str) else dict(entry)


def resolve_model_declarations(
    *,
    model: str,
    models: Sequence[str | Mapping[str, Any]] | None,
) -> list[dict[str, Any]]:
    """``providers[0].models`` 的最终声明（模板 model 一定落在 id 空间里）。

    组合规则（新世界：``agents[].model`` 必须 ∈ id 空间，否则网关启动即失败）：

    1. ``models is None`` → ``[model]``：模板 model 自己就是唯一声明（缺省 id = name）；
    2. 显式声明 → 转成对象形态保留；模板 ``model`` 既不在声明的 effective id 集合、
       也不在调用名集合里时，末尾**追加** ``{"name": model}``（id = name = model）。

    第 2 条的「也不在调用名集合」是一个边界：场景若已声明了同名调用名但给了别的 id，
    追加会撞 ``duplicate model name``（后端拒绝，报错比真实问题更误导），此时不追加
    ——网关会以 ``unknown model id '<model>'`` 明说模板 model 不落在 id 空间。
    """
    if models is None:
        return [{"name": model}]
    declared = [_model_declaration(entry) for entry in models]
    ids = {model_declaration_id(entry) for entry in declared}
    names = {model_declaration_name(entry) for entry in declared}
    if model not in ids and model not in names:
        declared.append({"name": model})
    return declared


def check_window_knobs(context_window_tokens: int, keep_recent_tokens: int) -> None:
    """旋钮必须是一对合法值（窗口 > 保留区）——写进模型声明前先拦。

    单侧偏离（如只压小窗口而保留区仍是默认 50000）会生成后端拒绝的声明，那会让
    网关以 setup mode 起来、场景报一个与真实原因无关的错；这里直接报错，而不是
    产出坏配置。
    """
    if context_window_tokens <= keep_recent_tokens:
        raise ProbeEnvError(
            "context_window_tokens must be greater than keep_recent_tokens: "
            f"{context_window_tokens} <= {keep_recent_tokens} — pass both knobs "
            "as a valid pair (the probe writes them into the model declarations)"
        )


def bind_model_windows(
    declarations: Sequence[str | Mapping[str, Any]],
    *,
    context_window_tokens: int,
    keep_recent_tokens: int,
) -> list[dict[str, Any]]:
    """把上下文窗口旋钮写进模型声明（对象形态）。

    模型级是窗口 / 保留区的唯一配置来源（agent 段不再有它们）：旋钮偏离产品默认值
    时，为每条**尚未自行声明**窗口的模型补上这两个键；显式声明过窗口的条目原样保留
    （场景要对不同模型给不同阈值时自己写 spec）。旋钮保持默认值时不写——生成的配置
    形态与历史一致，而产品默认本来就是同一份数字。

    旋钮对的合法性由 :func:`check_window_knobs` 先拦（单侧偏离的坏配置不会产出）。
    """
    check_window_knobs(context_window_tokens, keep_recent_tokens)
    normalized = [_model_declaration(entry) for entry in declarations]
    if (
        context_window_tokens == DEFAULT_CONTEXT_WINDOW_TOKENS
        and keep_recent_tokens == DEFAULT_KEEP_RECENT_TOKENS
    ):
        return normalized
    bound: list[dict[str, Any]] = []
    for merged in normalized:
        merged.setdefault("context_window_tokens", context_window_tokens)
        merged.setdefault("keep_recent_tokens", keep_recent_tokens)
        window = merged["context_window_tokens"]
        keep = merged["keep_recent_tokens"]
        if isinstance(window, int) and isinstance(keep, int) and window <= keep:
            raise ProbeEnvError(
                f"model declaration has an invalid window pair (context_window_tokens "
                f"{window} <= keep_recent_tokens {keep}): {merged!r} — the window "
                "knobs must not be merged into a declaration they cannot hold"
            )
        bound.append(merged)
    return bound


def _prefix_base_url(provider_url: str, name: str, protocol: str) -> str:
    """附加 provider 的 base_url：假 Provider 的 ``/<name>`` 路径前缀 + 协议后缀。

    openai 兼容的根带 ``/v1``（客户端自己拼 ``/chat/completions``）；anthropic 的
    base_url 就是根（客户端自己拼 ``/v1/messages``）——多写一个 ``/v1`` 会 404。
    """
    suffix = "" if protocol == "anthropic" else "/v1"
    return f"{provider_url}/{name}{suffix}"


def _default_provider_block(
    *, name: str, base_url: str, api_key: str
) -> dict[str, Any]:
    """provider 条目的公共部分（假 Provider 接线 + 有界重试；两种来源共用）。

    ``max_retries`` / ``max_retry_delay`` 有界且可数：语义重试场景要求
    ``max_retries > 0``，退避压到 1s 保证场景快（一次逻辑调用的剧本消费上界
    = ``1 + max_retries``）。
    """
    return {
        "name": name,
        "protocol": "openai",
        "base_url": base_url.rstrip("/"),
        "api_key": api_key,
        "timeout_first_chunk": 30.0,
        "timeout_total": 120.0,
        "max_retries": PROBE_MAX_RETRIES,
        "max_retry_delay": 1.0,
        "explicit_cache_mode": True,
        "extra_body": {},
    }


def render_config_yaml(
    *,
    provider_base_url: str,
    gateway_port: int,
    provider_name: str = DEFAULT_PROVIDER_NAME,
    provider_api_key: str = DEFAULT_PROVIDER_API_KEY,
    model: str = DEFAULT_PROBE_MODEL,
    models: Sequence[str | Mapping[str, Any]] | None = None,
    extra_providers: Sequence[Mapping[str, Any]] = (),
    images: Mapping[str, Any] | None = None,
    files: Mapping[str, Any] | None = None,
    provider_extra: Mapping[str, Any] | None = None,
    tools: Sequence[str] = DEFAULT_AGENT_TOOLS,
    system_prompt: str = DEFAULT_SYSTEM_PROMPT,
    context_window_tokens: int = DEFAULT_CONTEXT_WINDOW_TOKENS,
    keep_recent_tokens: int = DEFAULT_KEEP_RECENT_TOKENS,
    log_level: str = "INFO",
    sessions: Mapping[str, Any] | None = None,
    hooks: Sequence[str] = (),
    auth: Mapping[str, Any] | None = None,
) -> str:
    """生成 probe 网关配置（providers 指向假 Provider；agents 预置 default）。

    base_url 是 OpenAI 兼容根（``http://host:port/v1``）——provider 在其后拼
    ``/chat/completions``（远端模型发现已退役，没有 ``/models`` 这条路）。
    ``system_prompt`` 默认非空（见 :data:`DEFAULT_SYSTEM_PROMPT`），空串会让
    system 段从请求里消失。

    ``models`` 是 provider 静态模型声明列表（元素为 str 或 dict）：None = 只声明
    模板 ``model`` 自己（``[model]``），显式给出时模板 model 不在 id 空间则追加
    ——组合规则见 :func:`resolve_model_declarations`。``agents[].provider`` 不再
    生成（后端已删该字段；provider 是运行期事实，不是引用词）。

    ``context_window_tokens`` / ``keep_recent_tokens`` 是压缩双阈值的来源，落在
    **模型声明**上（``providers[].models[]``；agent 段不再有它们）——偏离
    :data:`DEFAULT_CONTEXT_WINDOW_TOKENS` / :data:`DEFAULT_KEEP_RECENT_TOKENS`
    时为每条未自行声明的模型补键，见 :func:`bind_model_windows`。

    ``extra_providers`` 是**附加 provider** 的条目（跨 provider 场景用）：每个
    条目 ``{"name", "base_url", "models"}``（``api_key`` 可选，缺省同主 provider；
    ``protocol`` 可选，缺省 ``openai``）——接线与主 provider 逐字段同形（同一份
    :func:`_default_provider_block`）。``models`` 必填非空：新世界每个 provider 至少
    声明一个模型，否则配置加载失败。``ProbeEnv`` 把它的 base_url 指到假 Provider 的
    第二条路径前缀（见 :meth:`ProbeEnv.extra_provider_specs`）；``protocol`` 换成
    ``anthropic`` 时 base_url 是**根**（客户端自己拼 ``/v1/messages``），前缀路由也
    跟着注册（切协议场景的接线，见 scenarios/test_cache_ledger_protocol_switch.py）。

    ``images`` 是顶层 ``images:`` 段的原文（None = 不写）。``files`` 同款，对应
    ``files.max_bytes``（None = 用配置默认值 64 MiB；文件上传场景靠它把上限压小）。
    ``sessions`` 是透传给配置 ``sessions:`` 段的原文（None = 用默认值；逐出场景靠它
    把 TTL 压到秒级）。

    ``provider_extra`` 是 provider 级透传旋钮：键值合进 ``providers[0]``
    （None = 不合并，缺省输出与既有形态逐字节一致）——用于覆盖协议级行为
    （如 ``image_delivery: inline``）。**谨慎**：覆盖 ``base_url`` 等接线键会
    断开假 Provider，属场景自伤。

    ``hooks`` 是透传给配置 ``hooks:`` 段的 glob 列表（默认空 = 不加载 hook）。
    相对路径按**网关进程 cwd** 解析——``ProbeEnv`` 以 ``env.root`` 为 cwd 启动
    网关，因此惯例是 ``"hooks/*.py"``：场景在跑起来后把 hook 文件写进
    ``<root>/hooks/``，经 ``POST /api/system/reload`` 加载（见
    scenarios/test_session_persistence.py）。

    ``auth`` 是 ``gateway.auth`` 段的原文（None = 保持缺省
    ``{"enabled": False}``，与既有输出逐字节一致）。非 None 时**整体替换**该段
    （场景负责给全 ``enabled`` 与 ``keys``）——配合 driver 的 ``api_key``
    （``Probe.start``）使用，见 scenarios/test_gateway_auth.py。
    """
    provider: dict[str, Any] = _default_provider_block(
        name=provider_name, base_url=provider_base_url, api_key=provider_api_key
    )
    provider["models"] = bind_model_windows(
        resolve_model_declarations(model=model, models=models),
        context_window_tokens=context_window_tokens,
        keep_recent_tokens=keep_recent_tokens,
    )
    if provider_extra is not None:
        provider.update(provider_extra)
    providers: list[dict[str, Any]] = [provider]
    for spec in extra_providers:
        extra_name = spec.get("name")
        extra_base_url = spec.get("base_url")
        extra_models = spec.get("models")
        if not isinstance(extra_name, str) or not extra_name:
            raise ProbeEnvError(f"extra provider needs a name: {dict(spec)!r}")
        if not isinstance(extra_base_url, str) or not extra_base_url:
            raise ProbeEnvError(
                f"extra provider '{extra_name}' needs a base_url: {dict(spec)!r}"
            )
        if not extra_models:
            raise ProbeEnvError(
                f"extra provider '{extra_name}' declares no models "
                "(providers[].models must be non-empty)"
            )
        block = _default_provider_block(
            name=extra_name,
            base_url=extra_base_url,
            api_key=str(spec.get("api_key") or provider_api_key),
        )
        block["models"] = list(extra_models)
        extra_protocol = spec.get("protocol")
        if isinstance(extra_protocol, str) and extra_protocol:
            block["protocol"] = extra_protocol
        providers.append(block)
    config: dict[str, Any] = {
        "providers": providers,
        "agents": [
            {
                "name": "default",
                "model": model,
                "default": True,
                "system_prompt": system_prompt,
                "tools": list(tools),
                "skills": [],
                "rules": [],
            }
        ],
        "hooks": list(hooks),
        "safe_command_patterns": [],
        "yolo": False,
        "log": {"level": log_level},
        "gateway": {
            "host": DEFAULT_HOST,
            "port": gateway_port,
            "auth": dict(auth) if auth is not None else {"enabled": False},
        },
        "commands": {"paths": []},
    }
    if images is not None:
        config["images"] = dict(images)
    if files is not None:
        config["files"] = dict(files)
    if sessions is not None:
        config["sessions"] = dict(sessions)
    header = "# generated by wing-probe ProbeEnv on every start — do not edit\n"
    return header + yaml.safe_dump(config, sort_keys=False, allow_unicode=True)


def write_config(wing_home: str | Path, text: str) -> Path:
    """把配置写到 ``<wing_home>/core/config.yaml``（建目录，返回路径）。"""
    path = Path(wing_home) / "core" / "config.yaml"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")
    return path


def config_fingerprint(path: str | Path) -> str | None:
    """配置文件字节的 sha256（文件读不出 → ``None``）。

    与 ``GET /api/settings/get`` 的 ``fingerprint`` 同口径（产品侧就是
    ``sha256(file bytes)``，坏文件也照算），所以它是应答者「读的是我这份配置」的
    身份凭据：本 env 刚把这份文件写下去，别人家的网关指纹必然不同。
    """
    try:
        return hashlib.sha256(Path(path).read_bytes()).hexdigest()
    except OSError:
        return None


# ── 日志与健康等待 ──────────────────────────────────────────────


def read_log_tail(
    path: str | Path | None,
    *,
    max_lines: int = LOG_TAIL_LINES,
    max_chars: int = LOG_TAIL_CHARS,
) -> str:
    """日志尾部（诊断用）：行数与字符数双上限，永不抛。"""
    if path is None:
        return "(no log file)"
    file_path = Path(path)
    try:
        text = file_path.read_text(encoding="utf-8", errors="replace")
    except OSError as exc:
        return f"(cannot read {file_path}: {exc})"
    body = "\n".join(text.splitlines()[-max_lines:])
    if len(body) > max_chars:
        body = "…" + body[-max_chars:]
    return body or "(log is empty)"


def log_section(path: str | Path | None, title: str = "gateway.log tail") -> str:
    """报告用的日志分节（含路径，便于失败后翻查）。"""
    return f"--- {title} ({path}) ---\n{read_log_tail(path)}"


async def wait_for_health(
    url: str,
    *,
    timeout: float = DEFAULT_HEALTH_TIMEOUT,
    interval: float = HEALTH_POLL_INTERVAL,
    process: subprocess.Popen[bytes] | None = None,
    log_path: str | Path | None = None,
    label: str = "gateway",
    identity: Callable[[], Awaitable[None]] | None = None,
) -> None:
    """轮询 ``url`` 直至 200（并跑过 ``identity``）；进程提前退出或超时抛 ``ProbeEnvError``。

    失败报告必须能独立定位：解析出的 url、超时值、进程退出码与日志尾部。

    **200 不等于"我们的网关就绪"**：同一端口上可能听着别人的网关（见
    :class:`GatewayPortCollision`），它的 200 一样干净。所以拿到 200 之后还有两道：
    先看一眼子进程（此刻已退出 ⇒ 应答者不是我们），再跑 ``identity``——「应答者读的
    配置是不是我这份」的唯一凭据（:meth:`ProbeEnv._verify_identity`）。
    """
    deadline = time.monotonic() + timeout
    timeout_ctx = httpx.Timeout(HEALTH_REQUEST_TIMEOUT)
    # trust_env=False：只连 loopback，绕开环境 / 系统代理（见 LOOPBACK_HOSTS）。
    async with httpx.AsyncClient(timeout=timeout_ctx, trust_env=False) as client:
        while True:
            if process is not None and process.poll() is not None:
                raise ProbeEnvError(
                    f"{label} exited with code {process.returncode} before "
                    f"becoming healthy ({url})\n{log_section(log_path)}"
                )
            try:
                response = await client.get(url)
            except httpx.HTTPError:
                response = None  # 尚未监听 / 连接被拒
            if response is not None and response.status_code == 200:
                if process is not None and process.poll() is not None:
                    raise ProbeEnvError(
                        f"{label} exited with code {process.returncode} while "
                        f"answering {url} — the 200 came from another process "
                        f"listening on the same port\n{log_section(log_path)}"
                    )
                if identity is not None:
                    await identity()
                return
            if time.monotonic() >= deadline:
                detail = (
                    f"last status: {response.status_code}"
                    if response is not None
                    else "no response"
                )
                raise ProbeEnvError(
                    f"health check timed out after {timeout:.1f}s: {url} ({detail})\n"
                    f"{log_section(log_path)}"
                )
            await asyncio.sleep(interval)


# ── ProbeEnv ────────────────────────────────────────────────────


class ProbeEnv:
    """一个自举好的 probe 环境（临时 WING_HOME + 假 Provider + 网关子进程）。

    用法（fixture 或脚本）：

        env = await ProbeEnv.start(tmp_path)
        env.register("probe/smoke", Script(Turn.of(text="hi")))
        ...
        await env.stop()
    """

    def __init__(
        self,
        root: str | Path,
        *,
        gateway_bin: str | Path | None = None,
        health_timeout: float = DEFAULT_HEALTH_TIMEOUT,
        gateway_attempts: int = DEFAULT_GATEWAY_ATTEMPTS,
        model: str = DEFAULT_PROBE_MODEL,
        models: Sequence[str | Mapping[str, Any]] | None = None,
        extra_providers: Sequence[Mapping[str, Any]] | None = None,
        images: Mapping[str, Any] | None = None,
        files: Mapping[str, Any] | None = None,
        provider_extra: Mapping[str, Any] | None = None,
        tools: Sequence[str] = DEFAULT_AGENT_TOOLS,
        system_prompt: str = DEFAULT_SYSTEM_PROMPT,
        context_window_tokens: int = DEFAULT_CONTEXT_WINDOW_TOKENS,
        keep_recent_tokens: int = DEFAULT_KEEP_RECENT_TOKENS,
        env_overrides: Mapping[str, str] | None = None,
        sessions: Mapping[str, Any] | None = None,
        hooks: Sequence[str] = (),
        auth: Mapping[str, Any] | None = None,
        config_text: str | None = None,
        pre_start_dirs: Sequence[str] = (),
    ) -> None:
        if config_text is not None:
            conflicts = conflicting_config_knobs(
                model=model,
                models=models,
                extra_providers=extra_providers,
                images=images,
                files=files,
                provider_extra=provider_extra,
                tools=tools,
                system_prompt=system_prompt,
                context_window_tokens=context_window_tokens,
                keep_recent_tokens=keep_recent_tokens,
                sessions=sessions,
                hooks=hooks,
                auth=auth,
            )
            if conflicts:
                raise ProbeEnvError(
                    f"config_text replaces the generated config.yaml, so these "
                    f"generation knobs would be silently ignored: {', '.join(conflicts)}"
                )
        check_window_knobs(context_window_tokens, keep_recent_tokens)
        self.root = Path(root).expanduser().resolve()
        self.user_home = self.root / "home"
        self.wing_home = self.root / "wing_home"
        self.sessions_path = self.root / "sessions"
        self.artifacts_path = self.root / "artifacts"
        self.log_path = self.root / "gateway.log"
        self.config_path = self.wing_home / "core" / "config.yaml"
        self.model = model
        self.models = tuple(models) if models is not None else None
        """provider 静态模型声明（元素 str 或 dict；None = 只声明模板 model）。"""
        self.extra_providers = (
            tuple(dict(entry) for entry in extra_providers)
            if extra_providers is not None
            else None
        )
        """附加 provider 旋钮（跨 provider 场景；``{"name", "models"}``，``api_key`` 可选、
        缺省同主 provider）。

        base_url 由 :meth:`extra_provider_specs` 指到假 Provider 的第二条路径
        前缀（``/<name>/v1``）——同进程、同剧本表，请求归属靠留档的 path 判定。
        """
        self.images = dict(images) if images is not None else None
        """顶层 images: 段原文（None = 不写该段，用配置缺省值）。"""
        self.files = dict(files) if files is not None else None
        """顶层 files: 段原文（None = 不写该段，用配置缺省值 64 MiB）。"""
        self.provider_extra = (
            dict(provider_extra) if provider_extra is not None else None
        )
        """provider 级透传键（合进 providers[0]；None = 不合并）。"""
        self.tools = tuple(tools)
        self.system_prompt = system_prompt
        """默认模板的 system prompt（非空；场景可与请求里的 system 段对照）。"""
        self.context_window_tokens = context_window_tokens
        """模型声明的上下文窗口（压缩 apply 阈值；压小即得确定性自动压缩）。"""
        self.keep_recent_tokens = keep_recent_tokens
        """模型声明的保留区预算（``compact_window = window - keep_recent``）。"""

        self.auth = dict(auth) if auth is not None else None
        """``gateway.auth`` 段原文（None = 缺省关闭；见 ``render_config_yaml``）。"""

        self.config_text = config_text
        """场景自带的 ``core/config.yaml`` **原文**（None = 按参数生成，既有行为）。

        非 None 时 :meth:`_render_config` 逐字返回它（连故意的 YAML 语法错都能表达）
        ——setup mode 场景用它注入"坏到不能启动"的配置。代价：假 Provider 的接线
        不再自动生成，场景要用 ``env.provider.base_url`` 自己拼 ``base_url``；
        与「配置生成」旋钮互斥（偏离默认值即 ``ProbeEnvError``，见
        :func:`conflicting_config_knobs`）。启动仍带 ``-p <OS 分配端口>``（``cli.py``
        的显式参数优先于配置），所以探针总能连上降级启动的网关。
        """

        self._pre_start_dirs = tuple(pre_start_dirs)
        """网关**启动前**要占住的目录（相对 ``WING_HOME``）。

        产品在启动期就打开的东西（``core/wing.db``）没法在场景体里再改写形态：
        「库打不开」这类降级现场必须在本进程 spawn 之前就摆好。传相对路径，例如
        ``pre_start_dirs=["core/wing.db"]`` = 那个位置先建一个目录（sqlite3 打不开）。
        """

        self.provider = FakeProvider(
            host=DEFAULT_HOST, path_prefixes=self._extra_provider_names()
        )
        """进程内假 Provider（注册剧本 / 读请求留档）。"""

        self._gateway_bin_override = (
            Path(gateway_bin).expanduser() if gateway_bin is not None else None
        )
        self._health_timeout = health_timeout
        self._gateway_attempts = gateway_attempts
        self._env_overrides = dict(env_overrides or {})
        self._sessions_config = dict(sessions) if sessions is not None else None
        self._hooks_config = tuple(hooks)
        self._process: subprocess.Popen[bytes] | None = None
        self._log_handle: IO[bytes] | None = None
        self._port: int | None = None
        self._gateway_bin: Path | None = None
        self._stopped = False
        self.started_at = time.monotonic()
        """相对单调时钟基准。"""

    # ── 启动 ────────────────────────────────────────────────

    @classmethod
    async def start(
        cls,
        root: str | Path,
        **kwargs: Any,
    ) -> ProbeEnv:
        """自举整套环境；中途失败时已起的部分会被收尾再抛错。"""
        env = cls(root, **kwargs)
        try:
            await env.start_provider()
            await env.start_gateway()
        except BaseException:
            await env.stop()
            raise
        return env

    async def start_provider(self) -> FakeProvider:
        """起假 Provider（OS 分配端口，读回真实端口）。"""
        if not self.provider.started:
            await self.provider.start()
        return self.provider

    async def start_gateway(self) -> None:
        """写配置 → 起网关子进程 → 等健康 → 核对身份（端口被抢则换端口重试）。"""
        if self._process is not None and self._process.poll() is None:
            return
        self._prepare_dirs()
        binary = self._resolve_binary()
        last_error: ProbeEnvError | None = None
        for attempt in range(1, self._gateway_attempts + 1):
            port = reserve_port(DEFAULT_HOST)
            write_config(self.wing_home, self._render_config(port))
            self._port = port
            self._spawn(binary, port, attempt=attempt)
            try:
                await wait_for_health(
                    f"{self.gateway_url}/api/health",
                    timeout=self._health_timeout,
                    process=self._process,
                    log_path=self.log_path,
                    label=(
                        f"wing-gateway [{' '.join(self.command())}] "
                        f"(attempt {attempt}/{self._gateway_attempts})"
                    ),
                    identity=self._verify_identity,
                )
            except ProbeEnvError as exc:
                last_error = exc
                exited = self._process is not None and self._process.poll() is not None
                await self._terminate_process()
                # 身份不符是**可重试**的：抢了端口的邻居可能在我们核对完才让子进程
                # 死在端口检查上，那时 poll() 仍是 None。
                if (exited or isinstance(exc, GatewayPortCollision)) and (
                    attempt < self._gateway_attempts
                ):
                    _log.warning("gateway start failed (attempt %d): %s", attempt, exc)
                    continue  # 大概率端口冲突：换端口重试
                # 保留失败分类（GatewayPortCollision 的可重试语义不该被包装掉）。
                error = (
                    GatewayPortCollision
                    if isinstance(exc, GatewayPortCollision)
                    else ProbeEnvError
                )
                raise error(f"{exc}\n{self.startup_report(binary)}") from exc
            self._log_marker(f"--- probe: gateway healthy on port {port} ---")
            return
        raise last_error if last_error is not None else ProbeEnvError("gateway failed")

    async def _verify_identity(self) -> None:
        """就绪判定第二步：确认 ``/api/health`` 的应答者**就是我们起的那个进程**。

        ``reserve_port()`` 是 ``bind(0)`` 后立刻释放，从预留到子进程真正 bind 之间有
        个窗口（子进程要跑完解释器启动 + ``import wing``，过载的 CI 上以秒计）。窗口
        里另一个 probe env 可能拿到同一个端口，于是那个端口上听的是**别人的网关**：
        ``/api/health`` 无鉴权、照常 200，我们的子进程反而在 ``GatewayServer.start()``
        的端口占用检查上 ``sys.exit(1)`` 退了。只按"进程退没退"判断会漏掉这种半途
        时刻，而漏掉的代价不是红而是**假绿**——整套场景对着别人的 ``WING_HOME`` 跑
        断言（还会顺手改掉邻居的 config.yaml）。

        凭据取自 ``GET /api/settings/get`` 的两个 env 唯一事实：``fingerprint``（应答者
        读的那份文件的 sha256，本 env 刚写下它）与 ``config_path``（应答者的 WING_HOME
        下的绝对路径）。**两个都要对**——只看指纹不够：``config_text`` 逐字落盘、端口
        由 ``-p`` 覆盖，两个 env 用同一份原文时字节相同、指纹也相同。坏配置（setup
        mode）两条都照常给出，所以对 ``config_text`` 场景同样成立。

        Raises:
            GatewayPortCollision: 应答者是别人（路径 / 指纹不符，或带着 key 仍被拒）。
            ProbeEnvError: 应答者是我们、但核对期间子进程退出或不再应答。
        """
        port = self._port
        expected_path = self.gateway_config_path()
        expected = config_fingerprint(expected_path)
        if port is None or expected is None:
            return  # 没有凭据可用（子进程读的那份文件不存在）——退回只看进程死活
        key = self._admin_key
        # auth 打开时 settings/get 受鉴权保护：带场景自己写下的 admin key（auth 关着
        # 时这个头被忽略）。只有 tool_runtime key 时不带——那把读不了 Setting API。
        headers = {"Authorization": f"Bearer {key}"} if key else None
        url = f"{self.gateway_url}/api/settings/get"
        try:
            async with httpx.AsyncClient(
                timeout=HEALTH_REQUEST_TIMEOUT, trust_env=False
            ) as client:
                response = await client.get(url, headers=headers)
        except httpx.HTTPError as exc:
            if self._process is not None and self._process.poll() is not None:
                # 端口无应答 + 子进程已退：那个 200 不是它给的。
                raise GatewayPortCollision(
                    f"{url} stopped answering while our gateway exited with code "
                    f"{self._process.returncode} — the 200 came from another "
                    f"process\n{log_section(self.log_path)}"
                ) from exc
            raise ProbeEnvError(
                f"identity check could not reach {url} ({exc})\n"
                f"{log_section(self.log_path)}"
            ) from exc
        if response.status_code in (401, 403):
            if headers is None:
                return  # 我们自己没带 key：核对不了，不据此判"端口被抢"
            raise GatewayPortCollision(
                f"identity check failed: {url} rejected our admin key "
                f"({response.status_code}) — the listener on port {port} is not ours"
            )
        if response.status_code != 200:
            raise GatewayPortCollision(
                f"identity check failed: {url} answered {response.status_code} "
                f"(the listener on port {port} is not our gateway)"
            )
        try:
            payload = response.json()
            actual = payload["fingerprint"]
            actual_path = payload["config_path"]
        except (ValueError, KeyError, TypeError) as exc:
            raise GatewayPortCollision(
                f"identity check failed: {url} did not return the Setting API "
                f"(the listener on port {port} is not our gateway)"
            ) from exc
        if actual_path != str(expected_path):
            raise GatewayPortCollision(
                f"port {port} was taken over: the gateway answering there reads "
                f"{actual_path}, not our {expected_path}"
            )
        if actual != expected:
            raise GatewayPortCollision(
                f"port {port} was taken over: the gateway answering there reads a "
                f"different config.yaml (fingerprint {str(actual)[:12]} != ours "
                f"{expected[:12]})"
            )
        if self._process is not None and self._process.poll() is not None:
            raise ProbeEnvError(
                f"wing-gateway exited with code {self._process.returncode} right "
                f"after passing the identity check on port {port}\n"
                f"{log_section(self.log_path)}"
            )

    async def kill_gateway(self) -> None:
        """**硬杀**网关子进程（SIGKILL，不给收尾机会），env 本身继续可用。

        与 :meth:`shutdown` 的区别就是「有没有优雅停机」：这里进程拿不到
        ``/api/shutdown``，lifespan 的收尾一行都跑不了——**停机窗口里该发生的触发
        因此一定没发生**。跨重启的补偿类语义（唤醒的错过补发）只有它能确定性造出来：
        否则触发时机与停机的先后只能靠 sleep 抢时间窗，不可靠。

        杀完 ``_process`` 置空，``restart_gateway()`` 会跳过停机直接在同一套隔离目录上
        重新起进程。
        """
        await self._kill_process()

    async def restart_gateway(self) -> None:
        """重启网关子进程（同一套隔离目录，新端口，假 Provider 不重启）。

        ``stop()`` 是**单向闸门**（实例报废、不支持同实例再起）；而"进程跑起来
        → 杀掉 → 在同一 ``WING_HOME`` / ``WING_SESSIONS_PATH`` 上重新跑"是另一
        回事：重启的是**被测进程**，隔离目录与假 Provider（剧本 + 请求留档）都
        要连续——这正是"跨进程重启"语义的观测前提。

        做的事：``POST /api/shutdown`` → 等退出（即 ``shutdown()`` 用的那条优雅收尾，
        跨重启的持久化语义因此照旧）→ ``start_gateway()``（换端口 + 健康检查）。
        失败即抛，不带半死进程返回。

        Raises:
            ProbeEnvError: env 已 stop（单向闸门之外）或新进程起不来。
        """
        if self._stopped:
            raise ProbeEnvError(
                "env is stopped (stop() is a one-way gate); create a new "
                "ProbeEnv instead of restarting a dead one"
            )
        await self._graceful_stop_process()
        self._log_marker("--- probe: gateway restart ---")
        await self.start_gateway()

    def _extra_provider_names(self) -> tuple[str, ...]:
        """附加 provider 的 name 列表（假 Provider 注册路径前缀用；构造期就绪）。"""
        names: list[str] = []
        for entry in self.extra_providers or ():
            name = entry.get("name")
            if not isinstance(name, str) or not name:
                raise ProbeEnvError(f"extra provider needs a name: {entry!r}")
            names.append(name)
        return tuple(names)

    def extra_provider_specs(self) -> list[dict[str, Any]]:
        """附加 provider 的完整条目（``render_config_yaml`` 消费的形态）。

        base_url = ``<假 Provider 地址>/<name>/v1``——假 Provider 按构造参数
        ``path_prefixes`` 为每个 name 注册同一条 chat completions 路由，于是
        「这次调用打到哪个 provider」由请求留档的 ``path`` 判定。
        ``protocol: anthropic`` 的条目除外：base_url 是**根**（``<地址>/<name>``，
        客户端自己拼 ``/v1/messages``），见 :func:`_prefix_base_url`。

        ``api_key`` 可选（条目里给了就透传，缺省同主 provider）——这是
        ``render_config_yaml`` 的既有契约（同一份 ``_default_provider_block``），
        「两个 provider、两把不同的 key」的场景（密文错配回归，A1）靠它成立。
        """
        specs: list[dict[str, Any]] = []
        for entry in self.extra_providers or ():
            name = entry.get("name")
            if not isinstance(name, str) or not name:
                raise ProbeEnvError(f"extra provider needs a name: {entry!r}")
            models = entry.get("models")
            if not models:
                raise ProbeEnvError(
                    f"extra provider {name!r} declares no models "
                    "(providers[].models must be non-empty)"
                )
            protocol = entry.get("protocol")
            resolved = protocol if isinstance(protocol, str) and protocol else "openai"
            spec: dict[str, Any] = {
                "name": name,
                "base_url": _prefix_base_url(self.provider.url, name, resolved),
                "models": list(models),
            }
            if resolved != "openai":
                # 缺省协议不写死：既有场景的 spec 逐字段形状（单测钉住）不因本次扩展开变。
                spec["protocol"] = resolved
            api_key = entry.get("api_key")
            if isinstance(api_key, str) and api_key:
                spec["api_key"] = api_key
            specs.append(spec)
        return specs

    def _render_config(self, port: int) -> str:
        """按当前参数生成配置文本（启动重试换端口时重新生成）。

        ``config_text`` 非 None ⇒ 逐字返回场景自带的文件（不再生成；两者的关系
        见 :attr:`config_text` 与 :func:`conflicting_config_knobs`）。
        """
        if self.config_text is not None:
            return self.config_text
        protocol = (self.provider_extra or {}).get("protocol")
        provider_url = (
            self.provider.url if protocol == "anthropic" else self.provider.base_url
        )
        return render_config_yaml(
            provider_base_url=provider_url,
            gateway_port=port,
            model=self.model,
            models=self.models,
            extra_providers=self.extra_provider_specs(),
            images=self.images,
            files=self.files,
            provider_extra=self.provider_extra,
            tools=self.tools,
            system_prompt=self.system_prompt,
            context_window_tokens=self.context_window_tokens,
            keep_recent_tokens=self.keep_recent_tokens,
            sessions=self._sessions_config,
            hooks=self._hooks_config,
            auth=self.auth,
        )

    def startup_report(self, binary: Path | None = None) -> str:
        """启动上下文（解析结果 / 命令 / 隔离目录 / 假 Provider），失败报告用。"""
        resolved = binary or self._gateway_bin
        lines = [
            "--- probe startup context ---",
            f"  binary: {resolved}",
            f"  command: {' '.join(self.command())}",
            f"  WING_HOME: {self.wing_home}",
            f"  WING_SESSIONS_PATH: {self.sessions_path}",
            f"  provider: {self.provider_url}",
            f"  health timeout: {self._health_timeout:.1f}s",
            f"  log: {self.log_path}",
        ]
        for spec in self.extra_provider_specs():
            lines.append(f"  extra provider: {spec['name']} → {spec['base_url']}")
        return "\n".join(lines)

    def _prepare_dirs(self) -> None:
        self.root.mkdir(parents=True, exist_ok=True)
        self.user_home.mkdir(parents=True, exist_ok=True)
        self.wing_home.mkdir(parents=True, exist_ok=True)
        self.sessions_path.mkdir(parents=True, exist_ok=True)
        self.artifacts_path.mkdir(parents=True, exist_ok=True)
        for relative in self._pre_start_dirs:
            (self.wing_home / relative).mkdir(parents=True, exist_ok=True)

    def _resolve_binary(self) -> Path:
        if self._gateway_bin is None:
            if self._gateway_bin_override is not None:
                if not self._gateway_bin_override.is_file():
                    raise ProbeEnvError(
                        "gateway_bin override does not exist: "
                        f"{self._gateway_bin_override}"
                    )
                self._gateway_bin = self._gateway_bin_override.resolve()
            else:
                self._gateway_bin = resolve_gateway_bin()
        return self._gateway_bin

    def env_vars(self) -> dict[str, str]:
        """网关子进程环境：显式指向 tmp。

        同时把 loopback 并入 ``NO_PROXY``：子进程的 httpx 打假 Provider 时同样
        绕开环境 / 系统代理（见 :data:`LOOPBACK_HOSTS`）。
        """
        env = dict(os.environ)
        # Use an empty user home so SSH discovery and other home-relative lookups stay isolated.
        env["HOME"] = str(self.user_home)
        env["WING_HOME"] = str(self.wing_home)
        env["WING_SESSIONS_PATH"] = str(self.sessions_path)
        env["PYTHONUNBUFFERED"] = "1"
        env["NO_PROXY"] = merge_no_proxy(env.get("NO_PROXY"), env.get("no_proxy"))
        env["no_proxy"] = env["NO_PROXY"]
        env.update(self._env_overrides)
        return env

    def gateway_config_path(self) -> Path:
        """**子进程**实际会读的那份 ``config.yaml``（跟随 ``env_overrides`` 的 WING_HOME）。"""
        home = self.env_vars().get("WING_HOME")
        return Path(home) / "core" / "config.yaml" if home else self.config_path

    def command(self, port: int | None = None) -> list[str]:
        """本次（或给定端口的）启动命令——报告用。"""
        binary = self._gateway_bin or self._gateway_bin_override
        target_port = self._port if port is None else port
        return [str(binary or "<wing-gateway>"), "-p", str(target_port or 0)]

    def _spawn(self, binary: Path, port: int, *, attempt: int) -> None:
        self._close_log()
        self._log_handle = open(self.log_path, "ab")
        self._log_marker(
            f"--- probe: starting {binary} -p {port} (attempt {attempt}) ---"
        )
        try:
            self._process = subprocess.Popen(
                [str(binary), "-p", str(port)],
                cwd=str(self.root),
                env=self.env_vars(),
                stdout=self._log_handle,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            )
        except OSError as exc:
            raise ProbeEnvError(f"failed to spawn {binary}: {exc}") from exc

    def _log_marker(self, text: str) -> None:
        if self._log_handle is not None:
            self._log_handle.write(f"{text}\n".encode())
            self._log_handle.flush()

    def _close_log(self) -> None:
        if self._log_handle is not None:
            try:
                self._log_handle.flush()
                self._log_handle.close()
            finally:
                self._log_handle = None

    # ── 属性 ────────────────────────────────────────────────

    @property
    def gateway_bin(self) -> Path | None:
        """解析出的网关可执行文件（未启动时为 None）。"""
        return self._gateway_bin

    @property
    def port(self) -> int | None:
        """网关端口（未启动时为 None）。"""
        return self._port

    @property
    def gateway_url(self) -> str:
        return f"http://{DEFAULT_HOST}:{self._port or 0}"

    @property
    def provider_url(self) -> str:
        return self.provider.url

    @property
    def process(self) -> subprocess.Popen[bytes] | None:
        return self._process

    @property
    def _admin_key(self) -> str | None:
        """``auth.keys`` 里第一把非 ``tool_runtime`` 角色的 key（没有则 ``None``）。

        admin 是全量访问（隐式"非受限"角色），所以它能读 ``/api/settings/get``、
        也能关自己的网关；只有 tool_runtime key 时两件事都做不了（403）。
        """
        keys = (self.auth or {}).get("keys")
        if not isinstance(keys, Sequence):
            return None
        for entry in keys:
            if not isinstance(entry, Mapping):
                continue
            key = entry.get("key")
            if not isinstance(key, str) or not key:
                continue
            if entry.get("role", "admin") != "tool_runtime":
                return key
        return None

    @property
    def shutdown_api_key(self) -> str | None:
        """关闭自己的网关子进程时要带的 key（auth 段里挑一把非 tool_runtime 的）。

        ``/api/shutdown`` 不在 ``tool_runtime`` 的 allowlist 里：auth 打开时必须带
        一把 admin 语义的 key 才能优雅关停，否则只能等 ``terminate()`` 兜底（正确
        但慢 5s）。场景没给 auth / 没给 keys 时返回 None——关停退化为 terminate，
        不影响正确性；只给了 tool_runtime key 时退回那把（拿不到权限，但语义上
        "关自己的进程"仍优先于无 key 的 401）。
        """
        if (key := self._admin_key) is not None:
            return key
        keys = (self.auth or {}).get("keys")
        if not isinstance(keys, Sequence):
            return None
        for entry in keys:
            if isinstance(entry, Mapping):
                key = entry.get("key")
                if isinstance(key, str) and key:
                    return key
        return None

    def session_dir(self, session_id: str) -> Path:
        """会话持久目录 ``<sessions>/<session_id>/``（history.jsonl 所在）。"""
        return self.sessions_path / session_id

    def log_tail(self, max_lines: int = LOG_TAIL_LINES) -> str:
        return read_log_tail(self.log_path, max_lines=max_lines)

    def register(self, model: str, script: Script) -> None:
        """注册剧本（转发给假 Provider 的注册表）。"""
        self.provider.register(model, script)

    # ── 停止 ────────────────────────────────────────────────
    #
    # 两条路径（快路径 / 优雅路径），判据见下面两个入口。
    # 一句话：**这条 lane 之后还有没有人观察「停机时发生的事」**——没有就 stop()。
    #
    #   stop()      快：SIGKILL，不跑 lifespan。默认（fixture teardown / 失败收尾）。
    #   shutdown()  优雅：POST /api/shutdown → 等进程自己退。唯一跑 lifespan 的入口。
    #
    # 需要观察停机语义（账本兜底落盘 / 后台任务收尾 / provider 与 SQLite 关闭 /
    # 跨重启补偿）的场景，必须在场景体里显式调 shutdown()——不要指望 teardown 的
    # 隐式行为。两条路径共用 _shut() 的收尾序，幂等与单向闸门语义相同。

    async def stop(self) -> None:
        """**快**收尾：SIGKILL 网关（不跑 lifespan）+ 收假 Provider。

        teardown 的默认路径：``stop()`` 之后不存在任何断言（内置不变量与现场转储都在
        它之前完成），所以 lifespan 收尾跑与不跑没有观察者，而它固定换来的 0.3s
        （``/api/shutdown`` 的 ``call_later(0.1)`` + uvicorn ``main_loop`` 与
        ``shutdown()`` 各一次 ``sleep(0.1)``）没有任何被测语义。

        幂等、不抛（失败场景的 teardown 与 ``start()`` 的失败收尾都要能安全调用）。
        ``_stopped`` 是**单向闸门**：一旦停止，同一个 env 实例就报废了——之后再
        ``stop()`` / ``shutdown()`` 直接返回，``start()`` 也不支持在同一实例上重启
        （端口 / 子进程 / 假 Provider 状态都不是可重置的）。需要新环境就新建一个
        ``ProbeEnv`` / ``Probe``（fixture 每场景一个，正是这条约定的用法）。
        """
        await self._shut(graceless=True)

    async def shutdown(self) -> None:
        """**优雅**收尾：``/api/shutdown`` → 等退出（≤5s）→ ``terminate`` → ``kill``。

        唯一会让网关跑 lifespan 收尾的入口：断言「停机后才落盘 / 才收掉的状态」、
        让唤醒的错过补发真的发生、或验证优雅停机自身的场景用它。

        幂等、不抛；与 :meth:`stop` 共用单向闸门（两个只应有一个先到，后到的是
        no-op）。网关不理会 ``/api/shutdown``（连接被拒 / 401）时退到 terminate 阶梯，
        不会挂在等待上。
        """
        await self._shut(graceless=False)

    async def _shut(self, *, graceless: bool) -> None:
        """两条停止路径的唯一收尾序（闸门 → 停进程 → 收假 Provider → 关日志）。"""
        if self._stopped:
            return
        self._stopped = True
        try:
            if graceless:
                await self._kill_process()
            else:
                await self._graceful_stop_process()
        finally:
            try:
                if self.provider.started:
                    await self.provider.stop()
            finally:
                self._close_log()

    async def _kill_process(self) -> None:
        """SIGKILL 网关的**整个进程组**并收尸（已退出时只清引用，不抛）。

        ``stop()``（快路径）与 ``kill_gateway()``（只杀进程、env 继续用）共用。

        杀进程组而不是只杀 leader：网关是 ``start_new_session=True`` 起的（自成会话 /
        进程组），组杀能带走任何没有自己 setsid 的后代。``wing/common/process.py`` 的
        killpg 是同一套语义。

        **覆盖率采集时多一步**：先发 :data:`COVERAGE_FLUSH_SIGNAL` 让网关把 coverage
        数据刷盘（bootstrap 存完即自杀），再按原样组杀兜底。刷盘不改变被测语义——
        ``os._exit`` / 自杀都不跑 lifespan，与纯 SIGKILL 的观测面相同。

        **边界**：Bash 工具的子进程为了能 killpg 自己也 ``start_new_session=True``，
        所以它们不在网关的会话里——快停机收不到正在跑的工具子进程。场景因此不该在
        回合在飞的时候结束（优雅路径会等回合收尾，快路径不会）。这条边界默认不可见，
        把 ``WING_PROBE_ORPHAN_SCAN=1`` 打开会在收尾前扫一次进程表，把"会活下来的后代"
        记进网关日志（每次收尾一次 ``ps``，~10ms，所以默认关）。
        """
        process = self._process
        if process is not None and process.poll() is None:
            if orphan_scan_enabled():
                self._log_marker(f"--- probe: survivors {self._orphan_report()} ---")
            # 机制无关的标记：快停机的语义是「不跑 lifespan」，怎么死的（外部 SIGKILL /
            # 采集时自己刷盘后自杀）是实现细节，场景不该钉前者。
            self._log_marker("--- probe: fast stop (no lifespan) ---")
            # 组号先取下来：刷盘可能让 leader 自己先死，那时 os.getpgid 就取不到了，
            # 而「组杀带走未 setsid 的后代」这条保证不该因此变成条件式。
            try:
                pgid: int | None = os.getpgid(process.pid)
            except ProcessLookupError:  # pragma: no cover - 竞态
                pgid = None
            if coverage_enabled():
                await self._flush_coverage(process)
            if pgid is not None:
                self._log_marker("--- probe: kill -9 gateway (process group) ---")
                try:
                    os.killpg(pgid, signal.SIGKILL)
                except (ProcessLookupError, PermissionError):  # pragma: no cover - 竞态
                    process.kill()
            try:
                await asyncio.to_thread(process.wait, timeout=DEFAULT_SHUTDOWN_WAIT)
            except subprocess.TimeoutExpired:  # pragma: no cover - 不可杀进程
                # 单向闸门已经落下了（`stop()` 进来就置位），没有第二次机会：这里只
                # 保留引用并留下 ERROR，别把"还能重试"写进注释——那是不存在的路径。
                self._log_marker("--- probe: gateway survived SIGKILL ---")
                _log.error("gateway process survived SIGKILL (pid=%s)", process.pid)
                return
        if process is not None:
            self._log_marker(
                f"--- probe: gateway exited (code={process.returncode}) ---"
            )
        self._process = None

    async def _flush_coverage(self, process: subprocess.Popen[bytes]) -> None:
        """让网关把 coverage 数据刷盘再死（超时则不阻塞收尾，交给组杀）。

        只发给 leader，不经进程组——见 :data:`COVERAGE_FLUSH_SIGNAL`。进程已退出时
        ``send_signal`` 抛 ``ProcessLookupError``：那是正常竞态，静默继续。
        """
        self._log_marker("--- probe: coverage flush ---")
        try:
            process.send_signal(COVERAGE_FLUSH_SIGNAL)
        except ProcessLookupError:  # pragma: no cover - 竞态
            return
        try:
            await asyncio.to_thread(process.wait, timeout=COVERAGE_FLUSH_WAIT)
        except subprocess.TimeoutExpired:  # pragma: no cover - 处理函数缺失 / 卡住
            self._log_marker("--- probe: coverage flush timed out ---")

    async def _graceful_stop_process(self) -> None:
        """请网关自己退（``/api/shutdown``）再兜底 terminate/kill；env 继续可用。

        ``shutdown()``（收尾）与 ``restart_gateway()``（跨重启语义的观测前提）共用。
        """
        if self._process is not None and self._process.poll() is None:
            await self._request_shutdown()
        await self._terminate_process()

    async def _request_shutdown(self) -> None:
        """POST /api/shutdown（best effort：连接已被回收时静默继续走 terminate）。

        auth 打开时该端点也受鉴权保护（不在 tool_runtime allowlist 里）——用
        :attr:`shutdown_api_key`（场景写进 ``auth.keys`` 的那把）关自己的子进程，
        否则会拿到 401、白白走 5s 的 terminate 兜底。
        """
        url = f"{self.gateway_url}/api/shutdown"
        key = self.shutdown_api_key
        headers = {"Authorization": f"Bearer {key}"} if key else None
        try:
            async with httpx.AsyncClient(
                timeout=HEALTH_REQUEST_TIMEOUT, trust_env=False
            ) as client:
                await client.post(url, json={}, headers=headers)
        except httpx.HTTPError as exc:
            _log.debug("probe shutdown request failed (%s): %s", url, exc)

    def _orphan_report(self) -> str:
        """收尾前会活下来的后代（自查用；``ps`` 一次，默认关）。"""
        process = self._process
        if process is None:
            return "(no gateway)"
        try:
            own_group = os.getpgid(process.pid)
        except ProcessLookupError:  # pragma: no cover - 竞态
            return "(gateway gone)"
        dumped = subprocess.run(
            ["ps", "-axo", "pid=,ppid=,pgid=,command="],
            capture_output=True,
            text=True,
        ).stdout
        children: dict[int, list[tuple[int, int, str]]] = {}
        for line in dumped.splitlines():
            parts = line.split(None, 3)
            if len(parts) < 4:
                continue
            try:
                pid, ppid, pgid = int(parts[0]), int(parts[1]), int(parts[2])
            except ValueError:  # pragma: no cover - ps 的表头 / 异常行
                continue
            children.setdefault(ppid, []).append((pid, pgid, parts[3]))
        survivors: list[str] = []
        stack = [process.pid]
        while stack:
            for pid, pgid, command in children.get(stack.pop(), []):
                stack.append(pid)
                # 同组的会随 killpg 一起走；不同组 = 自己 setsid 的，会活下来。
                if pgid != own_group:
                    survivors.append(f"{pid} {command}")
        return "; ".join(survivors) if survivors else "(none)"

    async def _terminate_process(self) -> None:
        process = self._process
        if process is None:
            return
        if process.poll() is None:
            try:
                await asyncio.to_thread(process.wait, timeout=DEFAULT_SHUTDOWN_WAIT)
            except subprocess.TimeoutExpired:
                self._log_marker("--- probe: terminate() ---")
                process.terminate()
                try:
                    await asyncio.to_thread(process.wait, timeout=DEFAULT_SHUTDOWN_WAIT)
                except subprocess.TimeoutExpired:
                    self._log_marker("--- probe: kill() ---")
                    process.kill()
                    try:
                        await asyncio.to_thread(
                            process.wait, timeout=DEFAULT_SHUTDOWN_WAIT
                        )
                    except subprocess.TimeoutExpired:
                        _log.warning("gateway process did not exit after kill()")
        self._log_marker(f"--- probe: gateway exited (code={process.returncode}) ---")
        self._process = None

    async def __aenter__(self) -> ProbeEnv:
        if self._process is None:
            await self.start_provider()
            await self.start_gateway()
        return self

    async def __aexit__(self, *_: Any) -> None:
        await self.stop()
