"""写满磁盘：`POST /api/session/send` 回 507 + 结构化 `error="disk_full"`。

事故（12-15 15:15–15:27，11.5 分钟）：`_save_metadata` 的 ENOSPC 没被任何处理器
接住 → Starlette 的 ServerErrorMiddleware 吐**纯文本** `500 Internal Server Error`
→ Rust 侧 `extract_api_error` 解析不出 `ErrorResponse`（`body: None`），`is_*()` 全
False → operator 只能按 5xx 的默认可重试语义 3 秒一轮空转。

**注入靠 hook，不是 monkeypatch**：probe 把网关当**子进程**起（`subprocess.Popen`），
pytest 进程里的 monkeypatch 到不了它。场景把 hook 文件写进 `<root>/hooks/`，
`POST /api/system/reload` 让**网关进程**自己 `spec_from_file_location` + `exec_module`
（先例：`test_agent_resolve.py` / `test_auto_compact.py` 的 `hooks=[...]` 场景）。

注入点是 `os.replace` 而不是 `wing.common.fs._write_atomically` 本身，两个理由：

- 事故日志里的失败就是它（`[Errno 28] … metadata.json.tmp.<pid>.<tid> -> …/metadata.json`）；
- 换掉 `_write_atomically` 会**绕过**它内部的 ENOSPC 翻译，网关回的还是 500——
  那测的就不是生产那条链。
"""

from __future__ import annotations

import pytest
from _metrics_helpers import scrape_metrics

from wing_probe import DriverHttpError, Probe, Turn

#: 场景私有 model 名（剧本按 model 名路由，场景之间零共享）。
MODEL = "probe/disk-full"

#: hook：网关进程内把「写 metadata.json」的 `os.replace` 换成 ENOSPC。
#: 装好后写一个 marker 文件——`load_hooks` 吞异常，reload 的 `ok` 不足以证明它真跑了。
_HOOK = """\
import errno
import os
from pathlib import Path

_real_replace = os.replace


def _replace(src, dst, *args, **kwargs):
    if Path(dst).name == "metadata.json":
        raise OSError(errno.ENOSPC, "No space left on device", str(src), None, str(dst))
    return _real_replace(src, dst, *args, **kwargs)


os.replace = _replace
Path("disk-full-hook").write_text("installed", encoding="utf-8")
"""


@pytest.mark.probe_env(models=[MODEL], hooks=["hooks/*.py"])
@pytest.mark.asyncio
async def test_disk_full_write_surfaces_as_507_disk_full(probe: Probe) -> None:
    http = probe.driver_required.http
    root = probe.env.root
    probe.register(MODEL, Turn.of(text="hello"))
    session = await probe.session(model=MODEL)
    await session.chat("first")
    metadata_path = probe.env.session_dir(session.session_id) / "metadata.json"
    healthy = metadata_path.read_bytes()

    hook_dir = root / "hooks"
    hook_dir.mkdir()
    (hook_dir / "disk_full.py").write_text(_HOOK, encoding="utf-8")
    assert (await http.reload())["ok"] is True
    assert (root / "disk-full-hook").exists(), "hook 没在网关进程里跑起来"

    # 只有**写**坏了：读路径照常（info 是只读端点，不写 metadata）。
    assert await session.info(), "读端点不该被写失败拖下水"

    with pytest.raises(DriverHttpError) as failure:
        await http.request(
            "POST",
            "/api/session/send",
            body={"session_id": session.session_id, "content": "second"},
        )

    assert failure.value.status == 507, failure.value.call.render()
    body = failure.value.call.response
    assert body["error"] == "disk_full", body
    # detail 点名**目标**路径（不是紧接着被 _discard_tmp 删掉的 tmp 名）+ OS 文案：
    # 调用方读到的是"哪个文件写不进去、为什么"，不是一句无信息量的 500。
    assert str(metadata_path) in body["detail"], body
    assert "No space left on device" in body["detail"], body
    assert set(body) == {"error", "detail"}

    # 失败语义与其它失败路径一致：目标原样不动、tmp 不残留（要么整体可见、要么
    # 什么都没发生）——那半批写失败没有污染盘上的 metadata。
    assert metadata_path.read_bytes() == healthy
    assert not [p.name for p in metadata_path.parent.iterdir() if ".tmp." in p.name]

    # 计数器直读（kind 必须在 `_KINDS` 白名单里，否则 record_error 静默丢弃）。
    metrics = await scrape_metrics(http)
    assert metrics.value("wing_errors_total", component="store", kind="no_space") == 1
    # 这一次失败是 507 不是 500：请求计数里也是新状态码。
    assert (
        metrics.value(
            "wing_http_requests_total",
            method="POST",
            route="/api/session/send",
            status="507",
        )
        == 1
    )
