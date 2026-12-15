"""wing-core 测试共享 fixtures。

所有测试共享：
  - WING_SESSIONS_PATH 设为临时目录，避免测试 session 污染
    用户真实的 ~/.wing/sessions/ 目录；
  - WING_HOME 每个测试一个临时目录（见 `_isolate_wing_home`），审计行（wing.db）
    因此绝不落进开发者真实目录；
  - 自动 mock config，避免加载真实 config.yaml（可能使用旧格式）
  - 显式装配内置工具、审计和遥测（`_install_wing`）。
"""

import logging
import os
import shutil
import sys
import tempfile
from collections.abc import Callable, Generator, Iterator
from contextlib import contextmanager
from pathlib import Path
from unittest.mock import patch

import pytest
from _support import reset_event_bus

from wing.provider.base import ModelProvider


class _CapturingHandler(logging.Handler):
    """捕获 ``wing`` logger 的记录/消息（``propagate=False``，caplog 抓不到）。"""

    def __init__(self, level: int = logging.WARNING) -> None:
        super().__init__(level=level)
        self.records: list[logging.LogRecord] = []
        self.messages: list[str] = []

    def emit(self, record: logging.LogRecord) -> None:
        self.records.append(record)
        self.messages.append(record.getMessage())


@contextmanager
def _capture_wing(level: int) -> Generator[_CapturingHandler]:
    """把捕获 handler 挂到 ``wing`` logger 上（装配/拆卸只此一处）。

    ``wing/common/logger.py`` 在导入时就把 ``propagate`` 关掉（日志只经显式装配
    的文件 handler 出去），因此 pytest 的 ``caplog``（挂在 root 上）看不到任何一条
    后端日志——实测 ``caplog.text`` 为空串。这里走同一条通道，不依赖 cwd / 配置文件。
    """
    logger = logging.getLogger("wing")
    handler = _CapturingHandler(level)
    previous_level = logger.level
    logger.addHandler(handler)
    logger.setLevel(level)
    try:
        yield handler
    finally:
        logger.removeHandler(handler)
        logger.setLevel(previous_level)


@pytest.fixture
def wing_warnings() -> Iterator[list[str]]:
    """抓 ``wing`` logger 的 WARNING 消息。"""
    with _capture_wing(logging.WARNING) as handler:
        yield handler.messages


@pytest.fixture
def wing_records() -> Iterator[list[logging.LogRecord]]:
    """抓 ``wing`` logger 的 WARNING **记录**（要断言 ``exc_info`` 等字段时用它）。"""
    with _capture_wing(logging.WARNING) as handler:
        yield handler.records


@pytest.fixture
def wing_debug_logs() -> Iterator[list[str]]:
    """抓 ``wing`` logger 的 DEBUG 及更高级别消息。"""
    with _capture_wing(logging.DEBUG) as handler:
        yield handler.messages


# 模块级：整个测试 session 共享一个临时目录
_TEST_SESSIONS_DIR = tempfile.mkdtemp(prefix="wing-test-sessions-")
os.environ["WING_SESSIONS_PATH"] = _TEST_SESSIONS_DIR


def _has_evidence(root: Path) -> bool:
    """目录里有没有东西（不存在 / 空的都算没有）。"""
    return root.is_dir() and any(root.iterdir())


@pytest.hookimpl(trylast=True)
def pytest_sessionfinish(session: pytest.Session, exitstatus: pytest.ExitCode) -> None:
    """删掉本进程 ``mkdtemp`` 出来的 session 根；留下现场时打印它的路径。

    全绿（``exitstatus == OK``）一律删，和 pytest 自带的 ``tmp_path_retention_policy
    = "failed"`` 同口径；非全绿（collection error / interrupted / 没收集到用例 5）
    但目录是**空**的也删——没有现场可看，留着只是多一枚 inode。

    xdist 的每个 worker / controller 都是独立进程、各自建一枚，拿到的 ``exitstatus``
    也是它自己的分片结果——绿的分片删自己那份，红的那份留着可查。controller 那枚
    必然是空的（它不跑用例），于是不会被报出来，多行同构输出也就不会让人挑不出该
    看哪个。

    路径写 stderr：xdist worker 的 fd 1 被 execnet 指向 /dev/null，写 stdout 的提示
    会**静默消失**（实测 `-n` 下 `print` 一行都看不到），fd 2 是继承的。只删自己建的
    那一个绝对路径，不 glob、不碰父目录。
    """
    root = Path(_TEST_SESSIONS_DIR)
    if exitstatus == pytest.ExitCode.OK or not _has_evidence(root):
        shutil.rmtree(root, ignore_errors=True)
    else:
        print(f"\nwing-test-sessions kept for inspection: {root}", file=sys.stderr)


@pytest.fixture(scope="session", autouse=True)
def _install_wing() -> None:
    """显式安装内置能力——测试侧的组合根等价物。

    顶层 `wing/__init__` 不做 import 副作用；测试大量直接构造
    SessionManager / AgentTemplate（不经 WingRuntime），必须在此完成与
    `WingRuntime.__init__` 相同的装配。
      - `import wing.tools` 注册内置工具。
      - `wing.audit.install()` 和 `wing.telemetry.events.install(identity=...)` 订阅 EventBus。
    """
    import wing.tools  # noqa: F401 — 导入触发装饰器注册
    from wing.audit import install as install_audit
    from wing.runtime import _metrics_identity
    from wing.telemetry.events import install as install_metrics

    install_audit()
    install_metrics(identity=_metrics_identity)


@pytest.fixture(autouse=True)
def _isolate_wing_home(monkeypatch: pytest.MonkeyPatch) -> Iterator[None]:
    """每个测试一枚临时 WING_HOME，并重置进程级 wing.db 单例。

    不隔离的话审计行会写进开发者真实的 ``~/.wing/core/wing.db``。单例按 env 在
    **首次 get_database() 时**解析路径，所以必须在测试前 reset（丢掉上一个测试
    的连接）、测试后也 reset（关闭连接再删目录）。
    """
    from wing.db import reset_database

    home = Path(tempfile.mkdtemp(prefix="wing-test-home-"))
    monkeypatch.setenv("WING_HOME", str(home))
    monkeypatch.setenv("HOME", str(home))
    reset_database()
    try:
        yield
    finally:
        reset_database()
        shutil.rmtree(home, ignore_errors=True)


@pytest.fixture(autouse=True)
def _isolate_sessions(monkeypatch: pytest.MonkeyPatch) -> None:
    """将 session 存储重定向到临时目录。

    autouse fixture，每个测试自动生效。
    """
    monkeypatch.setenv("WING_SESSIONS_PATH", _TEST_SESSIONS_DIR)


@pytest.fixture(autouse=True)
def _isolate_provider_pool(monkeypatch: pytest.MonkeyPatch) -> Iterator[None]:
    """每个测试一枚全新 provider 池。

    池是模块级单例（生产语义如此）；实例若是跨测试复用，会携带上一个测试的
    配置快照（base_url / api_key 等）——必须隔离，否则测试之间互相污染。
    """
    import wing.provider.pool as pool_mod

    monkeypatch.setattr(pool_mod, "_pool", pool_mod.ProviderPool())
    yield


@pytest.fixture()
def install_provider() -> Callable[[ModelProvider], ModelProvider]:
    """把测试自建的 provider 实例登记进共享池（按 provider.name 替换懒建条目）。

    agent 只持 provider name、解析一律经池——需要注入定制实例（假 client /
    定制 config）的测试用本 fixture 把实例放回池里，而不是绕过池传递实例。
    （池单例已被 ``_isolate_provider_pool`` 逐测试替换，登记随测试消亡。）
    """
    import wing.provider.pool as pool_mod

    def _install(provider: ModelProvider) -> ModelProvider:
        pool_mod._pool._providers[provider.name] = provider
        return provider

    return _install


@pytest.fixture(autouse=True)
def _isolate_config():
    """每个测试一枚最小化的 Config 单例，避免加载真实 config.yaml。

    需要改动配置的测试按参数名显式声明它（``_isolate_config``），改动随测试消亡。
    """
    from wing.config import AgentConfig, Config, ProviderConfig, reset_config

    reset_config()

    test_config = Config(
        providers=[
            ProviderConfig(
                name="default",
                base_url="https://api.example.com",
                api_key="test",
                models=[{"name": "gpt-4"}],
            ),
            ProviderConfig(
                name="alt",
                base_url="https://api.alt.com",
                api_key="test-alt",
                models=[
                    {"name": "qwen3-max"},
                    {"name": "gpt-4o-mini"},
                    {"name": "claude-x"},
                ],
            ),
        ],
        agents=[
            AgentConfig(
                name="default",
                model="gpt-4",
                tools=[
                    "Bash",
                    "Read",
                    "Write",
                    "Glob",
                    "Grep",
                    "AskUserQuestion",
                    "TodoWrite",
                ],
            )
        ],
    )

    # 只替换 loader 单例：get_config()（任何模块持有的引用）都在调用时读它；
    # 额外 patch `wing.config.get_config` 名字反而会让惰性 import 的读取方
    # （如 wing.provider.pool）绕开测试注入的 config。
    with patch("wing.config.loader._config", test_config):
        yield test_config

    reset_config()


@pytest.fixture
def cleanup_event_bus() -> Iterator[None]:
    """每个测试前后清空全局 EventBus 的订阅者与路由表。

    总线上的会话管理器订阅也会被清空。使用此 fixture 的测试在函数级构造管理器或 Runtime，
    由需要隔离的模块通过 ``pytest.mark.usefixtures("cleanup_event_bus")`` 声明。
    """
    reset_event_bus()
    yield
    reset_event_bus()


@pytest.fixture
def tmp_dir() -> Iterator[Path]:
    """一个测试独占的临时目录（结束即删）。"""
    d = tempfile.mkdtemp()
    yield Path(d)
    shutil.rmtree(d)


@pytest.fixture
def isolated_runtime(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    """每测试一枚独立 sessions 根上的真实 `WingRuntime`（不碰共享临时目录）。

    名字写出它唯一特殊的地方：绝大多数文件的 `runtime` fixture 是裸 `WingRuntime()`，
    共用 session 级的临时 sessions 目录——两者不可互换。
    """
    from wing.runtime import WingRuntime

    monkeypatch.setenv("WING_SESSIONS_PATH", str(tmp_path / "sessions"))
    return WingRuntime()
