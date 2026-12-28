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

当前样本由 Go 真实路由、队列、事件投影和分片编码路径生成，Rust 从 [API 客户端](../../../crates/wing-api-client/tests/fixtures) 和 [CLI](../../../crates/wing/tests/fixtures) 的 `tests/fixtures` 消费。完整检出须保留 `internal/app/testdata/http_wire_api`、`http_wire_cli` 和 `internal/httpapi/testdata/ws_wire_cli` 三个相对符号链接。两处 `v010/` 是带摘要保护的 0.10.0 读回样本，保留原件。

首次给公开字段填非 null 值也要按协议变更审查。先补生产路径的真实输入和接收端断言，核对时间、数字、可选字段、错误包络、事件登记和增量顺序。分片改动同时检查 UTF-8、大小限制、重组、写失败和取消。确认协议变化有意后才重新生成当前样本，禁止手写 JSON/JSONL 冒充序列化结果。

```sh
go -C gateway test ./internal/app -run '^TestHTTPWireFixtures$' -count=1 -update-http-wire
go -C gateway test ./internal/httpapi -run '^TestWSWireFixtures$' -count=1 -args -update-ws-wire
git diff -- crates/wing-api-client/tests/fixtures crates/wing/tests/fixtures
```

### 只读复验

日常 `make test` 包含 Go 防漂移、Rust 新旧样本读回和严格 Probe。定向复跑如下。使用 `-count=1` 绕过 Go 测试缓存，筛选 Probe 仅用于本地排查。

```sh
go -C gateway test -count=1 ./internal/app ./internal/httpapi ./internal/session ./internal/turn
cargo test --locked -p wing-api-client -p wing --test wire_contract --test memory_settings_wire --test memory_e2e --test tui_draft_e2e
uv sync --project libs/wing-probe --locked
make test-python
make test-probe GO_PROBE_STRICT=0 GO_PROBE_ARGS='scenarios/test_go_contract_openapi.py scenarios/test_go_contract_ws.py scenarios/test_frame_chunking.py scenarios/test_sdk_http_client.py'
```

历史事件登记另核对 [history_contract.json](../conversation/testdata/history_contract.json)、`TestHistoryContract` 和 [瞬态事件覆盖检查](../../../scripts/tests/test_transient_event_coverage.py)。新增公开行为还应补独立 Probe 场景，见[工程验证](../../README.md#工程验证)。
