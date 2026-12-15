# wing-agent

Monorepo：Python agent runtime（`libs/core/wing/`，pip 包 `wing-gateway`）+ Rust 前端（`crates/wing/`，`wing` 二进制：TUI / stdio / ACP / 编排 CLI）。FastAPI 网关经 HTTP/WS 驱动 runtime。

**代码是唯一事实来源**：目录结构、命令面（`wing --help` / `Makefile`）、协议形状一律直接读代码，不要相信任何文档转述。

## 开发

```bash
uv sync                          # Python 环境
make test                        # Python + Rust + probe 全部测试
make check                       # 静态检查（ruff/ty/vulture/fmt/clippy）
make fmt                         # 格式化
```

- 改后端行为（`libs/core`）要在 `libs/wing-probe/scenarios/` 加断言场景（真网关 + 假 Provider，经公开 HTTP/WS）。
- 首次给公开协议字段填非 null 值 = **协议变更**，与新增字段同等审查：值分布变化会激活从未被测过的解码分支。跨语言核对 Python 序列化形状 ↔ Rust 镜像——契约 fixture 由真实 Python 序列化生成（`libs/core/tests/test_wire_contract_fixtures.py`），不许手写 JSON 冒充。
- 失败可见性：订阅 / 取数失败不得静默死路（永久重试而无信号）；用户可见信号不能只藏在默认折叠的 UI 里。
- **注释块 ≤3 行**（`make check` / `scripts/ci/comment_budget.py`，判据与自检都在那里）：连续纯注释行超过
  3 行判红（Python `#`、Rust `//`；`///` / `//!` 文档注释不纳入）。只留不变量 / 为什么 / 来源（issue、PR 号），
  别写辩护式长文。少数确实需要更长的（协议契约、表格式常量、逐条清单、vendored 出处）：在块内加一行带理由的
  `# wing: long-comment-ok <为什么必须长>`（Rust 用 `//`）；`git grep -n long-comment-ok` 列出全部例外。
- commit message 英文，`type(scope): description` 格式（`.githooks/commit-msg` 强制；
  新克隆先 `git config core.hooksPath .githooks` 启用钩子，PR 标题用同一份判据）。
- 不留 legacy 兼容分支：0.x.x 阶段不为不一致版本做兼容。