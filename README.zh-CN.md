<p align="center">
  <a href="https://lpdink.github.io/wing-agent/">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/banner-dark.svg">
      <source media="(prefers-color-scheme: light)" srcset="assets/banner-light.svg">
      <img src="assets/banner-light.svg" alt="Wing — One shell. Many agents. 访问官网" width="100%">
    </picture>
  </a>
</p>

<h1 align="center">One shell. Many&nbsp;agents.</h1>

<p align="center">
  在 Shell 里调度一支 AI 团队。<br>
  关掉终端，网关继续跑。<br>
  用 ACP 编辑器接回同一个会话。
</p>

<p align="center">
  <a href="#快速上手"><strong>快速上手</strong></a> ·
  <a href="#最后一个座位">派两份活</a> ·
  <a href="https://lpdink.github.io/wing-agent/replay/">看接力回放</a> ·
  <a href="https://github.com/lpdink/wing-agent">★&nbsp;Star</a>&nbsp;·&nbsp;<a href="README.md">English</a>
</p>

<p align="center">
  <a href="https://lpdink.github.io/wing-agent/replay/"><img src="assets/one-sky.gif" alt="两个客户端共用同一会话。两端都断开后，Wing 修改了 sky.json。重连时，两端看到相同的改动。" width="100%"></a>
</p>

**两端都关了，海鸥还是飞来了。** A 问 `sky.json` 里有几只海鸥，B 只说了句「加一只」。两个客户端都断开后，Wing 把 `"gulls":0` 改成了 `"gulls":1`。重连时，两端拿到相同的 8 条消息和同一份改动。

[逐步查看真实事件](https://lpdink.github.io/wing-agent/replay/)。回放使用真实网关、脚本模拟的模型服务和两个本地 WebSocket 客户端，界面为示意。

## 快速上手

**已在用 Wing？** 先等任务结束，停止旧网关，确认进程退出、锁已释放，再[冷备全部数据](docs/upgrade.md#stop-and-back-up)。按[更换安装版本](docs/install.md#changing-an-installation)同步升级两个命令。Wing 仍在实验期，1.0 前可能有不兼容变更。

**全新安装**支持 Linux x86-64（glibc 2.28+）和 Apple 芯片的 Mac（macOS 13+，原生 arm64 Shell）。需要 `curl`、`unzip` 和 Perl 5，无需 Python 或 sudo。[安装条件](docs/install.md#requirements) · [查看脚本](site/install.sh) · [源码构建](gateway/README.md#原生构建与启动)

安装器按 GitHub 提供的 SHA-256 校验[最新正式版](https://github.com/lpdink/wing-agent/releases/latest)的两个下载包。默认目录为 `~/.wing`。如需自定义目录，请在**安装前**将 `WING_HOME` 设为绝对路径并导出，并在每个终端保持相同设置。

```sh
curl -fsSL https://lpdink.github.io/wing-agent/install.sh | sh
```

向导生成的新模板会关闭 Fleet 和 YOLO。已有或手写配置省略 `fleet.enabled` 时，[Fleet](README.md#fleet-gateways) 默认开启，可能尝试连接所有发现的 SSH 别名，并触发 SSH 配置中的 `ProxyCommand` 或 `Match exec`。只用本机时，启动前在网关配置的 `fleet` 下设置 `enabled: false`。

**在同一个终端**先执行安装器输出的 `export PATH` 命令，再在可信目录启动 Wing。网关会继承这个 `PATH`，智能体就能直接在 Bash 里调用 `wing`。使用默认目录时，依次执行下面两行。

```sh
export PATH="$HOME/.wing/bin:$PATH"
~/.wing/bin/wing
```

自定义安装目录时，请改用 `export PATH="$WING_HOME/bin:$PATH"`，再运行 `"$WING_HOME/bin/wing"`。

1. 在**选择服务**页用 ↑ / ↓ 选 OpenAI、Anthropic 或 DeepSeek，按回车。
2. 在 **Base URL** 页直接回车用官方地址，也可粘贴可信的兼容服务地址后回车。下表最后一列由 Wing 自动追加。
3. 粘贴 **API Key** 后回车。密钥在屏幕上遮蔽，保存到 Wing 目录下的 `core/config.yaml`。
4. 在**模型名**一栏填入账号可用、支持工具调用的模型 API 名称，例如 DeepSeek 的 [`deepseek-flash`](https://api-docs.deepseek.com/api/create-chat-completion/)。回车保存。

| 服务 | 官方地址 | 自动追加 |
| --- | --- | --- |
| OpenAI | `https://api.openai.com/v1` | `/chat/completions` |
| Anthropic | `https://api.anthropic.com` | `/v1/messages` |
| DeepSeek | `https://api.deepseek.com` | `/chat/completions` |

向导新建的智能体可用 [WebFetch](docs/webfetch.md) 读取公开网页和文字版 PDF。遇到需要浏览器渲染的页面，如果本机没有可用浏览器，Wing 首次会下载并校验 Chrome Headless Shell（101–126 MiB）。已有会话可用 `wing update SESSION_ID --tools-add WebFetch` 添加。

向导保存时不会联网验证。进入对话后，发一句「用一个字形容飞行」试试。模型服务商可能收到文件内容并计费。网关默认关闭鉴权，请保持回环监听。

每次新开终端时，再执行一遍安装器输出的 `export PATH` 命令，也可以把它加入 Shell 启动文件。用 `wing status` 查看网关状态，用 `wing models` 查看已配置的模型。

### OpenAI 和 DeepSeek 选项

使用 `protocol: openai` 连接 `api.openai.com` 或 `api.deepseek.com` 时，Wing 不会自动添加 `enable_thinking`、`preserve_thinking` 或 `cache_control`。手填在 `extra_body` 中的扩展字段仍会透传，服务商可能拒绝不支持的字段。`/think` 显示会话偏好，模型的实际行为可能不同。

- **OpenAI** 的 Chat Completions 没有通用思考开关。`/think on` 和 `/think off` 只更新会话偏好。`/think high` 会发送 `reasoning_effort: high`，支持的值取决于模型。随后执行 `/think off` 仍会保留已设置的强度。
- **DeepSeek** 支持[原生思考开关](https://api-docs.deepseek.com/guides/thinking_mode)。Wing 将 `/think on` 和 `/think off` 分别映射为 `thinking.type` 的 `enabled` 和 `disabled`。`/think high` 会请求 `enabled` 和 `reasoning_effort: high`。DeepSeek 优先按 `thinking.type` 决定是否思考。若手填了 `extra_body.thinking`，切换会话开关也会保留手填值。例如，`extra_body: {thinking: {type: disabled}}` 可固定关闭思考模式。显式填入 `null` 时，DeepSeek 会根据强度或自身默认值决定是否思考。

开启 `explicit_cache_mode` 后，若有会话 ID 且未指定 `prompt_cache_key`，Wing 会用会话 ID 为 OpenAI 填入该字段。连接 DeepSeek 时，Wing 不会自动添加缓存键。

## 最后一个座位

航班只剩一个座位，还能卖吗？让一个智能体读售票规则，另一个读订票函数。另开一个已将 `wing` 加入 `PATH` 的终端，运行下面的命令。

**`wing run` 和 `wing -p` 新建的会话会跳过 Bash 确认（YOLO）。** 这里仅给两个智能体 `Read` 工具。它仍能读取临时目录外的文件，请使用只能访问可分享数据的账号。

```sh
(
  demo=$(mktemp -d) && cd "$demo" || exit 1
  printf 'Demo directory: %s\n' "$PWD"
  printf '%s\n' 'Sell a ticket if at least one seat is left.' > policy.md
  printf '%s\n' 'def can_sell(left):' '    return left > 1' > booking.py

  wing run --tag last-seat --title policy --tools Read \
    -p 'Read policy.md. One seat left. Can we sell it? Quote the rule.'
  wing run --tag last-seat --title code --tools Read \
    -p 'Read booking.py. What does can_sell(1) return? Quote the line.'
  wing ps --tag last-seat
)
```

每条 `wing run` 派工成功就返回 `session_id`。第一份任务还在跑时，就能派第二份。**拿到两份回执，关掉派工窗口。** 保持主机和后台网关运行，重启网关会中断当前轮次。

换一个窗口，按标签找回两份任务，已经结束的也能看到。

```sh
wing ps --tag last-seat
```

回到最初的终端界面，输入 `/session <id>`，把 `<id>` 换成本次 `code` 那一行的完整 ID。中途接入会先拿到当前状态，再实时同步后续进展。

等 `policy` 答完，在 Shell 里用 `wing tail POLICY_ID --filter content` 查看规则。两边都答完后，回到终端界面，直接追问 `code`。

> 按规则，最后一个座位也能卖。给刚才的函数写一条会失败的断言。

<details>
<summary>那个空座位是哪儿来的？</summary>

规则允许卖，代码里的 `1 > 1` 却是 `False`。一条 `assert can_sell(1) is True` 就能抓住这个错误。两个会话都只有读文件的工具，无法执行测试或修改文件。试完可以删除示例文件和命令打印的临时目录。会话历史另存。

</details>

## 让智能体也来派活

Bash 工具每次通过 `/bin/sh -c` 新开 Shell。`WING_SESSION_ID` 标识会话。信息可用时，`WING_MODEL_ID` 是发起调用的模型配置 ID，`WING_MODEL_NAME` 是上游调用名，`WING_WORKSPACE` 是本批次的起始工作目录。用 `wing run --help` 查看编排命令。

普通 Shell 里启动的两个会话各有自己的上下文。给智能体 Bash 工具，它也能调用 `wing run`。用 `wing ps --tree` 查看谁派了谁。子会话默认申请在提问或收尾时通知上级，登记结果见回执的 `notify`。

如果启动网关时还没设置 `PATH`，在另一个终端补设不会影响运行中的网关。智能体可在 Bash 里用 `~/.wing/bin/wing run`，自定义安装请使用对应的完整路径。

把命令中的大写占位符换成会话 ID。写脚本时，在派工命令上加 `--json`，就能从回执里取出 `.session_id`。

| 命令 | 用处 |
| --- | --- |
| `wing wait POLICY_ID CODE_ID` | 一次等两个会话，逐一检查提问、错误或超时 |
| `wing tail CODE_ID --filter content` | 只看已经记录的助手回复正文 |
| `wing asks CODE_ID` | 找出待回答的问题和工具调用 ID |
| `wing run -r CODE_ID -p '怎么修？'` | 在原会话继续提问，沿用原工具与 YOLO 设置 |

**想在编辑器里接手？** 在同一台机器上，用支持恢复会话的可信 ACP 客户端连接相同网关，打开相同工作区路径，选择原会话。需要客户端请求历史回放。对于 `wing run` 新建的会话，先等它空闲，再执行 `wing update SESSION_ID --yolo off`，之后才能通过 ACP 发消息。

启动 `wing acp` 即信任客户端提供的 MCP 服务。客户端指定的程序可以用当前用户权限运行，MCP 调用无需 Wing 二次确认。主动关闭 ACP 会话会取消本地正在执行的轮次，客户端掉线也可能使其托管的工具不可用。详见 [T3 配置](docs/acp.md)和 [MCP 边界](docs/acp-mcp.md)。

## Wing 也在开发 Wing

据作者回忆，第一个工具调用循环刚跑通，就开始拿 Wing 开发 Wing。现在，连仓库的[提交钩子](.githooks/commit-msg)都会问 `wing info` 应该给哪个模型署名。[修复这段查询逻辑的提交](https://github.com/lpdink/wing-agent/commit/bb9343cec76b7349ed9f81f57f7e697a80e52dc6)自己也带着模型共同署名。

在一次内部研究中，**20 个智能体在两台机器上处理了 3,348 份历史日志，用时约 32 分钟**。用时仅代表这次任务。

[配置与权限](README.md#configuration) · [工具选择](README.md#selecting-tools-for-a-session) · [记忆](docs/memory.md) · [Python SDK](libs/wing-sdk/README.md) · [网关与开发](gateway/README.md) · [Apache 2.0](LICENSE)
