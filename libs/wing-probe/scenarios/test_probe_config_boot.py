"""启动读取与系统热重载的**失败面**：坏配置不让进程消失，也不让用户看不到原因。

本文件通过回执与状态检查以下行为。

1. ``POST /api/system/reload`` 遇到坏配置 ⇒ 只回一项 ``config.yaml``（ok=false +
   可读 detail），后续项**不再尝试**；缺文件时顺带把默认模板写出来（首启的同一份
   模板：文件头 + ``providers: []`` / ``agents: []``）；
2. 文件**合法**但运行期装不上（命令 glob 无法展开）⇒ 降级启动且**不静默**：
   ``status.valid=false`` + 一条指名的 ``path=None`` 问题；修好后就地进入正常模式；
3. 进入正常模式的第 ⑥ 步（auth 锁死告警）与 provider 重建失败的逐项明细；
4. ``gateway`` 段的形态坏掉（段不是映射 / host 空串 / port 越界）时进程照样起来、
   ``/api/health`` 照样 200：前一种是配置非法（降级启动），后两种在声明层合法
   （没有上下界）。**注意**：probe 恒定以 ``-p <port>`` 启动网关（从不传 ``-H``），
   CLI 参数优先于配置，所以这里只验证坏 ``gateway`` 段不妨碍启动。
"""

from __future__ import annotations

import hashlib
import uuid

import pytest
import yaml

from wing_probe import DriverHttp, Probe

BOOT_MODEL = "probe/config-boot"

#: 保证不存在的用户名（`~user` 展开失败是 deterministic 的装配失败源）。
NO_SUCH_USER = f"probe-no-such-user-{uuid.uuid4().hex[:8]}"
UNEXPANDABLE_COMMAND_GLOB = f"~{NO_SUCH_USER}/*.md"

#: 热重载的五项（名字与顺序是对外契约）。
RELOAD_ITEMS = [
    "config.yaml",
    "prompt commands",
    "provider",
    "skills & rules",
    "log level",
]

#: 「进入正常模式」的六步（与热重载**不是**同一份列表）。
SETUP_ITEMS = [
    "config.yaml",
    "log level",
    "prompt commands",
    "runtime",
    "background jobs",
    "auth",
]


def _document(probe: Probe, **overrides: object) -> dict:
    """最小合法文档（可覆盖顶层键）。"""
    document: dict = {
        "providers": [
            {
                "name": "probe",
                "base_url": probe.env.provider.base_url,
                "api_key": "probe-key",
                "models": [{"name": BOOT_MODEL}],
            }
        ],
        "agents": [{"name": "default", "model": BOOT_MODEL, "default": True}],
    }
    document.update(overrides)
    return document


def _setup_http(probe: Probe) -> DriverHttp:
    return DriverHttp(probe.env.gateway_url, started_at=probe.env.started_at)


#: 合法配置中的命令 glob 在运行期展开失败。
ASSEMBLY_FAILURE_CONFIG = f"""\
providers:
  - name: probe
    base_url: http://127.0.0.1:1/v1
    api_key: probe-key
    models: [{{name: {BOOT_MODEL}}}]
agents:
  - name: default
    model: {BOOT_MODEL}
commands:
  paths: ["{UNEXPANDABLE_COMMAND_GLOB}"]
"""


_INITIAL_CONFIG = f"""\
fleet: {{enabled: false}}
providers:
  - name: probe
    base_url: http://127.0.0.1:1/v1
    api_key: probe-key
    models: [{{name: {BOOT_MODEL}}}]
agents: [{{name: default, model: {BOOT_MODEL}}}]
"""


@pytest.mark.probe_env(connect=False, config_text=_INITIAL_CONFIG)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_initial_template_tracks_original_bytes_across_restart(
    probe: Probe,
) -> None:
    """Only an untouched gateway template may enter first-run setup."""
    path = probe.env.config_path
    http = _setup_http(probe)
    try:
        configured = await http.request("GET", "/api/settings/get")
        assert configured["initial_template"] is False
        path.unlink()
        assert not (await http.request("POST", "/api/system/reload"))["ok"]
        template = path.read_bytes()
        generated = await http.request("GET", "/api/settings/get")
        assert generated["initial_template"] is True
        assert generated["fingerprint"] == hashlib.sha256(template).hexdigest()
    finally:
        await http.close()

    # Probe rewrites config_text on restart. Use the exact output of the real generator.
    probe.env.config_text = template.decode()
    await probe.env.restart_gateway()
    http = _setup_http(probe)
    try:
        before = await http.request("GET", "/api/settings/get")
        assert before["initial_template"] is True and before["setup_mode"] is True
        assert before["fingerprint"] == generated["fingerprint"]
        for raw in (
            template + b"# profile\n",
            template + b"team: sandbox\n",
            b"providers: []\nagents: []\n",
        ):
            path.write_bytes(raw)
            view = await http.request("GET", "/api/settings/get")
            assert view["initial_template"] is False
            assert view["fingerprint"] == hashlib.sha256(raw).hexdigest()
            assert view["values"] == before["values"]
            assert view["problems"] == before["problems"]
            assert path.read_bytes() == raw

        path.unlink()
        path.mkdir()
        unreadable = await http.request("GET", "/api/settings/get")
        assert unreadable["initial_template"] is False and unreadable["problems"]
        path.rmdir()
        path.write_bytes(template)
        document = _document(
            probe,
            commands={"paths": [UNEXPANDABLE_COMMAND_GLOB]},
            fleet={"enabled": False},
        )
        receipt = await http.request(
            "POST",
            "/api/settings/set",
            body={"document": document, "base": before["fingerprint"]},
        )
        assert receipt["ok"] is True and receipt["setup_mode_exited"] is False
        assert receipt["reload"]["results"][-1]["name"] == "prompt commands"
        assert receipt["reload"]["ok"] is False
        saved = await http.request("GET", "/api/settings/get")
        assert saved["initial_template"] is False and saved["setup_mode"] is True
        assert saved["fingerprint"] == receipt["fingerprint"]
        assert path.with_suffix(".yaml.bak").read_bytes() == template
    finally:
        await http.close()


@pytest.mark.probe_env(models=[BOOT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_reload_reports_each_broken_config_shape_and_stops(probe: Probe) -> None:
    """缺失 / 空 / 非法 / 读不出：每种都只回 config.yaml 一项，恢复后五项全 ok。"""
    http = probe.driver_required.http
    config_path = probe.env.config_path
    original = config_path.read_bytes()

    async def reload_items() -> list[dict]:
        reply = await http.request("POST", "/api/system/reload")
        return reply["results"]

    # ① 文件缺失：顺手把默认模板写出来（首启模板 = 声明 → catalog → emitter）。
    config_path.unlink()
    items = await reload_items()
    assert [item["name"] for item in items] == ["config.yaml"], items
    assert items[0]["ok"] is False, items
    assert "Config file not found, created template" in items[0]["detail"], items
    template = config_path.read_text(encoding="utf-8")
    assert template.startswith("# wing-agent configuration"), template[:80]
    assert "providers: []" in template and "agents: []" in template, template
    # 模板是"可发现但不可用"的：天然的 problem（设置向导据此指路）。
    assert "# ── Providers" in template, template

    # ② 空文件：与"没写"不同的错误（空配置不是缺失）。
    config_path.write_text("", encoding="utf-8")
    items = await reload_items()
    assert [item["name"] for item in items] == ["config.yaml"], items
    assert "Config file is empty" in items[0]["detail"], items

    # ③ 能解析但校验不过：detail 带上校验错误（面板可读）。
    config_path.write_text("providers: []\nagents: []\n", encoding="utf-8")
    items = await reload_items()
    assert items[0]["ok"] is False, items
    assert items[0]["detail"].startswith("Invalid config:"), items

    # ④ 读不出来（config.yaml 是个目录）：同样被逐项捕获。
    config_path.unlink()
    config_path.mkdir()
    items = await reload_items()
    assert [item["name"] for item in items] == ["config.yaml"], items
    # 失败归因到**那一份文件**（detail 里出现它的绝对路径）即可；`OSError` 的
    # strerror 用的是平台/locale 文案，不是产品契约。
    assert str(config_path) in items[0]["detail"], items

    # ⑤ 恢复原文件：五项逐项 ok（reload 是幂等的，失败没有留下副作用）。
    config_path.rmdir()
    config_path.write_bytes(original)
    items = await reload_items()
    assert [(item["name"], item["ok"]) for item in items] == [
        (name, True) for name in RELOAD_ITEMS
    ], items


@pytest.mark.probe_env(connect=False, config_text=ASSEMBLY_FAILURE_CONFIG)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_assembly_failure_degrades_with_a_named_problem(probe: Probe) -> None:
    """文件合法但运行时装不上 ⇒ 降级 + 指名问题（不是「0 条问题」的 503）。"""
    http = _setup_http(probe)
    try:
        assert (await http.health())["status"] == "ok"
        status = await http.request("GET", "/api/settings/status")
        assert status["setup_mode"] is True
        assert status["valid"] is False
        # 合法配置的装配错误要指明失败步骤，路径为空。
        assert status["problems"], status
        message = status["problems"][0]["message"]
        assert status["problems"][0]["path"] is None, status["problems"]
        assert "prompt commands:" in message, message

        # 修好命令 glob ⇒ 就地进入正常模式；回执里的 auth 项带出锁死告警。
        locked = _document(probe, gateway={"auth": {"enabled": True, "keys": []}})
        receipt = await http.request(
            "POST",
            "/api/settings/set",
            body={"base": status["fingerprint"], "document": locked},
        )
        assert receipt["ok"] is True, receipt
        assert receipt["setup_mode_exited"] is True, receipt
        steps = {item["name"]: item for item in receipt["reload"]["results"]}
        # 六步名字序的权威钉点是 test_settings_setup_mode.py；这里用它表达"打完六步"。
        assert [item["name"] for item in receipt["reload"]["results"]] == SETUP_ITEMS
        assert (
            steps["auth"]["detail"] and "keys list is empty" in steps["auth"]["detail"]
        )
    finally:
        await http.close()


_GATEWAY_SECTION_CONFIG = f"""\
providers:
  - name: probe
    base_url: http://127.0.0.1:1/v1
    api_key: probe-key
    models: [{{name: {BOOT_MODEL}}}]
agents:
  - name: default
    model: {BOOT_MODEL}
@GATEWAY@
"""


def _config_with_gateway(section: str) -> str:
    return _GATEWAY_SECTION_CONFIG.replace("@GATEWAY@", section)


#: ``gateway`` 段整体不是映射 ⇒ 配置非法（降级启动）。
GATEWAY_SCALAR_CONFIG = _config_with_gateway("gateway: 5")

#: ``gateway.host`` 空串 ⇒ 声明层合法（降级启动不该发生）。
GATEWAY_EMPTY_HOST_CONFIG = _config_with_gateway('gateway:\n  host: ""')

#: ``gateway.port`` 越界 ⇒ 声明层没有上下界，同样合法。
GATEWAY_BAD_PORT_CONFIG = _config_with_gateway(
    "gateway:\n  host: 127.0.0.1\n  port: -1"
)


@pytest.mark.probe_env(connect=False, config_text=GATEWAY_SCALAR_CONFIG)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_gateway_section_that_is_not_a_mapping_degrades(
    probe: Probe,
) -> None:
    """``gateway`` 段不是映射 ⇒ 配置非法 + 降级启动（health 照常，问题指到 gateway）。"""
    http = _setup_http(probe)
    try:
        assert (await http.health())["status"] == "ok"
        status = await http.request("GET", "/api/settings/status")
        assert status["setup_mode"] is True
        assert status["valid"] is False
        assert ("gateway", "invalid_value") in {
            (problem["path"], problem["kind"]) for problem in status["problems"]
        }, status["problems"]
    finally:
        await http.close()


@pytest.mark.probe_env(connect=False, config_text=GATEWAY_EMPTY_HOST_CONFIG)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_empty_gateway_host_is_still_a_valid_config(probe: Probe) -> None:
    """``gateway.host`` 空串在声明层合法 ⇒ 不降级（endpoint 回落本身不可观测）。"""
    http = _setup_http(probe)
    try:
        assert (await http.health())["status"] == "ok"
        status = await http.request("GET", "/api/settings/status")
        # 空串是合法声明——boot 的 endpoint 回落与配置校验是两件事。
        assert status["setup_mode"] is False, status
        assert status["valid"] is True, status["problems"]
    finally:
        await http.close()


@pytest.mark.probe_env(connect=False, config_text=GATEWAY_BAD_PORT_CONFIG)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_out_of_range_gateway_port_is_still_a_valid_config(probe: Probe) -> None:
    """``gateway.port`` 越界在声明层合法 ⇒ 不降级（端口由 ``-p`` 决定，不读配置）。"""
    http = _setup_http(probe)
    try:
        assert (await http.health())["status"] == "ok"
        status = await http.request("GET", "/api/settings/status")
        # 端口段越界不参与配置校验（声明层没有上下界）——空 host 那条同理。
        assert status["setup_mode"] is False, status
        assert status["valid"] is True, status["problems"]
    finally:
        await http.close()


@pytest.mark.probe_env(models=[BOOT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_reload_provider_failure_is_reported_without_rollback(
    probe: Probe,
) -> None:
    """provider 重建失败 ⇒ 该项 ok=false + 明细，文件照常写入（不回滚）。"""
    http = probe.driver_required.http
    current = await http.request("GET", "/api/settings/get")
    document = current["values"]
    document["providers"][0]["base_url"] = ":::"
    receipt = await http.request(
        "POST",
        "/api/settings/set",
        body={"base": current["fingerprint"], "document": document},
    )
    assert receipt["ok"] is True, receipt
    items = {item["name"]: item for item in receipt["reload"]["results"]}
    assert items["provider"]["ok"] is False, receipt["reload"]
    assert items["provider"]["detail"], items["provider"]
    # 文件已写（失败不回滚）：磁盘上就是这份坏 endpoint（按 YAML 读回，不猜引号形态）。
    saved = yaml.safe_load(probe.env.config_path.read_text(encoding="utf-8"))
    assert saved["providers"][0]["base_url"] == ":::", saved["providers"][0]


@pytest.mark.probe_env(models=[BOOT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_each_reload_step_failure_is_reported_per_item(probe: Probe) -> None:
    """单个步骤失败只影响它自己：其余项照常跑（与 config 失败即中止不同）。"""
    http = probe.driver_required.http

    async def save(**overrides: object) -> dict:
        current = await http.request("GET", "/api/settings/get")
        document = current["values"]
        document.update(overrides)
        return await http.request(
            "POST",
            "/api/settings/set",
            body={"base": current["fingerprint"], "document": document},
        )

    command = probe.env.root / "review.md"
    command.write_text(
        "---\nname: review\naliases: [rv]\n---\nReview it.\n", encoding="utf-8"
    )
    # ① 命令可用但 provider 重建失败，其他步骤仍要生效。
    view = await http.request("GET", "/api/settings/get")
    providers = view["values"]["providers"]
    endpoint = providers[0]["base_url"]
    providers[0]["base_url"] = ":::"
    receipt = await save(providers=providers, commands={"paths": [str(command)]})
    assert receipt["ok"] is True and receipt["reload"]["ok"] is False, receipt
    items = receipt["reload"]["results"]
    assert [(item["name"], item["ok"]) for item in items] == [
        (name, name != "provider") for name in RELOAD_ITEMS
    ], items
    assert next(item["detail"] for item in items if item["name"] == "provider")
    listed = await http.request("GET", "/api/commands")
    assert [(cmd["name"], cmd["aliases"]) for cmd in listed["commands"]] == [
        ("review", ["rv"])
    ]

    # ② 修好 provider，但命令 glob 展开失败，旧命令应被移除。
    providers[0]["base_url"] = endpoint
    receipt = await save(
        providers=providers, commands={"paths": [UNEXPANDABLE_COMMAND_GLOB]}
    )
    assert receipt["ok"] is True and receipt["reload"]["ok"] is False, receipt
    items = receipt["reload"]["results"]
    assert [(item["name"], item["ok"]) for item in items] == [
        (name, name != "prompt commands") for name in RELOAD_ITEMS
    ], items
    assert next(item["detail"] for item in items if item["name"] == "prompt commands")
    listed = await http.request("GET", "/api/commands")
    assert listed["commands"] == [], listed

    # ③ 全修好：执行到末项且每项都 ok（名字序的权威钉点在 test_system_reload.py）。
    receipt = await save(commands={"paths": []})
    assert receipt["ok"] is True, receipt
    assert all(item["ok"] for item in receipt["reload"]["results"]), receipt["reload"]
    assert receipt["reload"]["results"][-1]["name"] == RELOAD_ITEMS[-1], receipt[
        "reload"
    ]


@pytest.mark.probe_env(connect=False, config_text=ASSEMBLY_FAILURE_CONFIG)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_setup_exit_stops_at_the_first_failing_step(probe: Probe) -> None:
    """进入正常模式逐步推进：任一步失败就停在 setup mode，明细只到失败那一项。"""
    http = _setup_http(probe)
    try:
        # 命令 glob 仍然展开不了 ⇒ 停在第 ③ 步。
        document = _document(probe, commands={"paths": [UNEXPANDABLE_COMMAND_GLOB]})
        status = await http.request("GET", "/api/settings/status")
        receipt = await http.request(
            "POST",
            "/api/settings/set",
            body={"base": status["fingerprint"], "document": document},
        )
        assert receipt["ok"] is True, receipt
        assert receipt["setup_mode_exited"] is False, receipt
        assert [
            (item["name"], item["ok"]) for item in receipt["reload"]["results"]
        ] == [
            ("config.yaml", True),
            ("log level", True),
            ("prompt commands", False),
        ], receipt["reload"]
        # 仍然是降级态（标志要到全部成功才翻转）。
        still = await http.request("GET", "/api/settings/status")
        assert still["setup_mode"] is True

        # 命令修好后，丢失启动时锁定的会话目录会使 runtime 步骤失败。
        fixed = _document(probe, commands={"paths": []})
        sessions = probe.env.sessions_path
        saved = sessions.rename(sessions.with_suffix(".saved"))
        try:
            blocked = await http.request(
                "POST",
                "/api/settings/set",
                body={"base": still["fingerprint"], "document": fixed},
            )
            assert blocked["ok"] is True and blocked["setup_mode_exited"] is False, (
                blocked
            )
            steps = blocked["reload"]["results"]
            assert [(item["name"], item["ok"]) for item in steps] == [
                ("config.yaml", True),
                ("log level", True),
                ("prompt commands", True),
                ("runtime", False),
            ], steps
            assert steps[-1]["detail"], steps
            still = await http.request("GET", "/api/settings/status")
            assert still["setup_mode"] is True
        finally:
            saved.rename(sessions)

        # 会话目录恢复后就地进入正常模式。
        receipt = await http.request(
            "POST",
            "/api/settings/set",
            body={"base": still["fingerprint"], "document": fixed},
        )
        assert receipt["setup_mode_exited"] is True, receipt
        # 六步名字序的权威钉点是 test_settings_setup_mode.py；这里用它表达"打完六步"。
        assert [item["name"] for item in receipt["reload"]["results"]] == SETUP_ITEMS
        assert (await http.request("GET", "/api/settings/status"))["valid"] is True
    finally:
        await http.close()
