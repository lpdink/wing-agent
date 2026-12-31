# Wing Gateway

`wing-gateway` 用 Go 实现 Agent 运行时、存储、HTTP 和 WebSocket 服务。`wing` 是配套的 Rust 客户端。用户安装见[快速入门](../README.md#quick-start)，从 0.10.0 升级请先读[停机与冷备](../docs/upgrade.md)。以下命令从仓库根目录执行。

## 原生构建与启动

准备 Git、Make、Rust stable 和 [go.mod](go.mod) 指定的 Go 工具链。编译、安装和运行两个命令都不需要 Python 或 uv。

```sh
make build                     # target/debug/wing 和 target/go/wing-gateway
make run RUN_ARGS=--help       # 不带 RUN_ARGS 时打开 TUI
make gateway GATEWAY_ARGS=--help
make install PREFIX="$HOME/.local"
```

`make build-probe-wing` 和 `make build-go` 可单独构建。后者使用 `CGO_ENABLED=0`、`-mod=readonly`、`-trimpath`，可用 `GO_OUT` 改输出目录。`make install` 用 Cargo 把 CLI 装到 `PREFIX/bin`（请将该目录加入 `PATH`），把网关装到 `$WING_HOME/bin`（`WING_HOME` 默认 `~/.wing`），即 CLI 冷启动优先查找的位置；可用 `WING_HOME=/path` 覆盖。未给 `PREFIX` 时依次取 `CARGO_INSTALL_ROOT`、`CARGO_HOME`、`$HOME/.cargo`。

- `make gateway` 直接前台运行本树的 Go 程序。`make run` 在未设置 `WING_GATEWAY_CMD` 时把它设为本树网关路径。CLI 先探活，健康服务会被复用，包括安装前启动的旧版本。仅换二进制、环境变量或数据目录都不能隔离一个仍在监听的端点。
- 本机验证优先使用下文的 Probe。手动演练请用临时 `HOME`、`WING_HOME`、独立会话根、回环端口和假 Provider，清除继承的 `WING_SESSION_ID`、`WING_WORKSPACE`、`WING_MODEL_ID`、`WING_MODEL_NAME` 和凭据，关闭 Fleet。确认配置里的地址确实隔离后再启动客户端。可用独立网络命名空间避免误连。

## 远程工具宿主

`wing acp` 作为普通远程工具宿主接入该接口，承接 ACP 客户端提供的 MCP 工具；启动权限边界见 [T3 与 MCP 接入说明](../docs/acp-mcp.md)。任何受信客户端都可用同一套协议注册自己的工具。

宿主用唯一的 `client_id` 连接 `/ws?client_id=...`。收到 `connected` 后，调用 `POST /api/tools/register`，在 `X-Client-Id` 中填写该连接的 `client_id`。开启鉴权时沿用网关现有角色。`tool_runtime` 可以注册工具、接收调用并回包，没有会话读取、订阅或用户消息发送权限。

请求体中的 `host_id` 是逻辑宿主名。省略该字段时使用 `client_id`，显式传入 `null` 会返回 HTTP 422。两种情况下宿主名都必须是非空字符串，不能为 `default`，不能含 `.` 或首尾空白。一个连接固定使用一个宿主名。独立来源应各用不同的 `host_id`，重连同一来源时复用原名。以下请求成功后返回 `{"ok":true,"registered":["worker.queue_status"]}`。

```json
{
  "host_id": "worker",
  "tools": [{
    "name": "queue_status",
    "description": "查询队列状态",
    "input_schema": {
      "type": "object",
      "properties": {"limit": {"const": 9007199254740993}},
      "required": ["limit"]
    }
  }]
}
```

- 每个规格可提供完整 `input_schema` 或 `params` 简写。`input_schema` 根必须声明 `"type":"object"`，原始 JSON 数值和嵌套结构原样交给 Provider。单帧上限 16 MiB。`name` 用于引用和上游调用，不得含点或首尾空白。模型名取 `llm_name`，省略时取 `name`，须匹配 `^[A-Za-z0-9_-]{1,64}$`。`description` 可省略。同批重名、无效 schema 或缺少必填字段会使整批注册失败，保留原目录。
- 注册完整替换 `<host_id>` 下的在线目录。`GET /api/tools` 和 `wing tools` 按 `<host_id>.<name>` 展示工具。`tools: []` 撤销全部工具。同一连接刷新时，移除的工具若有在途调用，网关会结束调用并对已发送的请求排队发送取消帧。
- 同一来源的新旧实例可以使用不同的 `client_id` 同时连接。网关按连接建立顺序识别新旧。新连接首次成功注册完整目录（包括空目录）时才接管新调用。即使新连接已退出，旧连接的首次注册和目录刷新都会收到 HTTP 409 和 `error=tool_host_superseded`。收到此错误后应停止当前实例的注册重试。已分配给旧连接的调用在原连接结算，断线后失败，不重发。旧连接退出不影响新目录。
- 会话通过创建时的工具列表和 `POST /api/session/update` 显式选择稳定引用。更新时使用全量 `tools`，或用 `tools_add` 和 `tools_remove` 一次增删。同一会话同时选择的工具必须有不同的模型名。`GET /api/session/info` 的 `tool_refs` 返回全部已选引用，`tools` 只列出当前可用的模型名。远程工具离线、模型名或输入契约变更时，网关保留选择和已发布的声明，拒绝新调用。原契约恢复后即可调用。内置工具按当前版本校验参数。
- 比较远程输入契约时，网关忽略各层 JSON 对象的键顺序和无意义空白，保留数组顺序、字段类型和数值的精确表示。仅调整对象键顺序不影响调用，也不会改变已发送给模型的声明顺序。更换模型名或输入契约时应使用新的工具引用。

### 调用与取消帧

网关只向原连接发送调用。普通远程调用只有通信标识，不再携带 `session_id` 或 `request_id`；模型调用与结果的归属由 Gateway 记录，宿主不需要线程亲和或跨会话状态同步。

```json
{"type":"tool_call_request","call_id":"rpc-1","name":"queue_status","arguments":{"limit":5}}
```

宿主在原连接按既有格式回复，例如 `{"type":"tool_call_result","call_id":"rpc-1","result":"队列为空","is_error":false}`，或带 `media` 的图片结果（见下节）。`call_id` 独立于模型的 `tool_call_id`。中断、`gateway.remote_tool_timeout` 到期、调用被移除或会话取消时，网关会在原连接排队发送 `{"type":"tool_call_cancel","call_id":"rpc-1"}`；宿主按 `call_id` 停止对应任务，忽略未知或已结束的 ID。迟到、重复或其他连接的回包无效。若旧调用超时后才到达，它不得结算后续新调用。取消帧排在已尝试的请求之后；连接断开时宿主应清理全部在途任务。

Rust 客户端从原始 JSON 文本解码工具声明和调用。处理 MCP 清单时，在首次将每页结果转为 `Value` 前调用 `wing_api_client::models::parse_tool_json`。常驻调用从原始帧反序列化为 `WsToolCallRequest`。清单中的数值无法无损往返时报告错误并放弃该清单；调用参数无法无损解码或不是 JSON 对象时，宿主不执行处理器，并尽快按原 `call_id` 返回 `is_error: true` 的 `tool_call_result`，继续处理下一帧。先解成普通 `Value` 再检查无法恢复已舍入的数值。

## 用 wing 管理网关

`wing` 读取 `$WING_HOME/core/config.yaml` 的 `gateway.host` 和 `gateway.port`，用 `-H`、`-p` 启动网关。`WING_HOME` 默认 `~/.wing`。文件缺失或解析失败时 CLI 回落到 `127.0.0.1:32523`。`wing start` 和 `wing restart` 的 `--host`、`--port` 只影响本次命令，后续 `status`、`stop` 和自启仍读文件。`status` 和 `stop` 不自启。

`wing start` 和自启命令先复用健康网关。只有需要启动新进程时（包括 `wing restart` 的启动阶段），CLI 才按以下顺序查找。

1. `WING_GATEWAY_CMD` 若已设置，必须是单个可执行文件路径。建议用绝对路径，带空格时整体引用，不附加参数。无效或空值直接报错，不再回退。
2. `$WING_HOME/bin/wing-gateway`
3. `PATH` 中第一个可执行的 `wing-gateway`

升级时先核对前两项，再检查 `PATH` 顺序。旧环境的命令仍可能排在前面。可在原环境升级两个命令，或用 `WING_GATEWAY_CMD="$PWD/target/go/wing-gateway" wing start` 为本次冷启动指定本树网关。

`wing --version` 看客户端，`wing status` 的 Version 和 Commit 来自 `/api/health`。双方提交都可用但不同时，CLI 向 stderr 提醒，退出仍成功。`make build-go` 默认注入 `git describe --tags --always` 和提交前 7 位，缺版本或提交时可能看到 `dev` 或 `unknown`。Linux 同一 PID 命名空间内可用 `readlink /proc/<PID>/exe` 核实实际程序。

`wing restart --json` 在同一端点先停后启。检查退出码及 `ok`、`host`、`port`、`stop`，原服务仍可达时返回失败和 `shutdown_initiated`，不启动替代进程。启动阶段总等待预算 5 秒，含探活、端口检查、锁冲突退避和就绪检查。只有子进程已退出且状态为 75 才重试，最多再试 6 次。到期进程仍存活但未就绪时显式启动会向 stderr 提醒，自启命令会报错。查看 `$WING_HOME/core/logs/gateway.log` 并用 `wing status` 复查。

### 数据交接

停止派发，等回合结束，关闭会自启的客户端，再用旧环境 `wing stop`。端口关闭时旧进程可能仍在收尾。确认进程退出、文件锁释放后才可复制或接管，切勿删除锁文件抢占。网关总是锁 `$WING_HOME/core/gateway.lock`，使用外置 `WING_SESSIONS_PATH` 时还锁其下的 `.gateway.lock`。共用锁被占用会退出 75。若另一套 `WING_HOME` 把前者的默认 `core/sessions` 作为外置目录，两者可能没有共同锁，即便端口不同也须保证单写者。

冷备要覆盖同一时点的整个数据根、外置会话和链接目标，保留隐藏文件、权限、配置备份、SQLite 库和旁文件、媒体、附件及 `.archive`。新网关可读取 0.10.0 的 YAML、JSON/JSONL、压缩历史、用量、记忆和唤醒记录。索引可能重建，约五分钟的缓存命中可能短暂变化。不要用旧程序直接打开升级后写过的数据来降级。回退时停写、另存现状、整套恢复原路径和旧版本，冷备后的新增写入不会自动合并。

会话列表有时会从历史记录提取摘要，即使该会话已无法恢复执行。已有的 `metadata.json` 损坏、不可读或是软链接时，先停写并保留原件，检查权限或从同一会话的匹配备份恢复普通文件。不要删掉它绕过检查，缺少元数据的旧会话可能继承当前 YOLO 和工具权限。详见[会话修复](../docs/upgrade.md#if-a-session-appears-in-the-list-but-will-not-resume)。

[存量样本](internal/app/testdata/v010/README.md)由正式 0.10.0 源码（`39694111`）用合成输入生成。`prepare_settings_yaml` 生成配置，`TrackedList`、`FileSessionStore` 和 `UsageTracker` 写入会话历史、元数据和用量。具体文件、写入器和校验方法见样本清单。判断某种字段类型是否会落盘时，以写入器输出为据，不能从旧解析器接受的输入反推。

[升级回归](internal/app/upgrade_v010_test.go)用当前 Go 网关读回样本，验证启动不改写 YAML、接续写入、重启复读、归档、锁冲突、打断和冷备恢复。另用[存储测试](internal/storage/metadata_failure_test.go)和[会话测试](internal/session/metadata_failure_test.go)验证已有元数据损坏或无权读取时保留原件，拒绝恢复执行，防止继承更宽的默认权限。以非 root 用户复跑，避免跳过文件权限用例，无需运行旧服务。

```sh
go -C gateway test -count=1 ./internal/app -run '^TestUpgradeV010'
go -C gateway test -count=1 ./internal/storage ./internal/session -run '^TestMetadataFailure'
```

### 设置和授权

配置声明见 [declarations.json](internal/settings/declarations.json)。保留未知键、密钥遮蔽和模型 ID 引用。修改后在 TUI 执行 `/reload`，按结果区分热生效、下次会话和需重启的设置。旧配置或外部扩展的迁移见[升级说明](../docs/upgrade.md#permissions-and-extensions)。

Rust API 客户端默认的 `settings_get` 校验整份文档。若 `extra_body` 等字段包含无法无损回写的数字，或对象含 `$serde_json::private::Number`、`$serde_json::private::RawValue` 保留键，`wing config get`、`wing config list`、写命令、TUI `/settings` 和首次设置向导都可能拒绝加载，连无关字段也受影响。`--force` 只跳过指纹检查。编辑器通过 `settings_get_for_repair` 读取网关明确标为无效的布尔字段，无法精确表示的数字按原文显示。提交前必须修正或移除该字段，其他精度问题仍会阻止加载。

编辑保护不会中断配置有效的网关服务。`wing config path` 显示本地路径，`wing config doctor` 可查网关配置状态。直接编辑 `$WING_HOME/core/config.yaml` 后运行 `wing reload`，根据回执确认生效范围。若已进入 setup 模式，重载端点不可用，修好 YAML 后重启网关。

内置 Bash 在有效 YOLO 下直接执行，否则每个非空命令（含纯空白）逐次确认，不按 shell 子句或正则免问。拒绝、取消或无回答都不执行。`y` 只批准本次，`yolo` 同时开启会话内免问。默认 `yolo: false`，`agents[].yolo` 为 null 时继承。`wing run` 与 `wing -p` 新建时强制开启，`wing run -r` 保留原会话策略，`wing resume` 只加载会话。远程工具的权限由宿主控制。

### 远程工具的图片结果

前述宿主先连接 `/ws?client_id=...`，再用同一个 `X-Client-Id` 注册工具。会话通过 `namespace.name` 选择工具。`tool_runtime` 角色可在原连接上直接返回图片，无需上传权限。宿主负责判断工具能否执行以及哪些内容可发给模型；`wing acp`、Rust/Python `ToolHost` 和自定义宿主共用同一套结果与媒体协议，图片结果要求宿主和网关都支持 `media` 字段。

收到 `tool_call_request` 后，把其中的 `call_id` 原样放入同一连接的 `tool_call_result`。使用 [Python SDK](../libs/wing-sdk/README.md#图片结果) 或 Rust 的 `wing_api_client::tool_host::ToolHost`。手动构帧时参见 [OpenAPI](internal/httpapi/openapi.json) 的 `RemoteToolCallResult` 及 [Go 样本](../crates/wing/tests/fixtures/wire_remote_media.jsonl)。

| 字段 | 约定 |
| --- | --- |
| `type`、`call_id` | `type` 可省，默认 `tool_call_result`。`call_id` 必填，传原请求的 RPC ID。模型的 `tool_call_id` 用于事件及历史。 |
| `result` | 必填字符串。仅有图片时传空串。 |
| `is_error` | 可省，默认 `false`。失败也可带图，空错误文案显示 `remote tool error`。 |
| `media` | 可省，数组最多 8 张。每项只含 `mime` 和 `data`。后者为单行标准 base64，按需填充，不加 data URL 前缀。 |

- 图片按内容识别 `image/png`、`image/jpeg`、`image/gif` 或 `image/webp` 并核对声明。沿用上传入口的文件头与尺寸检查，未做完整像素解码。每张受 `images.max_bytes` 和 `images.max_edge` 限制，默认 4,718,592 字节、长边 8000 像素。每次返回解码后合计最多 8 MiB，包括重复图片。整个 UTF-8 JSON 消息最多 16 MiB，上行不支持 `_chunk`，超出硬限制会断开连接。
- Rust 和 Python 的 `ToolHost` 在发送前检查图片数量、总字节和整帧大小。超限时记录警告并按原 `call_id` 返回简短错误。收到网关 `error` 帧时，宿主分别通过 `tracing` 和 `logging` 记录警告，继续服务后续调用，不自动重发。
- 调用只结算一次。其他连接、重复、取消或超时后的回复无效。信封缺少必填字段、含额外键、重复键或显式 `null` 会在宿主连接返回 `error` 帧。手动构帧的宿主可在原截止时间内更正。已认领的结果若含无效图片或存储失败，本次调用失败，不发布部分引用。网关在写入前校验整批图片，按内容计算 ID，仅写入调用会话。复用已存对象时，文件库校验普通文件、可读性和内容地址，保留损坏的原件并报告失败。部分写入后若中断，可能留下未被引用的对象。路径、URL 和既存引用不能用作图片输入。
- 即时事件提供 `tool_result`、`tool_media` 和 `tool_success`。历史 `role=tool` 提供 `content`、可选 `media` 和 `tool_success`，文字沿用截断策略，图片只留引用。获准读取会话的客户端用 `GET /api/session/media?session_id=...&media_id=...` 取字节。TUI 按调用卡片显示，关闭图片时保留标签。批次执行期间重新订阅可能错过早到的结果，轮终若出现缺失提示，请用 `/sync` 读回已提交历史。`tool_result_turn` 仍是文本和状态。
- 模型收到文本和有序图片，不保留交错位置。OpenAI 默认在连续工具消息后追加图片，带图失败的工具文本加 `[tool error]`。Anthropic 默认把图内联到 `tool_result`，失败时写入 `is_error: true`。两种协议的 `followup` 模式都会在实际投递多组图片时标明各组对应的模型调用 ID。被驱逐或读取失败的图片在原工具结果处显示省略原因。非视觉模型收到省略原因。摘要请求剥离图片，保留带图失败的错误标记。

## 工程验证

按 [AGENTS.md](../AGENTS.md#开发) 准备工具。保留完整检出和测试符号链接，Go 测试会读 Rust 仓内样本。Python 只用于独立 SDK、Probe 和工程工具，锁与虚拟环境在 `libs/wing-probe/`，无需根环境。

```sh
uv sync --project libs/wing-probe --locked
make check
make test
```

| 单独复跑 | 范围 |
| --- | --- |
| `make check-python` / `make test-python` | Ruff、ty、Vulture、注释预算及脚本自测 / SDK 与 `scripts/tests/` 工程测试（含文档） |
| `make check-rust` / `make test-rust` | rustfmt、Clippy 全目标 / 测试池及 doctests |
| `make check-go` | gofmt、`go mod tidy -diff`、模块校验、vet、staticcheck |
| `make test-go` / `make test-go-race` | 单测与 race，可用 `GO_TEST_PACKAGES`、`GO_TEST_ARGS` 定位 |
| `make test-wing-review` | Node.js 工作流回归，另行运行 |

公开协议新增字段或首次发出非 null 值须核对各端解码，按 [OpenAPI 与真实协议样本](internal/httpapi/OPENAPI.md) 更新、验证。改网关行为时补真实 HTTP/WS 场景。

### Probe

```sh
make test-probe GO_PROBE_STRICT=1
# 仅限本地定向排查，参数相对 libs/wing-probe
make test-probe GO_PROBE_STRICT=0 GO_PROBE_ARGS='-q scenarios/test_http_gzip.py'
make test-probe-cov
```

严格 Probe 要用非 root 的 POSIX 用户运行。`test-probe` 构建本树 CLI 和网关，执行 [runner](../scripts/ci/go_probe.py) 自检，用假 Provider、隔离数据目录和真实子进程跑完整集合。默认严格核对每个预期节点恰好通过一次，并核实场景启动指定网关的记录。跳过、缺失、重复或额外节点均失败。可用 `PROBE_WORKERS` 调节并发。`make test` 和 CI 强制严格模式。直接运行报告在 `target/go/probe-go-execution.json`，CI 归档 `go-probe-execution`。组合 `make test` 的报告在本轮日志目录的 `go/` 下。

`test-probe-cov` 独立构建插桩网关，严格全量执行并核对每个场景的进程数、PID 和覆盖计数文件，生成 `target/go/probe-coverage/{coverage-go.out,probe-go-execution.json}`。集成覆盖率与单测 profile 分开统计。

### CI 与覆盖率

[主 CI](../.github/workflows/ci.yml) 在 `develop`、`develop-v2` 的 push 和 PR 上运行四项检查。Python Check 验 SDK 和工程工具，Probe Check 严格跑全量场景。Rust Check 汇总并行的两路任务（静态检查与 doctests、插桩测试），Go Check 汇总三路（静态检查、race、单测覆盖率）。两项门禁各自要求所有任务检出同一提交且全部通过，失败时仍转交已有覆盖率报告。PR 的 `edited` 事件仅在更换目标分支时重跑。只改标题或正文不会重跑或取消检查。[标题校验](../.github/workflows/pr-title.yml)独立运行。

在仓库的 **Actions → Caches** 查看总占用和各缓存键的大小，在作业日志中核对缓存恢复是否命中。接近仓库容量上限时，优先保留 Probe Check 与 Probe Coverage 共享的 Go 构建缓存（`probe-go-*`）和 Rust CLI 缓存（`probe-cli`）。

主 CI 测 PR 事件的合并提交，增量基准 `PATCH_BASE` 用事件目标 SHA，本地默认 `origin/develop`。Go 单测总量对比用目标与 PR head 的 merge-base。基线运行需要完整源码树，包括跨目录 fixture。只有整树无变化或单改本页且模块根包没有嵌入它的可能时才可复用总量。

在 Linux 提交改动后，以相同工具链、架构、CGO 和构建标记复测。Rust 插桩需 `cargo-llvm-cov` 和 `llvm-tools-preview`。

```sh
make test-go-cov GO_TEST_ARGS=-count=1
make patch-cov-go
make test-rust-cov
make patch-cov-rust
```

- 默认增量门槛两种语言各 90%。Go 看新增侧生产代码行与正语句数插桩块的交集，同一行的相关块须全部命中。排除测试、非当前构建文件、空白、独立注释、仅花括号的行及无插桩表达式。纯删除或改名不增加分母。有效 profile 下无可执行改动行可通过，百分比留空。缺失、无效或无法映射的 profile 会失败。
- Go 默认输出 `target/go/coverage-go.out` 和 `target/go/patch-go.json`，CI 归档 `go-coverage`、`go-patch` 和 `coverage-go-unit`。Rust 使用 `coverage-rust.lcov` 和 `patch-rust.json`，CI 归档 `coverage-rust`。基线没有 `gateway/go.mod` 时，Go 总量差值和增量不可比，保留当前实测，后续具备同口径基线时照常判定。
- [Probe Coverage](../.github/workflows/probe-coverage.yml) 按非草稿 PR 事件固定的 head 和目标 SHA 计算 merge-base，并行测量 head 和 merge-base。A/B 两侧各用自己的依赖、场景和产物，由工作流版本的脚本核验并比较，失败时保留已有证据。基线缺 Go 模块或 `libs/wing-probe/uv.lock` 时只测 head 并注明原因。`probe-coverage-ab` 包含 JSON、profile、严格报告和日志。报告按 Git diff 对齐改名和移动，列新增未覆盖、掉落、新增覆盖及未测改动文件。单测与集成总量变化不足 0.2 个百分点、集成逐行变化仅 1 至 15 行时，留意报告的噪声提示。集成覆盖率和性能报告没有新增阈值门禁，测量失败仍须排查。
- [性能工作流](../.github/workflows/perf.yml) 自动覆盖目标为 `develop` 的 PR。Probe 与性能报告另可手动指定 PR。只读测量和评论发布分离，仅同仓且受信的目标允许更新评论，发布前再次核对 PR。Fork 查看运行摘要和归档。
- [工具声明提醒](../.github/workflows/tool-schema.yml) 根据内置工具快照变更添加 `tool-schema` 标签并评论一次，撤销变更后移除标签。Go 测试会拦截漏更快照的改动。
- [自动审查](../.github/workflows/wing-review.yml) 对受信目标的同仓 OWNER PR 在打开或重新打开时触发。手动入口要求默认分支。`pull_request_target` 使用受信版本，超大 diff 通过本地 Git 对象读取。若目标仍使用旧工作流，本次 PR 的 head 无法替换该版本，旧 API 仍可能受 diff 上限影响。

## 本地测量

在干净的 head 检出中使用短路径、独立临时目录和实际目标提交。先准备 Probe 环境。下例分别运行集成覆盖率与性能 A/B，均需在本机创建临时工作树。

```sh
base=$(git rev-parse origin/develop)
head=$(git rev-parse HEAD)
work=$(mktemp -d)
python3 scripts/ci/probe_coverage_ab.py --base-ref "$base" --head-ref "$head" \
  --head-worktree "$PWD" --workdir "$work/ab" --out-json "$work/ab/probe-coverage-ab.json"
python3 scripts/ci/probe_coverage_report.py --json "$work/ab/probe-coverage-ab.json" \
  --head-sha "$head" --base-sha "$base" --out-md "$work/coverage.md"
uv run --project libs/wing-probe --locked python scripts/perf/ab.py \
  --base-ref "$(git merge-base "$base" "$head")" --suites all --prepare --quick \
  --rounds 3 --workdir "$work/perf"
```

性能用 head 的驱动交错测量 `rust`、`tui` 和 `gateway`，看 `ab.json`、`comment.md` 和 `raw/` 的逐轮数据。没有 Go 的基线只比较可比的 Rust 项，其余只报 head。可单选 `--suites gateway` 对照另一个有 Go 的提交，记录 SHA、场景和工具链。`--calibrate` 用同版本估算噪声。完成后检查 `git worktree list`，仅清理本次创建的临时树。`make check-python` 包含 `scripts/perf` 自测。[记忆基准](../docs/memory.md#本地性能复测)单独运行。

- **运行时监控**见[网关进程与 Go 运行时指标](metrics.md)，涵盖 `/metrics` 访问条件、当前与峰值 RSS、GC 暂停、调度等待、PromQL 示例和旧面板迁移。
- **Go 基准**用 `make bench-go`，需要 `sha256sum` 或 `shasum`。`GO_TEST_PACKAGES`、`GO_BENCH`、`GO_BENCH_COUNT` 默认分别为 `./...`、`.`、`5`。正则用单引号，如 `GO_BENCH='^BenchmarkExample$/^Small$'`，换成实际名称。无样本会失败。两侧在同机同参数下分别设置 `GO_OUT`，保存 `bench-go.txt` 和 `bench-go-meta.txt`。PR 改 Go 生产文件时 CI 另跑一次 `-bench . -benchmem -benchtime=1x -count=1` 冒烟，允许零样本，执行出错则失败，归档 `go-benchmark-<SHA>` 并保留 30 天。
- **容量**用 `make capacity-selftest` 或 `make capacity CAPACITY_ARGS='--levels 1,10,50 --dwell 5 --subscribers per-shard --json'`。两者自动构建本树 `target/go/wing-gateway`，不要覆盖 `GO_OUT`。单机串行测 `pure_stream`、`tool_cycle`、`idle`、`hydration`、`mixed`，用 `--scenario` 选择。`--backend memory|file` 仅指定会话存储，历史加载需文件存储。注意 fd 软限（`CAPACITY_NOFILE` 默认 8192）、CPU、RSS、投递延迟与低置信提示。
- **演示**用 `make demo` 在 `target/demo/` 本地生成。录制需 tmux，渲染用 agg（可设 `DEMO_AGG`，缺少本地工具时可能联网下载），静态图需 sips 或 ImageMagick。`make demo DEMO_ARGS=--no-render` 只录 cast。仅获发布授权后才用 `make demo DEMO_ARGS=--release`，它通过 `gh` 上传并覆盖 `readme-assets` 同名资产。
- **显示延迟**先 `make build`，再运行 `uv run --project libs/wing-probe --locked python scripts/demo/latency.py --steps 3000,30000,45000 --marker-every 2000 --seconds 10`，使用本树两个原生程序。

## 发布与恢复

[发布工作流](../.github/workflows/publish.yml) 只在正式版本标签 push 时发布到 PyPI 并从同批产物创建 GitHub Release。手动 `workflow_dispatch` 即便选标签也只发 TestPyPI，**仍会上传**。正式标签如 `v0.11.0` 必须指向已合入 `develop` 的发布提交。工作流核对事件、tag 解引用、HEAD、推送 SHA 一致，且提交是 `origin/develop` 的祖先或其自身。不要给未合入的开发线打发布标签。

### PR 非发布验证

只有目标为 `develop` 的同仓 `pull_request` 改动指定打包路径，才运行 Linux x86-64 和 macOS arm64 原生矩阵。范围见工作流的 `paths`，包括发布流程、CLI 打包配置、构建和版本脚本、wheel 校验及相关测试。触发后再用本地 Git 核对变更。GitHub 的路径筛选只看前 300 个变更文件，大 PR 可能漏触发，请核对实际运行记录。

PR 预演按工作流运行号生成专用的非发布 `.dev` 版本。该版本高于升级测试的起点 `0.10.0`，重试同一次运行时保持不变。两端使用同一 PR head 和预演版本，分别原生构建并做冒烟测试。测试覆盖两个命令的全新安装、从正式 0.10.0 包在原环境中升级，以及网关的启动、探活、重启和停机。

聚合步骤按同一提交、版本和两份 SHA-256 清单核对五个唯一 wheel，缺包或提交不符即失败。PR 路径只读，不向构建脚本提供发布凭据，不进入 PyPI、TestPyPI 或 GitHub Release 发布步骤。实际结果以对应 PR 的 Actions 记录为准。

### 正式发布与手动预演

正式发布从标签取版本，手动发布到 TestPyPI 时输入不带 `v` 的版本号。两者均用规范的三段数字，可附 `aN`、`bN`、`rcN` 或 `.devN`。拒绝前导零和正式 `0.0.0`。构建在临时检出用 [sync_version.py](../scripts/sync_version.py) 注入 Cargo 版本并复制许可证，例如 `0.11.0rc1` 对应 `0.11.0-rc.1`。开发树无需改版。

1. Linux x86-64 用 manylinux 2.28，macOS arm64 在原生 runner 构建。maturin 打包 `wing-cli`，`scripts/build_wheels.py` 将 `CGO_ENABLED=0` 网关直接放在 wheel 的 `.data/scripts/wing-gateway`。双方各构建同一份 `wing-agent`，只含 dist-info，精确依赖同版本的两个二进制包。三包元数据均要求 Python 3.12+，运行原生命令无需解释器。
2. 检查真实 ELF、Mach-O 最低版本和标签，整套取两个命令的较高要求。Linux 上交叉检查的 macOS 样本为 CLI 11.0、网关 13.0，整套需 13.0，发布时按实际产物核定。交叉校验不能替代真机执行。工作流在各自平台跑安装、从 0.10.0 升级、自启、健康、重启、停机及无 Python PATH 验证。核对版本、提交、许可证、执行位、RECORD、依赖和 SHA-256 清单。元包仅由 Linux 上传一次，共五个唯一 wheel。
3. 正式任务需 `PYPI_TOKEN`，手动任务需 `TEST_PYPI_TOKEN`，GitHub Release 步骤还需 `contents: write`。上传前复核两端清单与 twine 检查，先传二进制包，元包最后。GitHub Release 复用同批五件，处理草稿后再公开。

**离线演练**在对应 HEAD、Python 3.12 环境中执行。`dist/linux` 和 `dist/macos` 各放原始三包，包含各自构建的元包。将 `VERSION` 设为这批 wheel 构建时使用的 Python 包版本。下列命令不上传。

```sh
python3 scripts/test_build_wheels.py -v
python3 scripts/ci/assert_wheel_commit.py --selftest
python3 scripts/ci/assert_wheel_commit.py dist --job local --version "$VERSION"
python3 scripts/ci/publish_wheels.py dry-run dist --version "$VERSION"
```

可给 `dry-run` 传 `--existing` 和文件名到 SHA-256 的 JSON 映射来模拟部分成功。线上失败时优先重跑失败任务并复用原始 artifact，重新构建可能改变摘要。先核对三项目已传文件、GitHub 草稿或已有 Release 资产。只跳过名称和 SHA-256 都一致的项目，补齐缺件。出现多余、冲突或无法核实的文件时，停止上传并排查原因，禁止覆盖同名不同内容的版本。
