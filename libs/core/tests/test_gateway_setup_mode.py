"""Setup mode 端到端：降级启动 · 守门 · 修复模式鉴权 · 就地转入正常模式。

使用真实 ``GatewayServer`` 与启用 lifespan 的 TestClient。验证配置损坏后进程继续运行，
按 ``SETUP_ALLOWED_PATHS`` 放行请求，修复配置后就地转入正常模式。
``WING_HOME`` 和会话目录均指向临时目录。
"""

from __future__ import annotations

import contextlib
import hashlib
import sys
from collections.abc import Generator
from pathlib import Path
from unittest.mock import patch

import pytest
import yaml
from fastapi.testclient import TestClient
from starlette.websockets import WebSocketDisconnect

from wing.config import ProblemKind, get_config, load_config, reset_config
from wing.config.boot import BootFailure, boot_config
from wing.config.catalog import build_catalog
from wing.config.emit import default_document, emit_config_yaml
from wing.gateway.server import _SetupRuntime
from wing.gateway.setup_guard import SETUP_ALLOWED_PATHS, SetupModeError

#: loopback 来源地址（httpx 的 ``client=`` 会把它写进 ASGI scope）；
#: 默认的 ``TestClient`` 来源是 ``("testclient", 50000)`` —— 天然的非 loopback。
LOOPBACK = ("127.0.0.1", 41000)

#: 合法配置：一个 provider + 一个引用它的 agent。
VALID_YAML = """\
providers:
  - name: local
    base_url: http://127.0.0.1:1/v1
    api_key: k
    models: [{name: m}]
agents:
  - name: default
    model: m
"""

#: 非法配置：一个 provider 没声明模型 + agents[0].model 未命中
#: id 空间（目录非空时才会报「未命中」，所以第二个 provider 必须有合法模型）。
INVALID_YAML = """\
providers:
  - name: bad
    base_url: http://127.0.0.1:1/v1
    api_key: k
    models: []
  - name: ok
    base_url: http://127.0.0.1:1/v1
    api_key: k
    models: [{name: m}]
agents:
  - name: default
    model: nope
"""

#: YAML 语法错（bad indent）。
SYNTAX_ERROR_YAML = """\
providers:
  - name: bad
   base_url: http://x
"""

#: 修复后的稀疏文档（setup 向导保存的形态）。
GOOD_DOCUMENT = {
    "providers": [
        {
            "name": "p",
            "base_url": "http://127.0.0.1:1/v1",
            "api_key": "k",
            "models": [{"name": "m"}],
        }
    ],
    "agents": [{"name": "default", "model": "m"}],
}

#: 转入正常模式的六步（与 reload_system 的六项**不是**同一份列表）。
ENTER_ITEMS = [
    "config.yaml",
    "log level",
    "prompt commands",
    "runtime",
    "background jobs",
    "auth",
]


def _wing_home(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, text: str | None
) -> Path:
    """WING_HOME → tmp（可选写入 config.yaml），并清掉 loader 单例（conftest 注入过）。"""
    monkeypatch.setenv("WING_HOME", str(tmp_path))
    monkeypatch.setenv("WING_SESSIONS_PATH", str(tmp_path / "sessions"))
    reset_config()
    path = tmp_path / "core" / "config.yaml"
    if text is not None:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
    return path


def _server(text: str | None, tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    """tmp WING_HOME + 真 ``GatewayServer``（lifespan 由 TestClient 起）。"""
    _wing_home(tmp_path, monkeypatch, text)
    from wing.gateway.server import GatewayServer

    return GatewayServer()


@contextlib.contextmanager
def _client(server, *, loopback: bool = True) -> Generator[TestClient, None, None]:
    """TestClient（lifespan 真跑）：``loopback=True`` 伪造 loopback 来源地址，
    ``False`` 用 TestClient 的默认来源（``testclient``，天然非 loopback）。"""
    if loopback:
        with TestClient(server._app, client=LOOPBACK) as tc:
            yield tc
    else:
        with TestClient(server._app) as tc:
            yield tc


# ============================================================
# boot_config —— 永不抛的启动读取
# ============================================================


class TestBootConfig:
    def test_missing_file_writes_template_and_boots_degraded(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        server = _server(None, tmp_path, monkeypatch)
        path = tmp_path / "core" / "config.yaml"

        assert server.in_setup_mode is True
        assert server.boot_reason is BootFailure.TEMPLATE_CREATED
        # 首次运行 = 向导：模板落盘（emitter 的唯一产物，与保存路径共用）。
        assert path.read_text(encoding="utf-8") == emit_config_yaml(
            default_document(), build_catalog()
        )
        # 模板的天然 problem：providers / agents 空（顺序 = cross_field_problems 的契约）。
        assert [p.path for p in server.setup_problems] == ["agents", "providers"]
        assert {p.kind for p in server.setup_problems} == {ProblemKind.EMPTY_LIST}

    def test_invalid_config_boots_degraded_with_located_problems(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        server = _server(INVALID_YAML, tmp_path, monkeypatch)

        assert server.in_setup_mode is True
        assert server.boot_reason is BootFailure.INVALID
        problems = {p.path: p.kind for p in server.setup_problems}
        assert problems["providers[0].models"] is ProblemKind.MISSING_REQUIRED
        assert problems["agents[0].model"] is ProblemKind.UNKNOWN_REFERENCE

    def test_yaml_syntax_error_reports_the_line_number(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        server = _server(SYNTAX_ERROR_YAML, tmp_path, monkeypatch)

        assert server.in_setup_mode is True
        assert server.boot_reason is BootFailure.PARSE_ERROR
        (problem,) = server.setup_problems
        assert problem.path is None  # 文档级：定位不到单个字段
        with pytest.raises(yaml.YAMLError) as excinfo:
            yaml.safe_load(SYNTAX_ERROR_YAML)
        expected_line = excinfo.value.problem_mark.line + 1  # ty: ignore[missing-attribute]
        assert f"第 {expected_line} 行" in problem.message

    def test_boot_config_never_raises_and_keeps_the_loader_contract(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """``boot_config()`` 永不抛；``load_config()`` / ``get_config()`` 仍然抛（对外行为未变）。"""
        _wing_home(tmp_path, monkeypatch, INVALID_YAML)

        boot = boot_config()
        assert boot.ok is False and boot.config is None
        assert boot.path == tmp_path / "core" / "config.yaml"
        assert boot.problems

        # loader 的契约一字未改：非法配置仍然抛 ValueError（不是失败 → 不是退出）。
        with pytest.raises(ValueError, match="Invalid config"):
            load_config()
        with pytest.raises(ValueError, match="Invalid config"):
            get_config()

    def test_host_port_come_from_the_file_even_when_the_config_is_unusable(
        self,
        tmp_path: Path,
        monkeypatch: pytest.MonkeyPatch,
        capsys: pytest.CaptureFixture[str],
    ):
        """``gateway.port`` 合法但 ``providers`` 非法 ⇒ 网关仍监听文件里写的端口。

        Rust 侧 ``cmd/backend_config.rs`` 是 ``#[serde(default)]`` 的部分结构，
        读的是同一份文件的同一段——两边必须落在同一个 endpoint 上。
        """
        _wing_home(tmp_path, monkeypatch, INVALID_YAML + "gateway:\n  port: 39987\n")

        boot = boot_config()
        assert boot.ok is False
        assert boot.reason is BootFailure.INVALID
        assert boot.endpoint == ("127.0.0.1", 39987)  # host 缺省 = 声明默认值

        captured: dict[str, object] = {}
        monkeypatch.setattr(sys, "argv", ["wing-gateway"])
        from wing.gateway import cli

        monkeypatch.setattr(
            cli.GatewayServer,
            "start",
            lambda self: captured.update(host=self.host, port=self.port),
        )
        cli.main()
        assert captured == {"host": "127.0.0.1", "port": 39987}
        # 降级横幅：reason + 前 10 条 problem 的定位 + 修复指引（进的是**终端**，
        # 配置坏掉时用户第一眼就要看到「怎么修」）。
        out = capsys.readouterr().out
        assert "⚠ 配置不可用（invalid）：网关以修复模式启动 127.0.0.1:39987" in out
        assert "providers[0].models" in out
        assert "wing config doctor" in out


# ============================================================
# 守门 —— 白名单可用，其余 503 setup_mode
# ============================================================


class TestSetupGuard:
    def test_allowlist_is_available_and_the_rest_is_503_setup_mode(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        server = _server(INVALID_YAML, tmp_path, monkeypatch)
        path = tmp_path / "core" / "config.yaml"
        before = path.read_bytes()

        with _client(server) as tc:
            for allowed in (
                "/api/health",
                "/api/settings/schema",
                "/api/settings/get",
                "/api/settings/status",
            ):
                resp = tc.get(allowed)
                assert resp.status_code == 200, (allowed, resp.text)

            # /api/settings/set 也在白名单里：非法文档照常给出 ok=false + problems，
            # 且**一个字节都不写**（全有或全无在 setup mode 下同样成立）。
            resp = tc.post(
                "/api/settings/set", json={"base": None, "document": {"providers": []}}
            )
            assert resp.status_code == 200
            assert resp.json()["ok"] is False
            assert resp.json()["problems"]
            assert path.read_bytes() == before

            for blocked, method in (
                ("/api/session/create", "POST"),
                ("/api/session/list", "GET"),
                ("/api/models", "GET"),
                ("/api/agents", "GET"),
                ("/api/commands", "GET"),
                ("/api/tools", "GET"),
                ("/api/workspace/roots", "GET"),
                ("/api/workspace/list", "GET"),
                ("/api/system/reload", "POST"),
            ):
                resp = tc.request(method, blocked, json={})
                assert resp.status_code == 503, (blocked, resp.status_code)
                body = resp.json()
                # P4：守门**显式**覆盖 error 码（HTTP_ERROR_TYPES[503] 是通用值）。
                assert body["error"] == "setup_mode", blocked
                assert "agents[0].model" in body["detail"], blocked

        # /api/shutdown 在名单里，但不打它（真 SIGTERM）。
        assert "/api/shutdown" in SETUP_ALLOWED_PATHS

    def test_generic_503_is_not_setup_mode(self):
        """P4：``HTTP_ERROR_TYPES[503]`` 是通用的 service_unavailable。"""
        import json

        from wing.gateway.protocol import error_response

        body = json.loads(bytes(error_response(503, "boom").body).decode("utf-8"))
        assert body["error"] == "service_unavailable"

    def test_ws_refuses_the_handshake_in_setup_mode(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """accept **之前** close ⇒ 客户端看到的是握手失败（不是连上就断）。"""
        server = _server(INVALID_YAML, tmp_path, monkeypatch)
        with _client(server) as tc:
            with pytest.raises(WebSocketDisconnect):
                with tc.websocket_connect("/ws"):
                    pass  # pragma: no cover - 到不了这里

    def test_loopback_repair_access_and_remote_403(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        server = _server(INVALID_YAML, tmp_path, monkeypatch)

        with _client(server, loopback=True) as tc:
            # 修复模式：loopback 免 key（配置坏掉时 auth 配置本身不可信）。
            assert tc.get("/api/settings/status").status_code == 200

        with _client(server, loopback=False) as tc:
            resp = tc.get("/api/settings/status")
            assert resp.status_code == 403
            assert "setup mode" in resp.json()["detail"]
            # loopback 判定先于守门：受限路径也是 403（不是 503）。
            assert tc.get("/api/session/list").status_code == 403

    def test_normal_mode_keeps_the_existing_auth_path(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """正常模式：auth 关闭时非 loopback 照常放行（setup 分支不越界）。"""
        server = _server(VALID_YAML, tmp_path, monkeypatch)
        assert server.in_setup_mode is False

        with _client(server, loopback=False) as tc:
            assert tc.get("/api/health").status_code == 200
            assert tc.get("/api/settings/status").status_code == 200

    def test_setup_runtime_rejects_everything_but_the_save(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """替身只放行保存事务：**任何**别的入口（含继承来的方法）都是 SetupModeError。

        加固点：``list_models`` 是 ``WingRuntime`` 上的真实方法，不碰替身缺失的
        状态——``__getattr__`` 式的守卫会放过它（把该守卫改成 ``__getattr__`` 实测成了 500）。
        这里逐个点名。
        """
        server = _server(INVALID_YAML, tmp_path, monkeypatch)
        assert isinstance(server.runtime, _SetupRuntime)

        for name in ("list_sessions", "list_models", "create_session", "post"):
            with pytest.raises(SetupModeError):
                getattr(server.runtime, name)
        with pytest.raises(SetupModeError):
            _ = server.runtime.sm
        # 白名单里的两个入口照常可用（保存事务 + ⑦ 步效应）。
        assert callable(server.runtime.apply_settings)

    def test_setup_mode_error_maps_to_503_setup_mode(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """万一 ``SetupModeError`` 可达：503 + ``error="setup_mode"``（不是 400/500）。

        正常路径里守门中间件保证它不可达（替身只在保存事务上放行）；这里让替身的
        ⑦ 步直接抛，钉住 app 的异常处理器形状。
        """
        server = _server(INVALID_YAML, tmp_path, monkeypatch)
        with _client(server) as tc:
            with patch.object(
                _SetupRuntime,
                "post_write_effect",
                side_effect=SetupModeError(server.setup_problems),
            ):
                resp = tc.post(
                    "/api/settings/set",
                    json={"base": None, "document": GOOD_DOCUMENT},
                )
            assert resp.status_code == 503
            body = resp.json()
            assert body["error"] == "setup_mode"
            assert "agents[0].model" in body["detail"]


# ============================================================
# 修复模式的免 key 边界：**绑定地址**也必须是 loopback
# ============================================================


#: 会不会被当作「loopback 绑定」的地址；``localhost`` 是 defensive 拼写。
_LOOPBACK_BINDINGS = ("127.0.0.1", "::1", "localhost")
#: 非 loopback 绑定：``0.0.0.0`` / ``::``（通配）与具体外部地址。
_NON_LOOPBACK_BINDINGS = ("0.0.0.0", "::", "1.2.3.4")


class TestSetupModeBindingBoundary:
    """免 key 修复访问的**两个**条件：来源 loopback **且** 网关自身绑定 loopback。

    只看来访地址不够：任何把流量从 127.0.0.1 转发进来的本机进程都会让
    远端流量以 loopback 身份到达，而 setup mode 授予的是免 key 的整份配置写权限。
    setup mode 下没有可核验的 key（auth 配置不可信），所以非 loopback 绑定一律 403
    ——矩阵只该出现 200 / 403。
    """

    @pytest.mark.parametrize("binding", [*_LOOPBACK_BINDINGS, *_NON_LOOPBACK_BINDINGS])
    @pytest.mark.parametrize("source", ["loopback", "remote", "none"])
    @pytest.mark.parametrize("with_key", [False, True], ids=["no-key", "with-key"])
    def test_keyless_access_is_granted_only_for_a_loopback_binding(
        self,
        binding: str,
        source: str,
        with_key: bool,
        tmp_path: Path,
        monkeypatch: pytest.MonkeyPatch,
    ):
        _wing_home(tmp_path, monkeypatch, INVALID_YAML)
        from wing.gateway.server import GatewayServer

        server = GatewayServer(host=binding)
        assert server.in_setup_mode is True
        kwargs: dict = {}
        if source == "loopback":
            kwargs["client"] = LOOPBACK
        elif source == "none":
            kwargs["client"] = (
                None  # ASGI scope 里 client 缺席（request.client is None）
            )
        headers = {"x-api-key": "any-key"} if with_key else {}

        with TestClient(server._app, **kwargs) as tc:
            resp = tc.get("/api/settings/status", headers=headers)

        expected = (
            200 if (binding in _LOOPBACK_BINDINGS and source == "loopback") else 403
        )
        assert resp.status_code == expected, (binding, source, with_key, resp.text)
        if resp.status_code == 403:
            detail = resp.json()["detail"]
            assert "setup mode" in detail
            if source == "loopback":
                # 本机来源但绑定非 loopback：detail 必须指路（改回 loopback 绑定）。
                assert binding in detail, detail
                assert "non-loopback" in detail, detail

    def test_loopback_binding_still_allows_the_repair_path(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """绑定 loopback（默认配置）时本机来源照旧免 key——正常修复路径不回归。"""
        server = _server(INVALID_YAML, tmp_path, monkeypatch)
        assert server.host == "127.0.0.1"
        with _client(server, loopback=True) as tc:
            assert tc.get("/api/settings/status").status_code == 200


# ============================================================
# 就地转入正常模式
# ============================================================


class TestEnterOperational:
    def test_save_from_setup_mode_enters_operational_in_place(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        server = _server(INVALID_YAML, tmp_path, monkeypatch)
        assert server.in_setup_mode is True

        with _client(server) as tc:
            resp = tc.post(
                "/api/settings/set", json={"base": None, "document": GOOD_DOCUMENT}
            )
            assert resp.status_code == 200, resp.text
            body = resp.json()
            assert body["ok"] is True
            assert body["setup_mode_exited"] is True
            assert body["reload"]["ok"] is True
            assert [item["name"] for item in body["reload"]["results"]] == ENTER_ITEMS

            # 网关就地转入正常模式（**不重启进程**）。
            assert server.in_setup_mode is False
            assert not isinstance(server.runtime, _SetupRuntime)
            assert get_config().providers[0].name == "p"
            assert "session-eviction" in server._background.jobs
            assert "session-archive" in server._background.jobs
            # hooks 已加载（WingRuntime 构造的一部分）+ 后台任务在跑（lifespan 已请求）。
            assert server._background.running is True

            # 守门放行、WS 可连、会话可建。
            assert tc.post("/api/session/create", json={}).status_code == 200
            with tc.websocket_connect("/ws") as ws:
                assert ws.receive_json()["client_id"]

    def test_hook_load_failures_surface_in_the_receipt_warnings(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """setup mode 退出路径没有 reload 的 hooks 逐项回执 —— 加载失败走 warnings。

        ④ ``WingRuntime(...)`` 里 hook 失败只有一行 ERROR；用户在 setup mode 修好配置
        保存、看到「已转入正常模式」时，这一条警告是回执里唯一提到坏 hook 的地方
        （逐项名字序是 probe 钉住的对外契约，不能加项）。
        """
        hooks_dir = tmp_path / "hooks"
        hooks_dir.mkdir()
        broken = hooks_dir / "bad_hook.py"
        broken.write_text("import nonexistent_pkg_xyz\n", encoding="utf-8")

        server = _server(INVALID_YAML, tmp_path, monkeypatch)
        document = {**GOOD_DOCUMENT, "hooks": [str(hooks_dir / "*.py")]}

        with _client(server) as tc:
            resp = tc.post(
                "/api/settings/set", json={"base": None, "document": document}
            )
            assert resp.status_code == 200, resp.text
            body = resp.json()

        assert body["ok"] is True
        assert body["setup_mode_exited"] is True
        assert body["reload"]["ok"] is True
        assert [item["name"] for item in body["reload"]["results"]] == ENTER_ITEMS
        warnings = body["warnings"]
        assert any(
            "hook 文件加载失败" in warning and str(broken) in warning
            for warning in warnings
        ), warnings

    def test_transition_failure_keeps_setup_mode(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """文件已写（合法配置），但转入失败 ⇒ ok=true / reload.ok=false / 仍在 setup mode。"""
        path = _wing_home(tmp_path, monkeypatch, INVALID_YAML)
        from wing.gateway.server import GatewayServer

        server = GatewayServer()

        with _client(server) as tc:
            with patch(
                "wing.gateway.server.WingRuntime", side_effect=RuntimeError("boom")
            ):
                resp = tc.post(
                    "/api/settings/set", json={"base": None, "document": GOOD_DOCUMENT}
                )
            assert resp.status_code == 200
            body = resp.json()
            assert body["ok"] is True  # 文件写了——它是合法配置
            assert body["setup_mode_exited"] is False
            assert body["reload"]["ok"] is False
            assert [item["name"] for item in body["reload"]["results"]] == ENTER_ITEMS[
                :4
            ]
            assert body["reload"]["results"][-1]["detail"] == "boom"

            # 文件真的写下去了（配置合法）；网关**保持 setup mode**（没有半死状态）。
            written = yaml.safe_load(path.read_text(encoding="utf-8"))
            assert written["providers"][0]["name"] == "p"
            assert server.in_setup_mode is True
            assert tc.post("/api/session/create", json={}).status_code == 503

        # 下一次保存 / 重启再试：清掉故障后能补上。
        with _client(server) as tc:
            resp = tc.post(
                "/api/settings/set", json={"base": None, "document": GOOD_DOCUMENT}
            )
            assert resp.json()["setup_mode_exited"] is True
            assert server.in_setup_mode is False

    def test_partial_transition_failure_rolls_nothing_back(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """②–③ 失败（这里让 prompt commands 炸）也停在 setup mode，且 ① 的产物不回滚。"""
        server = _server(INVALID_YAML, tmp_path, monkeypatch)
        with _client(server) as tc:
            with patch(
                "wing.gateway.server.register_prompt_commands",
                side_effect=RuntimeError("commands"),
            ):
                body = tc.post(
                    "/api/settings/set", json={"base": None, "document": GOOD_DOCUMENT}
                ).json()
            assert body["ok"] is True
            assert body["setup_mode_exited"] is False
            assert [item["name"] for item in body["reload"]["results"]] == [
                "config.yaml",
                "log level",
                "prompt commands",
            ]
            assert server.in_setup_mode is True


# ============================================================
# 「永不抛」的兜底与坏形态
# ============================================================

#: 五种必须降级启动（而不是抛 / 崩溃）的坏形态（同族的多两种）。
MALFORMED_CONFIGS = {
    "top-level numeric key": "1: oops\n",
    "top-level bool key": "on: true\n",
    "top-level list": "- a\n- b\n",
    "top-level scalar": "42",
    "empty file": "",
    "comments only": "# 只有注释\n",
}


class TestMalformedConfigs:
    @pytest.mark.parametrize("label", sorted(MALFORMED_CONFIGS))
    def test_malformed_config_boots_degraded_without_raising(
        self, label: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """每种坏形态：``boot_config()`` 不抛、网关降级启动、status 报得出问题。"""
        text = MALFORMED_CONFIGS[label]
        # boot_config 本身（不经过服务器）：ok=False + reason/problems 非空。
        _wing_home(tmp_path, monkeypatch, text)
        boot = boot_config()
        assert boot.ok is False, label
        assert boot.config is None, label
        assert boot.reason is not None, label
        assert boot.problems, label

        reset_config()
        server = _server(text, tmp_path, monkeypatch)
        assert server.in_setup_mode is True, label
        with _client(server) as tc:
            assert tc.get("/api/health").status_code == 200, label
            status = tc.get("/api/settings/status").json()
            assert status["valid"] is False, label
            assert status["setup_mode"] is True, label
            assert status["problems"], label
            # 读路径也不许 500（get 同样走 locate_problems）。
            assert tc.get("/api/settings/get").status_code == 200, label

    def test_numeric_top_level_key_keeps_the_gateway_endpoint(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """顶层非字符串键 ≠ 读不出文件：Rust 侧 serde **跳过**它并照读 ``gateway`` 段
        （实测：`serde-probe` 对 ``1: oops`` + ``gateway.port: 39806`` 给出 port 39806）
        ——两边必须落在同一个端口上。"""
        _wing_home(tmp_path, monkeypatch, "1: oops\ngateway:\n  port: 39987\n")

        boot = boot_config()
        assert boot.ok is False
        assert boot.reason is BootFailure.INVALID
        assert boot.endpoint == ("127.0.0.1", 39987)
        assert "顶层键必须是字符串" in boot.problems[0].message
        assert boot.problems[0].path is None

    def test_status_surfaces_the_boot_reason_when_the_disk_view_is_clean(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """顶层数字键在磁盘视图里只是「未知键」（不算错误），但网关因它没起来
        ——``status`` 必须把 boot 侧的问题带出来，否则用户看到 ``invalid`` 却一片空白
        （11 的 setup 首屏会是空清单）。"""
        text = "1: oops\n" + VALID_YAML
        _wing_home(tmp_path, monkeypatch, text)
        server = _server(text, tmp_path, monkeypatch)
        assert server.in_setup_mode is True

        with _client(server) as tc:
            status = tc.get("/api/settings/status").json()
            assert status["valid"] is False
            assert status["setup_mode"] is True
            # 磁盘视图干净（providers/agents 都合法）⇒ 唯一一条就是 boot 侧的。
            assert [(p["path"], p["kind"]) for p in status["problems"]] == [
                (None, "invalid_value")
            ]
            assert "顶层键必须是字符串" in status["problems"][0]["message"]
            # get 同口径（面板的问题列表读它）。
            assert "顶层键必须是字符串" in str(
                tc.get("/api/settings/get").json()["problems"]
            )

    def test_unexpected_failure_becomes_a_problem_not_an_exception(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """「永不抛」靠**最外层兜底**实现：连没想到的异常也变成一条文档级 problem。"""
        _wing_home(tmp_path, monkeypatch, VALID_YAML)
        from wing.config.document import UNPARSEABLE_CONFIG_HINT

        def boom(*args: object, **kwargs: object) -> object:
            raise RuntimeError("unexpectable")

        monkeypatch.setattr("wing.config.boot.yaml.safe_load", boom)
        boot = boot_config()
        assert boot.ok is False
        assert boot.reason is BootFailure.INVALID
        (problem,) = boot.problems
        assert problem.path is None
        assert "unexpectable" in problem.message
        assert problem.hint == UNPARSEABLE_CONFIG_HINT


# ============================================================
# 语法错的文件必须能经产品修复
# ============================================================


class TestUnparseableFileRepair:
    def test_save_repairs_an_unparseable_file(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """语法错 → 降级启动 → ``set`` 一份合法文档 → 写盘 + ``.bak`` 留坏文件 + 转正常模式。"""
        path = _wing_home(tmp_path, monkeypatch, SYNTAX_ERROR_YAML)
        server = _server(SYNTAX_ERROR_YAML, tmp_path, monkeypatch)
        broken_bytes = path.read_bytes()

        with _client(server) as tc:
            status = tc.get("/api/settings/status").json()
            assert status["valid"] is False
            assert status["setup_mode"] is True
            # 指纹仍然算（= 坏文件字节的 sha256，不是 "absent"）：乐观并发不因文件坏了而失效。
            assert status["fingerprint"] == hashlib.sha256(broken_bytes).hexdigest()

            # 旧基线 → 409，文件一字节不动。
            conflict = tc.post(
                "/api/settings/set",
                json={"base": "0" * 64, "document": GOOD_DOCUMENT},
            )
            assert conflict.status_code == 409
            assert path.read_bytes() == broken_bytes

            resp = tc.post(
                "/api/settings/set",
                json={"base": status["fingerprint"], "document": GOOD_DOCUMENT},
            )
            assert resp.status_code == 200, resp.text
            body = resp.json()
            assert body["ok"] is True, body
            assert body["setup_mode_exited"] is True, body
            # 密钥无法保留是必然（文件读不出来）——回执**显式**告知。
            assert body["warnings"] == [
                "原配置文件无法解析，其中的密钥无法保留，请重新填写"
            ], body

            # `.bak` 里就是那个坏文件（逐字；atomic_write_bytes 复制字节）。
            backup = path.with_name("config.yaml.bak")
            assert backup.read_bytes() == broken_bytes

            # 盘上已是合法配置；网关已转入正常模式（同进程）。
            written = yaml.safe_load(path.read_text(encoding="utf-8"))
            assert written["providers"][0]["name"] == "p"
            assert server.in_setup_mode is False
            assert tc.post("/api/session/create", json={}).status_code == 200

    def test_null_secret_on_an_unparseable_file_reports_missing_required(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """坏文件上的 ``api_key: null`` 无法「保留」⇒ 明确报必填缺失（而不是静默清空）。"""
        path = _wing_home(tmp_path, monkeypatch, SYNTAX_ERROR_YAML)
        server = _server(SYNTAX_ERROR_YAML, tmp_path, monkeypatch)
        broken_bytes = path.read_bytes()
        document = {
            "providers": [
                {
                    "name": "p",
                    "base_url": "http://127.0.0.1:1/v1",
                    "api_key": None,  # 面板在「保留」语义下发的就是 null
                    "models": [{"name": "m"}],
                }
            ],
            "agents": [{"name": "default", "model": "m"}],
        }

        with _client(server) as tc:
            body = tc.post(
                "/api/settings/set", json={"base": None, "document": document}
            ).json()
            assert body["ok"] is False
            assert body["warnings"], body
            paths = {p["path"]: p["kind"] for p in body["problems"]}
            assert paths.get("providers[0].api_key") == "missing_required", body
            assert path.read_bytes() == broken_bytes  # 校验失败：一个字节都不写

    def test_parse_error_problem_still_reports_the_line_number(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """修好之后 problems 清空；修好之前 status 给的是带行号的 parse 问题（不伪装成字段错误）。

        文案来自 ``ConfigDocumentError.as_problem``（逐字未改）：PyYAML 自己的
        多行文本，其中 ``line 3, column 4`` 就是用户定位坏行所需的行号（boot 侧另有一条
        中文的「第 N 行，第 M 列」形态，两者指向同一行）。
        """
        _wing_home(tmp_path, monkeypatch, SYNTAX_ERROR_YAML)
        server = _server(SYNTAX_ERROR_YAML, tmp_path, monkeypatch)
        with _client(server) as tc:
            status = tc.get("/api/settings/status").json()
            (problem,) = status["problems"]
            assert problem["path"] is None
            assert problem["kind"] == "invalid_value"
            assert "line 3, column 4" in problem["message"]


# ============================================================
# 不再静默降级；setup_mode / valid 自洽
# ============================================================


class TestModeReporting:
    def test_setup_mode_is_reported_truthfully(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """降级期 ``get`` / ``status`` 的 ``setup_mode`` 都是真值 true。"""
        server = _server(INVALID_YAML, tmp_path, monkeypatch)
        with _client(server) as tc:
            assert tc.get("/api/settings/get").json()["setup_mode"] is True
            assert tc.get("/api/settings/status").json()["setup_mode"] is True
            # 转入正常模式后都是 false（同一进程）。
            tc.post("/api/settings/set", json={"base": None, "document": GOOD_DOCUMENT})
            assert tc.get("/api/settings/get").json()["setup_mode"] is False
            assert tc.get("/api/settings/status").json()["setup_mode"] is False

    def test_startup_transition_failure_is_not_silent(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """配置合法但运行时装不上 ⇒ 非空 boot_reason + problems + valid=false。"""
        _wing_home(tmp_path, monkeypatch, VALID_YAML)
        from wing.gateway.server import GatewayServer

        with patch(
            "wing.gateway.server.setup_logger",
            side_effect=OSError("logs dir is read-only"),
        ):
            server = GatewayServer()

        assert server.in_setup_mode is True
        assert server.boot_reason is BootFailure.INVALID  # 不是 None
        (problem,) = server.setup_problems
        assert problem.path is None
        assert "配置合法但运行时装配失败" in problem.message
        assert "logs dir is read-only" in problem.message

        with _client(server) as tc:
            status = tc.get("/api/settings/status").json()
            # 自洽铁律：不允许 valid=true 且 setup_mode=true。
            assert not (status["valid"] and status["setup_mode"])
            assert status["valid"] is False
            assert status["setup_mode"] is True
            refusal = tc.post("/api/session/create", json={}).json()
            assert (
                "配置合法但运行时装配失败" in refusal["detail"]
            )  # 不再说「共 0 条问题」


# ============================================================
# CLI 降级横幅（A4）：两条降级路径都要在终端看得见，且只打一次
# ============================================================


class TestCliDegradedBanner:
    """``cli.main()`` 的横幅条件从 ``not boot.ok`` 改成 ``server.in_setup_mode``。

    覆盖的是「配置合法但运行时装配失败」（boot.ok=True）这条最显眼的漏网通道：
    信息本来只在 ERROR 日志与 503 detail 里，终端只看到「🚀 Gateway 启动于 …」。
    """

    def _run_main(self, monkeypatch: pytest.MonkeyPatch) -> None:
        """跑 ``cli.main()``（``start`` 打桩成 no-op，避免真起 uvicorn）。"""
        started: dict[str, object] = {}
        monkeypatch.setattr(sys, "argv", ["wing-gateway"])
        from wing.gateway import cli

        monkeypatch.setattr(
            cli.GatewayServer,
            "start",
            lambda self: started.update(host=self.host, port=self.port),
        )
        cli.main()
        assert started, "server.start() 没有被调用"

    def test_boot_failure_prints_the_banner_exactly_once(
        self,
        tmp_path: Path,
        monkeypatch: pytest.MonkeyPatch,
        capsys: pytest.CaptureFixture[str],
    ):
        _wing_home(tmp_path, monkeypatch, INVALID_YAML)
        self._run_main(monkeypatch)
        out = capsys.readouterr().out
        assert out.count("⚠ 配置不可用") == 1  # 移位置后不许打两遍
        assert "providers[0].models" in out
        assert "wing config doctor" in out

    def test_assembly_failure_prints_the_banner(
        self,
        tmp_path: Path,
        monkeypatch: pytest.MonkeyPatch,
        capsys: pytest.CaptureFixture[str],
    ):
        """boot.ok=True 但 ``_enter_operational`` 失败 → 横幅 + 装配失败的 problem 明细。"""
        _wing_home(tmp_path, monkeypatch, VALID_YAML)
        with patch(
            "wing.gateway.server.setup_logger",
            side_effect=OSError("logs dir is read-only"),
        ):
            self._run_main(monkeypatch)
        out = capsys.readouterr().out
        assert out.count("⚠ 配置不可用") == 1
        assert "（invalid）" in out  # boot_reason 非 None
        assert "配置合法但运行时装配失败" in out
        assert "logs dir is read-only" in out
