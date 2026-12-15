"""hook 加载失败的公开回执：坏 hook 文件不再静默消失。

``load_hooks`` 把每个失败文件的异常吞成一行 ``log.warning`` 时，reload 的 hooks
项恒 ``ok=true`` —— 坏 hook 静默没跑，用户看不见。这里钉住可见性契约：

- 坏 hook 文件（import 不存在的模块）在场 → ``POST /api/system/reload`` 的 hooks
  项 ``ok=false``、detail 点名那个文件（**绝对路径** + ``异常类名: 消息``），整体
  ``ok=false``，其余五项照常 ``ok=true``（单点失败不拖累别人）；同目录的好 hook
  **真的注册上了**（下一轮请求里带上它的标记 —— 坏文件只让自己消失）；
- 删掉坏文件再 reload → 回到全 ok（**修好能自愈**）。

另钉 setup mode 退出路径（那里没有 reload 的 hooks 逐项，项名序是对外契约）：
坏 hook 在保存回执的 ``warnings`` 里点名 —— 否则用户在设置面板「修好配置」后，
坏 hook 依旧静默失效。

hook 文件写进 ``probe.env.root/hooks/``：网关是子进程，glob 相对网关进程 cwd
（= ``env.root``）解析（``@pytest.mark.probe_env(hooks=["hooks/*.py"])``，先例
``scenarios/test_system_reload.py``）。
"""

from __future__ import annotations

import pytest

from wing_probe import DriverHttp, LoggedRequest, Probe, Turn

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
MODEL = "probe/hook-load-failure"

#: reload 响应的名字序（`runtime.reload_system` 的追加顺序 = 对外契约）。
EXPECTED_ITEMS = [
    "config.yaml",
    "hooks",
    "prompt commands",
    "provider",
    "skills & rules",
    "log level",
]

#: 好 hook：能正常加载的对照组 —— 场景断言它真的生效（请求里带 ``<good-hook/>``）。
GOOD_HOOK = "good_hook.py"
GOOD_SOURCE = '''"""probe hook：能正常加载的对照组。"""

from wing.hooks import hooks


@hooks.on("before_user_message")
def stamp(value, **context):
    return f"{value} <good-hook/>"
'''

#: 坏 hook：import 一个不存在的模块 —— 加载期 ImportError（与真实的
#: ``No module named 'wing.hook_registry'`` 走同一条失败路径）。
BAD_HOOK = "bad_hook.py"
BAD_SOURCE = "import nonexistent_pkg_xyz\n"

#: 「进入正常模式」六步的明细名字序（与 reload_system 的六项**不是**同一份）。
SETUP_RELOAD_ITEMS = [
    "config.yaml",
    "log level",
    "prompt commands",
    "runtime",
    "background jobs",
    "auth",
]

#: 故意不可用的配置（protocol 非 openai + agent 引用未命中的 model）：降级进 setup mode。
SETUP_BROKEN_CONFIG = f"""\
# probe: deliberately unusable config (setup mode)
providers:
  - name: probe
    protocol: grpc
    base_url: http://127.0.0.1:1/v1
    api_key: probe-key
    models: [{{name: {MODEL}}}]
agents:
  - name: default
    model: nope
"""


def _last_user_text(request: LoggedRequest) -> str:
    """请求里最后一条 user 消息的文本（content 可能是块数组）。"""
    messages = request.context().messages
    assert messages and messages[-1].role == "user", request.describe()
    return messages[-1].content


@pytest.mark.probe_env(models=[MODEL], hooks=["hooks/*.py"])
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_reload_reports_hook_load_failures_and_heals(probe: Probe) -> None:
    """坏 hook 让 hooks 项变红并点名文件；删掉坏文件后 reload 自愈。"""
    http = probe.driver_required.http
    hooks_dir = probe.env.root / "hooks"
    hooks_dir.mkdir(parents=True, exist_ok=True)
    (hooks_dir / GOOD_HOOK).write_text(GOOD_SOURCE, encoding="utf-8")
    broken = hooks_dir / BAD_HOOK
    broken.write_text(BAD_SOURCE, encoding="utf-8")

    failed = await http.reload()
    assert failed["ok"] is False, failed
    items = failed["results"]
    assert [item["name"] for item in items] == EXPECTED_ITEMS, items
    hooks_item = items[1]
    assert hooks_item["ok"] is False, hooks_item
    detail = hooks_item["detail"]
    assert str(broken) in detail, detail
    assert "1 个 hook 文件加载失败" in detail, detail
    assert "nonexistent_pkg_xyz" in detail, detail
    # 只有 hooks 一项红：坏文件不拖累其它步骤（reload 照常跑完）。
    assert [item["name"] for item in items if not item["ok"]] == ["hooks"], items

    # 坏文件也不拖累同目录的好 hook：它真的注册上了（这一轮请求带上它的标记）。
    probe.register(MODEL, Turn.of(text="reply"))
    session = await probe.session(model=MODEL)
    result = await session.chat("hi")
    assert result.data["subtype"] == "success", result.data
    assert _last_user_text(probe.request(MODEL, 0)) == "hi <good-hook/>"

    # 修好（删掉坏文件）→ 下一次 reload 回到全 ok。
    broken.unlink()
    healed = await http.reload()
    assert healed["ok"] is True, healed
    healed_items = healed["results"]
    assert [item["name"] for item in healed_items] == EXPECTED_ITEMS, healed_items
    assert [item["ok"] for item in healed_items] == [True] * len(EXPECTED_ITEMS), (
        healed_items
    )
    assert healed_items[1].get("detail") is None, healed_items[1]


@pytest.mark.probe_env(connect=False, config_text=SETUP_BROKEN_CONFIG)
@pytest.mark.timeout(120)
@pytest.mark.asyncio
async def test_setup_mode_exit_reports_hook_failures_in_receipt_warnings(
    probe: Probe,
) -> None:
    """setup mode 退出路径没有 hooks 逐项 —— 坏 hook 走保存回执的 warnings。

    用户在设置面板把配置修好、看到「已转入正常模式」时，这条 warning 是回执里
    唯一提到坏 hook 的地方（reload 的逐项名字序是对外契约，不能加项）。
    """
    # connect=False：setup mode 下 /ws 在 accept 之前被拒，本场景不建会话。
    assert probe.driver is None, "connect=False should leave the driver unconnected"
    http = DriverHttp(probe.env.gateway_url, started_at=probe.env.started_at)
    hooks_dir = probe.env.root / "hooks"
    hooks_dir.mkdir(parents=True, exist_ok=True)
    broken = hooks_dir / BAD_HOOK
    broken.write_text(BAD_SOURCE, encoding="utf-8")

    fixed = {
        "providers": [
            {
                "name": "probe",
                "protocol": "openai",
                "base_url": probe.env.provider.base_url,
                "api_key": "probe-key",
                "models": [{"name": MODEL}],
            }
        ],
        "agents": [
            {
                "name": "default",
                "model": MODEL,
                "default": True,
                "system_prompt": probe.env.system_prompt,
                "tools": ["Bash"],
            }
        ],
        "hooks": ["hooks/*.py"],
    }
    receipt = await http.request("POST", "/api/settings/set", body={"document": fixed})

    assert receipt["ok"] is True, receipt
    assert receipt["setup_mode_exited"] is True, receipt
    # 逐项名字序不变、仍全 ok：hooks 的失败没有变成新项。
    items = receipt["reload"]["results"]
    assert [item["name"] for item in items] == SETUP_RELOAD_ITEMS, items
    assert [item["ok"] for item in items] == [True] * len(SETUP_RELOAD_ITEMS), items
    # 但坏 hook 必须在回执里点名（warnings 贯穿到 CLI 的 ``⚠ …`` / TUI 的「N 条说明」）。
    assert any(
        "hook 文件加载失败" in warning
        and str(broken) in warning
        and "nonexistent_pkg_xyz" in warning
        for warning in receipt["warnings"]
    ), receipt["warnings"]
