# wing-sdk

`wing-sdk` 是独立的 Python 客户端，连接已启动的 Go 网关。安装 `wing-agent` 只获得原生命令。SDK 可用于外部编排和托管远程工具，不会恢复旧 Python Hook 或自动拦截内置工具。

从仓库根目录用 Python 3.12+ 在独立环境中安装或测试。

```sh
python -m pip install ./libs/wing-sdk
# 使用 SDK 自己的锁和虚拟环境运行测试
uv sync --project libs/wing-sdk --locked
uv run --project libs/wing-sdk --locked pytest libs/wing-sdk/tests
```

整个仓库的 `make test-python` 在 [Probe 项目](../wing-probe/pyproject.toml) 环境里测试 SDK 和工程脚本。`make test-probe` 另跑真实网关场景。

通过 WebSocket + HTTP 把本地函数注册为 Gateway 上的远程工具：
tool host 先建立 WS 连接（声明 `client_id`），再经 `/api/tools/register`
注册工具 schema，之后在 WS 上服务 `tool_call_request` 帧。

## 用法

### 装饰器注册

```python
import asyncio
from wing_sdk import ToolHost

host = ToolHost(client_id="my-host", gateway_url="http://127.0.0.1:32523")


@host.tool(name="Greet")
async def greet(name: str, greeting: str = "你好") -> str:
    """生成问候语。

    Args:
        name: 收件人称呼。
        greeting: 问候语开头。
    """
    return f"{greeting}，{name}！"


asyncio.run(host.run())
```

参数 schema 从函数签名（名称、类型、默认值）与 Google-style docstring
的 Args section 推断；显式 `params=[ToolParam(...)]` 可覆盖。

### 图片结果

普通工具继续返回字符串。需要图像或显式报告失败时，返回 `ToolOutput`。示例在宿主工作目录预先放好允许分享的 `screen.png`，会话选用 `camera.Capture`。

```python
import asyncio
from pathlib import Path
from wing_sdk import ToolHost, ToolImage, ToolOutput

host = ToolHost(client_id="camera")


@host.tool(name="Capture")
async def capture() -> ToolOutput:
    """返回已保存的屏幕截图。"""
    data = await asyncio.to_thread(Path("screen.png").read_bytes)
    return ToolOutput("当前屏幕", media=[ToolImage("image/png", data)])


asyncio.run(host.run())
```

`ToolImage` 接收原始 `bytes`，SDK 负责 base64 编码。`ToolOutput("未完成", media=[...], is_error=True)` 可同时报告错误和诊断图。仅传图片可省 `result`。每次最多 8 张、合计 8 MiB，单图和尺寸还受网关配置限制。每帧最多 16 MiB。图片数量、合计字节或整帧超限时，SDK 记录警告并按原 `call_id` 发送不带图的简短错误。旧网关可能忽略媒体，请使用配套版本。完整约束见[网关说明](../../gateway/README.md#远程工具的图片结果)。

网关通过 `error` 帧拒绝格式错误的回复时，`wing_sdk.host` 记录警告并继续接收调用。SDK 不会自动重发，原调用的截止时间不变。

有权查看会话的客户端可通过 `await client.get_session(session_id)` 读取 `messages`。工具记录中 `media` 按出现顺序列出引用，`await client.read_media(session_id, ref["id"])` 返回原始字节，读取上限 16 MiB。仅持 `tool_runtime` 密钥的宿主没有会话读取权限。

### 标准工具

SDK 提供六个与网关内置工具同名的标准工具（Bash/Read/Write/Edit/Glob/Grep），
绑定 workspace 一键注册：

```python
import asyncio
from wing_sdk import ToolHost
from wing_sdk.tools import register_standard_tools

host = ToolHost(client_id="my-host")
register_standard_tools(host, workspace="/path/to/workdir")
asyncio.run(host.run())
```

SDK 的远程 `Read` 读取文本。需要让视觉模型查看网关上的图片时，在会话的工具列表中选择内置 `Read`。
图片摘要见 `tool_call_result.tool_result`，引用见 `tool_media`，读回历史时在工具消息的 `media` 中。

路径类工具（Read/Write/Edit/Glob/Grep）受 workspace 约束（realpath 校验，
拒绝逃逸）；**这不是安全边界**——Bash 工具不受限，可访问宿主任意资源。
远程工具没有内置 Bash 的逐次审批路径，只应连接受信任的 Gateway，并在工具宿主自行实施授权和隔离。

### WebSocket 单轮工具

`wing_sdk.scoped` 供持有用户 WebSocket 的客户端使用。按[网关单轮工具协议](../../gateway/README.md#websocket-单轮工具)声明 `client_id`、订阅会话，并在原连接上发送用户消息。开启鉴权时需 `admin`。下例在一条已连接的 `ws` 上发送工具声明。

```python
import json
from wing_sdk.scoped import ScopedToolSpec


async def prompt(ws, session_id, request_id):
    spec = ScopedToolSpec("queue_status", {"type": "object", "properties": {}})
    body = {
        "session_id": session_id,
        "request_id": request_id,
        "content": "查询队列",
        "scoped_tools": [spec.to_dict()],
    }
    await ws.send(json.dumps(body))
```

对收到的 JSON 对象调用 `wing_sdk.scoped.decode_scoped_rpc(frame)`，普通事件和常驻调用返回 `None`。收到 `ScopedToolCall` 时，按本连接的 `session_id`、`request_id` 和 `name` 核对授权和参数，再用并发任务处理，原连接返回 `tool_call_result`。读循环需持续接收 `ToolCallCancel` 并按 `call_id` 取消在途任务。断开时清理全部任务和授权映射。`ToolHost` 的 HTTP 注册流程继续用于常驻工具。

### GatewayClient

`wing_sdk.http_client.GatewayClient` 覆盖 Gateway 会话与系统端点
（工具注册由 ToolHost 内部处理）：

```python
import asyncio
from wing_sdk.http_client import GatewayClient


async def main():
    async with GatewayClient("http://127.0.0.1:32523") as client:
        session = await client.create_session(workspace="/path")
        await client.send_message(session["session_id"], "hello")


asyncio.run(main())
```

## 鉴权

Gateway 开启鉴权时，给 `ToolHost` 或 `GatewayClient` 传入 `api_key`，请求通过 `Authorization: Bearer` 发送。
纯工具宿主可用 `tool_runtime` 角色 key；需要创建 session / 订阅事件的
外部编排客户端必须用 `admin` 角色 key。

## 依赖

- `websockets>=13.0`
- `httpx>=0.27`

`ToolHost` 允许接收最大 16 MiB 的 WebSocket 消息。`run()` 在断连时抛出异常，调用方应报告失败并按需重新连接、注册工具。
