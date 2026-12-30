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

### 宿主名与重连

上例省略 `host_id`，工具引用是 `my-host.Greet`。要让不同连接提供同一组稳定引用，可以使用 `ToolHost(client_id="socket-2", host_id="my-host")`。`client_id` 标识 WebSocket 连接，SDK 也用它填写注册请求的 `X-Client-Id`。逻辑宿主名只出现在注册请求体中，必须非空、无点、无首尾空白且不能为 `default`。省略时 `client_id` 也要符合这些约束。

重叠运行的实例要用不同的 `client_id`。独立来源还应各用不同的 `host_id`。同一来源的新实例注册成功后接收新调用，原实例只能完成自己的在途调用。即使新实例已退出，网关也会拒绝旧连接迟到的首次注册或刷新。

当注册响应同时包含 HTTP 409 和 `error=tool_host_superseded` 时，`run()` 抛出 `wing_sdk.host.ToolHostSuperseded`。它是 `ConnectionClosed` 的子类。应用若有重连循环，应先捕获这个异常，停止旧实例的注册重试。网络故障和其他注册失败可按各自原因处理。

`await host.ready.wait()` 等待本次连接注册完成。服务循环退出时 `ready` 清除。应用可以在前一次 `run()` 退出后重新运行宿主，SDK 每次重连都提交完整目录。网关不会重放断线时未完成的调用。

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

`ToolImage` 接收原始 `bytes`，SDK 负责 base64 编码。`ToolOutput("未完成", media=[...], is_error=True)` 可同时报告错误和诊断图。仅传图片可省 `result`。每次最多 8 张、合计 8 MiB，单图和尺寸还受网关配置限制。每帧最多 16 MiB。图片数量、合计字节或整帧超限时，SDK 记录警告并按原 `call_id` 发送不带图的简短错误。完整约束见[网关说明](../../gateway/README.md#远程工具的图片结果)。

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
远程工具没有内置 Bash 的逐次审批路径，也没有 MCP 专用授权或二次确认；应只连接受信任的 Gateway，并在工具宿主自行实施授权和隔离。

### 完整 schema 与取消

`ToolHost.tool(..., input_schema={...})` 或 `RemoteToolSpec(input_schema=...)` 可以直接提供完整 JSON Schema（与 `params` 二选一），数值和嵌套结构原样经 `/api/tools/register` 发送。收到 `tool_call_cancel` 时只取消对应 `call_id` 的在途任务；WebSocket 断开时取消该宿主全部在途任务。宿主不发送结果帧给已取消的调用，因此迟到回复不会结算新调用。当前提供目录的连接退出后，网关撤销该目录。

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
