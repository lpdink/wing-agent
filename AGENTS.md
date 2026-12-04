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
- commit message 英文，`type(scope): description` 格式（钩子强制）。
- 不留 legacy 兼容分支：0.x.x 阶段不为不一致版本做兼容。