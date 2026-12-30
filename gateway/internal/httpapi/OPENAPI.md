# 维护 OpenAPI 和协议样本

## HTTP 规范

[openapi.json](openapi.json) 是 Go 网关维护的 OpenAPI 3.1 规范源。新增或修改公开路由时，同步维护路径、方法、参数、请求体、成功和错误响应、组件和引用。区分省略、显式 null、空值与非空值。缺失的操作会让文档请求报错，不要用通用空 200 响应占位。

在 [openapi_test.go](openapi_test.go) 里补真实调用，必要时扩展 [Schema 校验](openapi_schema_test.go)。`TestGatewayServesCompleteOpenAPIDocument` 用临时目录、回环服务和假 Provider 启动完整应用，核对 `/openapi.json`、`/docs`、`/docs/oauth2-redirect` 和 `/redoc` 的 GET/HEAD。每个公开操作、声明的成功状态和顶层 JSON 请求字段都要有成功用例。还要验证必填字段缺失等反例。该检查覆盖当前使用的 Schema 子集，不代替所有错误分支或浏览器验证。

从仓库根目录运行。导出参数仅用于把验证过的服务响应写到**不存在的新文件**，请勿反向覆盖规范源。

```sh
out=$(mktemp -d)
go -C gateway test ./internal/httpapi -count=1 -run '^TestGatewayServesCompleteOpenAPIDocument$' \
  -args -openapi-out "$out/openapi.json"
```

## HTTP、WebSocket 与分片

当前样本由 Go 真实路由、队列、事件投影和分片编码路径生成，Rust 从 [API 客户端](../../../crates/wing-api-client/tests/fixtures) 和 [CLI](../../../crates/wing/tests/fixtures) 的 `tests/fixtures` 消费。完整检出须保留 `internal/app/testdata/http_wire_api`、`http_wire_cli` 和 `internal/httpapi/testdata/ws_wire_cli` 三个相对符号链接。两处 `v010/` 的 0.10.0 读回样本均由固定摘要保护。当前协议更新只生成当前样本，禁止覆盖历史样本或随之修改校验值。

### 0.10.0 读回样本来源

除下述单个合成样本外，`v010/` 均保留发布原件。#606 为清理退役工具标识，批准一次合成输入替换，范围仅限 `crates/wing/tests/fixtures/v010/wire_events.jsonl` 的 `tc-history-b`。发布原件仍可从 `3969411147d84ad89946a90a1cc1a3e16a94dc95:crates/wing/tests/fixtures/wire_events.jsonl` 取证。

当次验证在 0.10.0 的隔离副本中使用原 `uv.lock`、Python 3.12、合成 provider、模型和 agent 配置，先用 `libs/core/tests/test_wire_contract_fixtures.py` 复现发布原件，再仅将 `_tool_history_messages()` 中该调用的输入换为 `name="Bash", input={"command": "false", "timeout": 5}`。原生成器两次输出一致，只有 `sync_session` 和 `session_history_refreshed` 中该调用的名称与参数改变，工具结果的顺序和三态保持不变。

| 来源 | SHA-256 |
|---|---|
| 0.10.0 发布原件 | `420e5c9ffc08210ab36948ad0b9c30da32e0044665fddf68e3c525b8ebbc6099` |
| #606 合成输入替换后由 `TestWSWireFixtures` 保护的样本 | `e80fe79afd710a455f22ef30a63c4911658db59679f5a761bc7d7cced8632c8a` |

### 当前样本更新

首次给公开字段填非 null 值也要按协议变更审查。先补生产路径的真实输入和接收端断言，核对时间、数字、可选字段、错误包络、事件登记和增量顺序。分片改动同时检查 UTF-8、大小限制、重组、写失败和取消。确认协议变化有意后才重新生成当前样本，禁止手写 JSON/JSONL 冒充序列化结果。

```sh
go -C gateway test ./internal/app -run '^TestHTTPWireFixtures$' -count=1 -update-http-wire
go -C gateway test ./internal/httpapi -run '^TestWSWireFixtures$' -count=1 -args -update-ws-wire
git diff -- crates/wing-api-client/tests/fixtures crates/wing/tests/fixtures
```

### 远程工具图片样本

[wire_remote_media.jsonl](../../../crates/wing/tests/fixtures/wire_remote_media.jsonl) 也由 `TestWSWireFixtures` 生成。[Go 生产器](ws_wire_remote_test.go) 经实际宿主连接捕获工具请求和解码过的失败回包，再用同一张合成 PNG 生成会话结果事件和历史消息。第二行对照 `RemoteToolCallResult`，第四行对照 `HistoryMessage`。[Rust 回环测试](../../../crates/wing/tests/ws_remote_media.rs) 检查宿主实际收发、即时事件及回放，真实网关的完整调用链见 [Probe](../../../libs/wing-probe/scenarios/test_remote_media.py)。

### 远程工具宿主样本

[wire_remote_tools.jsonl](../../../crates/wing/tests/fixtures/wire_remote_tools.jsonl) 和 [wire_remote_numbers.jsonl](../../../crates/wing/tests/fixtures/wire_remote_numbers.jsonl) 由 `TestWSWireFixtures` 经 [Go 生产器](ws_wire_remote_tools_test.go) 生成：使用只具 `tool_runtime` 角色的声明 WS 宿主，通过真实发送队列记录普通 `tool_call_request` 与随后排队的 `tool_call_cancel`，并覆盖 JSON 数字保真。Rust [wire_contract](../../../crates/wing/tests/wire_contract.rs) 核对无 `session_id`/`request_id` 的普通帧形状、取消帧和数字解码；完整跨会话行为见 [Probe](../../../libs/wing-probe/scenarios/test_scoped_tools.py)。

### 会话数字样本

上述命令也更新两份当前样本。`gateway/internal/app/http_wire_numbers_test.go` 通过冷恢复、真实 HTTP 路由和 SQLite 生成 `crates/wing-api-client/tests/fixtures/session_numbers_wire.json`。`gateway/internal/httpapi/ws_wire_numbers_test.go` 通过实际发送队列与分片器生成 `crates/wing/tests/fixtures/wire_numbers.jsonl`。这两份都不写入 `v010/`。

新增工具参数、用量字段或事件时，同步检查 `crates/wing-api-client/src/session_json.rs` 的 `Scope` 路径映射。HTTP 的 get、info、aside、compact 和 cache 响应走 `send_session`，普通、缓冲和重组后的 WS 事件都把原文交给 `WingEvent::decode_wire`，不要先转成 `Value`。用 `crates/wing/tests/ws_numbers.rs` 验证重组顺序、数值和 stdio 输出。用 `TestWSWireToolNumbersAcrossReconnect` 验证流式工具调用和重连快照。损坏的重组窗口应整体拒绝投递并报告断连原因。

工具参数中无法无损往返的数字仅在 Rust 展示时变成 `[number: 原始数字]` 字符串。计数按字段处理，超出 `i64` 的整数在会话累计及缓存摘要中取边界值，在单次调用的 token 计数中取零。非整数计数仍须拒绝。设置文档另走[无损校验](../../README.md#设置和授权)。

### 只读复验

日常 `make test` 包含 Go 防漂移、Rust 新旧样本读回和严格 Probe。定向复跑如下。使用 `-count=1` 绕过 Go 测试缓存，筛选 Probe 仅用于本地排查。

```sh
go -C gateway test -count=1 ./internal/app ./internal/httpapi ./internal/session ./internal/turn
cargo test --locked -p wing-api-client --lib -- numeric_ session_json::
cargo test --locked -p wing-api-client -p wing --test wire_contract --test memory_settings_wire --test memory_e2e --test tui_draft_e2e
cargo test --locked -p wing --test ws_numbers --test ws_remote_media --test ws_frame_chunking --test wait_fail_fast_e2e
uv sync --project libs/wing-probe --locked
make test-python
make test-probe GO_PROBE_STRICT=0 GO_PROBE_ARGS='scenarios/test_go_contract_openapi.py scenarios/test_go_contract_ws.py scenarios/test_frame_chunking.py scenarios/test_sdk_http_client.py'
```

历史事件登记另核对 [history_contract.json](../conversation/testdata/history_contract.json)、`TestHistoryContract` 和 [瞬态事件覆盖检查](../../../scripts/tests/test_transient_event_coverage.py)。新增公开行为还应补独立 Probe 场景，见[工程验证](../../README.md#工程验证)。
