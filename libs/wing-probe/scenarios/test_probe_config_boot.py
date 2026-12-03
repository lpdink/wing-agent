"""启动读取与系统热重载的**失败面**：坏配置不让进程消失，也不让用户看不到原因。

本文件补 ``config/boot.py``（启动读取）、``config/loader.py``（模板自举 / 空文件 /
非法配置）与 ``system.reload_system``（逐项 ok 与「config 失败即中止」）的外部可观测
契约。三条判断都在回执/状态里，不在日志里：

1. ``POST /api/system/reload`` 遇到坏配置 ⇒ 只回一项 ``config.yaml``（ok=false +
   可读 detail），后续项**不再尝试**；缺文件时顺带把默认模板写出来（首启的同一份
   模板：文件头 + ``providers: []`` / ``agents: []``）；
2. 文件**合法**但运行期装不上（hook glob 无法展开）⇒ 降级启动且**不静默**：
   ``status.valid=false`` + 一条指名的 ``path=None`` 问题；修好后就地进入正常模式；
3. 进入正常模式的第 ⑥ 步（auth 锁死告警）与 provider 重建失败的逐项明细；
4. ``gateway`` 段的形态坏掉（段不是映射 / host 空 / port 越界）时，启动仍落在
   ``-p`` 指定的端口上（endpoint 回落声明默认值，与 Rust 侧 ``serde(default)`` 同口径）。
"""

from __future__ import annotations

import pytest

from wing_probe import DriverHttp, Probe

BOOT_MODEL = "probe/config-boot"

#: 热重载的六项（名字与顺序是对外契约，``system.reload_system`` 的步骤序）。
RELOAD_ITEMS = [
    "config.yaml",
    "hooks",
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


#: 合法配置 + 一个**展开不了**的 hook glob（运行期装配失败，不是配置错误）。
ASSEMBLY_FAILURE_CONFIG = """\
providers:
  - name: probe
    base_url: http://127.0.0.1:1/v1
    api_key: probe-key
    models: [{name: probe/config-boot}]
agents:
  - name: default
    model: probe/config-boot
hooks: ["~probe-no-such-user/hooks/*.py"]
"""


@pytest.mark.probe_env(models=[BOOT_MODEL])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_reload_reports_each_broken_config_shape_and_stops(probe: Probe) -> None:
    """缺失 / 空 / 非法 / 读不出：每种都只回 config.yaml 一项，恢复后六项全 ok。"""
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

    # ③ 能解析但校验不过：detail 带上 pydantic 原文（面板可读）。
    config_path.write_text("providers: []\nagents: []\n", encoding="utf-8")
    items = await reload_items()
    assert items[0]["ok"] is False, items
    assert items[0]["detail"].startswith("Invalid config:"), items

    # ④ 读不出来（config.yaml 是个目录）：不是 ValueError，是 OSError —— 同样被逐项捕获。
    config_path.unlink()
    config_path.mkdir()
    items = await reload_items()
    assert [item["name"] for item in items] == ["config.yaml"], items
    assert "Is a directory" in items[0]["detail"], items

    # ⑤ 恢复原文件：六项逐项 ok（reload 是幂等的，失败没有留下副作用）。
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
        # 失败的那一步必须指名报出：问题清单非空、path=None（文档级）、文案带原因。
        assert status["problems"], status
        assert status["problems"][0]["path"] is None, status["problems"]
        assert any(
            "home directory" in problem["message"] or "hook" in problem["message"]
            for problem in status["problems"]
        ), status["problems"]

        # 修好 hook glob ⇒ 就地进入正常模式；回执里的 auth 项带出锁死告警。
        locked = _document(probe, gateway={"auth": {"enabled": True, "keys": []}})
        receipt = await http.request(
            "POST",
            "/api/settings/set",
            body={"base": status["fingerprint"], "document": locked},
        )
        assert receipt["ok"] is True, receipt
        assert receipt["setup_mode_exited"] is True, receipt
        steps = {item["name"]: item for item in receipt["reload"]["results"]}
        assert list(steps) == SETUP_ITEMS, receipt["reload"]
        assert (
            steps["auth"]["detail"] and "keys list is empty" in steps["auth"]["detail"]
        )
    finally:
        await http.close()


#: ``gateway`` 段整体不是映射（endpoint 回落声明默认值）。
GATEWAY_SCALAR_CONFIG = """\
providers:
  - name: probe
    base_url: http://127.0.0.1:1/v1
    api_key: probe-key
    models: [{name: probe/config-boot}]
agents:
  - name: default
    model: probe/config-boot
gateway: 5
"""

#: ``gateway.host`` 不是可用字符串（空串）。
GATEWAY_EMPTY_HOST_CONFIG = GATEWAY_SCALAR_CONFIG.replace(
    "gateway: 5", 'gateway:\n  host: ""'
)

#: ``gateway.port`` 越界（整段回落默认值）。
GATEWAY_BAD_PORT_CONFIG = GATEWAY_SCALAR_CONFIG.replace(
    "gateway: 5", "gateway:\n  host: 127.0.0.1\n  port: -1"
)


@pytest.mark.probe_env(connect=False, config_text=GATEWAY_SCALAR_CONFIG)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_gateway_section_that_is_not_a_mapping_still_boots(
    probe: Probe,
) -> None:
    """``gateway`` 段不是映射 ⇒ endpoint 回落默认值，降级启动仍落在 ``-p`` 端口上。"""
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
async def test_empty_gateway_host_still_boots(probe: Probe) -> None:
    """``gateway.host`` 空串：endpoint 回落默认值（boot 侧不读它），配置本身合法。"""
    http = _setup_http(probe)
    try:
        assert (await http.health())["status"] == "ok"
        status = await http.request("GET", "/api/settings/status")
        # 空串是合法声明（pydantic 放行）——boot 的 endpoint 回落与配置校验是两件事。
        assert status["setup_mode"] is False, status
        assert status["valid"] is True, status["problems"]
    finally:
        await http.close()


@pytest.mark.probe_env(connect=False, config_text=GATEWAY_BAD_PORT_CONFIG)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_out_of_range_gateway_port_still_boots(probe: Probe) -> None:
    """``gateway.port`` 越界：endpoint 回落（不因端口段坏掉而连不上 ``-p`` 端口）。"""
    http = _setup_http(probe)
    try:
        assert (await http.health())["status"] == "ok"
        status = await http.request("GET", "/api/settings/status")
        # 端口段越界不参与配置校验（声明层没有上下界），但 boot 的 endpoint 已回落，
        # 因此降级/正常两条路径都不会把网关绑到一个无效端口上。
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
    # 文件已写（失败不回滚）：磁盘上就是这份坏 endpoint。
    assert "base_url: ':::'" in probe.env.config_path.read_text(
        encoding="utf-8"
    ) or 'base_url: ":::"' in probe.env.config_path.read_text(encoding="utf-8")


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

    # ① hook glob 无法展开（`~user` 不存在）：hooks 项 ok=false + 明细，别的项照常。
    receipt = await save(hooks=["~probe-no-such-user/*.py"])
    assert receipt["ok"] is True, receipt
    items = {item["name"]: item for item in receipt["reload"]["results"]}
    assert list(items) == RELOAD_ITEMS, receipt["reload"]
    assert items["hooks"]["ok"] is False, items
    assert "home directory" in items["hooks"]["detail"], items["hooks"]
    assert all(items[name]["ok"] for name in RELOAD_ITEMS if name != "hooks"), items

    # ② prompt 命令的 glob 同样无法展开：失败项换成它，hooks 已修好。
    receipt = await save(hooks=[], commands={"paths": ["~probe-no-such-user/*.md"]})
    assert receipt["ok"] is True, receipt
    items = {item["name"]: item for item in receipt["reload"]["results"]}
    assert items["prompt commands"]["ok"] is False, items
    assert items["hooks"]["ok"] is True, items

    # ③ 全修好：六项全 ok。
    receipt = await save(hooks=[], commands={"paths": []})
    assert receipt["ok"] is True, receipt
    assert [(item["name"], item["ok"]) for item in receipt["reload"]["results"]] == [
        (name, True) for name in RELOAD_ITEMS
    ], receipt["reload"]


@pytest.mark.probe_env(connect=False, config_text=ASSEMBLY_FAILURE_CONFIG)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_setup_exit_stops_at_the_first_failing_step(probe: Probe) -> None:
    """进入正常模式逐步推进：任一步失败就停在 setup mode，明细只到失败那一项。"""
    http = _setup_http(probe)
    try:
        # hooks 修好、但 prompt 命令的 glob 展开不了 ⇒ 停在第 ③ 步。
        document = _document(
            probe, hooks=[], commands={"paths": ["~probe-no-such-user/*.md"]}
        )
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

        # 再修好 prompt 命令 ⇒ 打完六步、就地进入正常模式。
        fixed = _document(probe, hooks=[], commands={"paths": []})
        receipt = await http.request(
            "POST",
            "/api/settings/set",
            body={"base": still["fingerprint"], "document": fixed},
        )
        assert receipt["setup_mode_exited"] is True, receipt
        assert [item["name"] for item in receipt["reload"]["results"]] == SETUP_ITEMS
        assert (await http.request("GET", "/api/settings/status"))["valid"] is True
    finally:
        await http.close()
