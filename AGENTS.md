# wing-agent

## 项目结构

- `gateway/` 是唯一网关与 Agent 运行时，Go 模块的入口在 `gateway/cmd/wing-gateway/`。
- `crates/wing/` 提供 Rust TUI、stdio、ACP 和编排 CLI，`crates/wing-api-client/` 实现客户端协议。
- `libs/wing-probe/` 是独立的 Python 测试工程，通过相对路径依赖 `libs/wing-sdk/`。工程回归在 `scripts/tests/`。

**代码是唯一事实来源**。直接查实现、`wing --help` 和 [Makefile](Makefile) 核对目录、命令和协议。

## 开发

原生开发用 Git、Make、Rust stable 和 [go.mod](gateway/go.mod) 声明的工具链（Go 1.27.5 起）。在根目录 `make build`，`make run` 启动客户端，`make gateway` 前台启动网关，`make install` 安装两个命令。这些目标无需 Python。运行前确认数据目录和端口，CLI 会复用已运行的健康网关。

完整门禁另需 rustfmt、clippy、`rg`、uv、Python 3.12 和 race 所需的 CGO 与 C 编译器。每棵工作树单独准备环境，虚拟环境在 `libs/wing-probe/.venv`。

```bash
uv sync --project libs/wing-probe --locked
make check                       # 各语言静态检查与工程脚本自测
make test                        # SDK、工程、Rust、Go、race 及严格 Probe
make fmt                         # 三种语言格式化
make fmt-check                   # pre-commit 共用的格式检查
```

`make check` 和 `make test` 输出本轮日志目录，后者的 `go/probe-go-execution.json` 记录逐节点执行结果。CI 保持 `GO_PROBE_STRICT=1`，排查并发可用 `WING_TEST_SERIAL=1 make test`。详见[工程验证](gateway/README.md#工程验证)、[协议维护](gateway/internal/httpapi/OPENAPI.md)和[发布](gateway/README.md#发布与恢复)。

- 改网关行为要在 `libs/wing-probe/scenarios/` 加断言场景（本树真网关 + 假 Provider，经公开 HTTP/WS）。隔离 HOME、WING_HOME、会话根和端口，清除继承的编排身份，不接触用户网关和数据。
- 首次给公开协议字段填非 null 值与新增字段同样审查，核对 Go 编解码、Rust 镜像、SDK 和其他消费端。当前契约样本由真实 Go 序列化生成，不手写 JSON，不覆盖 0.10.0 读回样本。
- 失败可见性：订阅 / 取数失败不得静默死路（永久重试而无信号）；用户可见信号不能只藏在默认折叠的 UI 里。
- **注释块 ≤3 行 × ≤120 显示列**：判据、扫描面与自检都在 `scripts/ci/comment_budget.py`（`make check` 会跑：
  连续纯注释行超 3 行或任一行超宽即红）。扫描面 = `git ls-files` 的全部 `.py` / `.rs`；`///`、`//!` 文档注释与
  `/* */` 块注释不纳入，Makefile / shell / yml / toml / md 也不在射程内。只留不变量 / 为什么 / 来源（issue、PR 号），
  别写辩护式长文，也别把段落挤成 300 列的单行。少数确实需要更长 / 更宽的（类别词表见脚本的
  `EXCEPTION_CATEGORIES`：协议契约、表格式常量、逐条清单、vendored 出处）：在块内加一行带理由的
  `# wing: long-comment-ok <为什么必须长>`（Rust 用 `//`，须与块连在同一段）；全部例外一眼可查：
  `git grep -nE '^[^:]+:[0-9]+:\s*(#|//) wing: long-comment-ok'`。Go 注释由评审人工把关。
- commit message 英文，`type(scope): description` 格式（`.githooks/commit-msg` 强制；
  新克隆先 `git config core.hooksPath .githooks` 启用钩子，PR 标题用同一份判据）。
- 0.x.x 不维护混用不同版本的运行时分支。升级须保全用户 YAML 和已有数据，历史读回、接续写入和冷备恢复均须验证。
