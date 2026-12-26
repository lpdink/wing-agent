# wing-agent

Monorepo 包含 Python agent runtime 和默认 FastAPI 网关（`libs/core/wing/`，pip 包 `wing-gateway`）、Rust 客户端（`crates/wing/`，含 TUI、stdio、ACP 和编排 CLI）以及显式构建、隔离试用的 Go 网关（`gateway/`）。

**代码是唯一事实来源**：目录结构、命令面（`wing --help` / `Makefile`）、协议形状一律直接读代码，不要相信任何文档转述。

## 开发

开发门禁需要 uv、Rust stable（含 rustfmt 和 clippy）、`gateway/go.mod` 声明的 Go 工具链（最低 1.26.0）、`rg`、CPython 3.12，以及 Go race 所需的 CGO 和 C 编译器。Go 对照测试默认用本树 `.venv/bin/python`，也可用 `WING_TEST_PYTHON` 指定 CPython 3.12 的绝对路径。

```bash
uv sync --locked --no-install-package wing-cli
export UV_NO_SYNC=1
make check                       # Python、Rust 和 Go 静态检查
make test                        # 三种语言测试、Go race 和两后端 probe
make fmt                         # 三种语言格式化
make fmt-check                   # pre-commit 共用的格式检查
```

`make check` 和 `make test` 在末尾给出本轮日志目录。两后端 probe 在同一组内串行运行，共用本树构建的 Rust CLI。Go 执行报告写到本轮日志目录下的 `go/probe-go-execution.json`。CI 的 Go probe 必须保持 `GO_PROBE_STRICT=1`。排查组间并发可用 `WING_TEST_SERIAL=1`。单项复跑、覆盖率和归档路径见 [Go 网关工程验证](gateway/README.md#工程验证)。

- 改后端行为（`libs/core`、`gateway/`）要在 `libs/wing-probe/scenarios/` 加断言场景（真网关 + 假 Provider，经公开 HTTP/WS）。
- 首次给公开协议字段填非 null 值 = **协议变更**，与新增字段同等审查：值分布变化会激活从未被测过的解码分支。跨语言核对 Python 序列化形状、Go 编解码和 Rust 镜像。契约 fixture 由真实 Python 序列化生成（`libs/core/tests/test_wire_contract_fixtures.py`），不许手写 JSON 冒充。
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
- 不留 legacy 兼容分支：0.x.x 阶段不为不一致版本做兼容。