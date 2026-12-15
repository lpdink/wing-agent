"""hook 加载失败的公开回执：坏 hook 文件不再静默消失。

``load_hooks`` 把每个失败文件的异常吞成一行 ``log.warning`` 时，reload 的 hooks
项恒 ``ok=true`` —— 坏 hook 静默没跑，用户看不见。这里钉住可见性契约：

- 坏 hook 文件（import 不存在的模块）在场 → ``POST /api/system/reload`` 的 hooks
  项 ``ok=false``、detail 点名那个文件（**完整路径** + 原始异常），整体
  ``ok=false``，其余五项照常 ``ok=true``（单点失败不拖累别人）；
- 删掉坏文件再 reload → 回到全 ok（**修好能自愈**）。

hook 文件写进 ``probe.env.root/hooks/``：网关是子进程，glob 相对网关进程 cwd
（= ``env.root``）解析（``@pytest.mark.probe_env(hooks=["hooks/*.py"])``，先例
``scenarios/test_system_reload.py``）。
"""

from __future__ import annotations

import pytest

from wing_probe import Probe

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

#: 好 hook：能正常加载的对照组（证明坏文件不拖累同目录的其它文件）。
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
