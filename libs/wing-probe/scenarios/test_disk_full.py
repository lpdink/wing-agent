"""写满磁盘：写路径上的 ENOSPC 回 507 + 结构化 `error="disk_full"`。

事故（12-15 15:15–15:27，11.5 分钟）：`_save_metadata` 的 ENOSPC 没被任何处理器
接住 → Starlette 的 ServerErrorMiddleware 吐**纯文本** `500 Internal Server Error`
→ Rust 侧 `extract_api_error` 解析不出 `ErrorResponse`（`body: None`），`is_*()` 全
False → operator 只能按 5xx 的默认可重试语义 3 秒一轮空转。

三个出口各钉一次（都是真网关 + 真路由，不是单测里的 stub）：

| 失败点 | 端点 |
| --- | --- |
| `metadata.json` 的 `os.replace`（事故路径） | `POST /api/session/send` |
| `config.yaml` 的 `os.replace`（写配置） | `POST /api/settings/set` |
| `<sessions>/<sid>/` 的 `mkdir`（新会话首写） | `POST /api/session/create` |

**注入靠 hook，不是 monkeypatch**：probe 把网关当**子进程**起（`subprocess.Popen`），
pytest 进程里的 monkeypatch 到不了它。场景把 hook 文件写进 `<root>/hooks/`，
`POST /api/system/reload` 让**网关进程**自己 `spec_from_file_location` + `exec_module`
（先例：`test_agent_resolve.py` / `test_auto_compact.py` 的 `hooks=[...]` 场景）。

注入点选在 `os.replace` / `os.mkdir` 而不是 `wing.common.fs._write_atomically` 本身，
两个理由：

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

#: 建会话时用来触发 `mkdir` 满盘的那个 id——hook 只对这一个目录名下手。
_NEW_SESSION = "20260102-030405-deadbeef"

#: hook：网关进程内把「写 metadata.json / config.yaml」的 `os.replace` 与
#: 「建 `<sessions>/<_NEW_SESSION>`」的 `os.mkdir` 换成 ENOSPC。
#: 装好后写一个 marker 文件——`load_hooks` 吞异常，reload 的 `ok` 不足以证明它真跑了。
_HOOK = (
    """\
import errno
import os
from pathlib import Path

_real_replace = os.replace
_WRITTEN = {"metadata.json", "config.yaml"}


def _replace(src, dst, *args, **kwargs):
    if Path(dst).name in _WRITTEN:
        raise OSError(errno.ENOSPC, "No space left on device", str(src), None, str(dst))
    return _real_replace(src, dst, *args, **kwargs)


_real_mkdir = os.mkdir


def _mkdir(path, *args, **kwargs):
    if Path(path).name == %r:
        raise OSError(errno.ENOSPC, "No space left on device", str(path))
    return _real_mkdir(path, *args, **kwargs)


os.replace = _replace
os.mkdir = _mkdir
Path("disk-full-hook").write_text("installed", encoding="utf-8")
"""
    % _NEW_SESSION
)


def _disk_full(call: DriverHttpError, target: str) -> dict:
    """断言一次写失败是 507 `disk_full`，返回响应体。"""
    assert call.status == 507, call.call.render()
    body = call.call.response
    assert body["error"] == "disk_full", body
    # detail 点名**目标**路径（不是紧接着被 _discard_tmp 删掉的 tmp 名）+ OS 文案：
    # 调用方读到的是"哪个文件写不进去、为什么"，不是一句无信息量的 500。
    assert target in body["detail"], body
    assert "No space left on device" in body["detail"], body
    assert set(body) == {"error", "detail"}, body
    return body


@pytest.mark.probe_env(models=[MODEL], hooks=["hooks/*.py"])
@pytest.mark.asyncio
async def test_disk_full_writes_surface_as_507_disk_full(probe: Probe) -> None:
    http = probe.driver_required.http
    root = probe.env.root
    probe.register(MODEL, Turn.of(text="hello"))
    session = await probe.session(model=MODEL)
    await session.chat("first")
    session_dir = probe.env.session_dir(session.session_id)
    metadata_path = session_dir / "metadata.json"
    healthy = metadata_path.read_bytes()

    hook_dir = root / "hooks"
    hook_dir.mkdir()
    (hook_dir / "disk_full.py").write_text(_HOOK, encoding="utf-8")
    assert (await http.reload())["ok"] is True
    assert (root / "disk-full-hook").exists(), "hook 没在网关进程里跑起来"

    # 只有**写**坏了：读路径照常（info 是只读端点，不写 metadata）。
    assert await session.info(), "读端点不该被写失败拖下水"

    # ① metadata.json 的原子写（事故路径：285 次 /api/session/send 就是它）
    with pytest.raises(DriverHttpError) as send_failure:
        await http.request(
            "POST",
            "/api/session/send",
            body={"session_id": session.session_id, "content": "second"},
        )
    _disk_full(send_failure.value, str(metadata_path))

    # 失败语义与其它失败路径一致：目标原样不动、tmp 不残留（要么整体可见、要么
    # 什么都没发生）——那半批写失败没有污染盘上的 metadata。
    assert metadata_path.read_bytes() == healthy
    assert not [p.name for p in session_dir.iterdir() if ".tmp." in p.name]

    # ② config.yaml 的原子写（保存设置事务）
    config_path = probe.env.gateway_config_path()
    config_before = config_path.read_bytes()
    document = await http.request("GET", "/api/settings/get")
    with pytest.raises(DriverHttpError) as settings_failure:
        await http.request(
            "POST",
            "/api/settings/set",
            body={
                "base": document["fingerprint"],
                "document": {**document["values"], "images": {"max_bytes": 12345}},
            },
        )
    _disk_full(settings_failure.value, str(config_path))
    assert config_path.read_bytes() == config_before

    # ③ 新会话首写：建 `<sessions>/<sid>/` 本身也会满盘（原来在 try 之外）
    with pytest.raises(DriverHttpError) as create_failure:
        await http.request(
            "POST",
            "/api/session/create",
            body={"session_id": _NEW_SESSION, "agent": {"model_id": MODEL}},
        )
    _disk_full(
        create_failure.value, str(probe.env.session_dir(_NEW_SESSION) / "metadata.json")
    )

    # 计数器直读（kind 必须在 `_KINDS` 白名单里，否则 record_error 静默丢弃）：
    # ① 与 ③ 走的是 store 的写路径（② 是 config，不在 store 里）。下界而不是等值
    # ——hook 装好之后进程里**所有** metadata / config 写入都会失败，任何一次偶然
    # 落盘都会让等值断言与被测的三条端点无关地变红。
    metrics = await scrape_metrics(http)
    assert metrics.value("wing_errors_total", component="store", kind="no_space") >= 2
    # 每一次失败都是 507 不是 500：请求计数里也是新状态码。
    for route in ("/api/session/send", "/api/settings/set", "/api/session/create"):
        assert (
            metrics.value(
                "wing_http_requests_total",
                method="POST",
                route=route,
                status="507",
            )
            >= 1
        ), route
    # 事故里那条 grep 的信号没丢：翻译点打了带 errno 与目标路径的 WARNING
    # （12-15 那次的 `grep -c "No space left" = 212` 命中的就是这一行）。
    logs = probe.env.log_tail(max_lines=400)
    assert logs.count("No space left on device") >= 3, logs
    assert str(metadata_path) in logs, logs
