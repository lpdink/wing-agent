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
  #606 仅批准一次合成输入替换，范围与发布原件摘要见[样本来源](gateway/internal/httpapi/OPENAPI.md#0100-读回样本来源)。现有样本和固定摘要继续受保护，禁止随当前协议更新重算。
- 失败可见性：订阅 / 取数失败不得静默死路（永久重试而无信号）；用户可见信号不能只藏在默认折叠的 UI 里。
- **注释块 ≤3 行 × ≤120 显示列**：判据、扫描面与自检都在 `scripts/ci/comment_budget.py`（`make check` 会跑：
  连续纯注释行超 3 行或任一行超宽即红）。扫描面 = `git ls-files` 的全部 `.py` / `.rs`；`///`、`//!` 文档注释与
  `/* */` 块注释不纳入，Makefile / shell / yml / toml / md 也不在射程内。只留不变量 / 为什么 / 来源（issue、PR 号），
  别写辩护式长文，也别把段落挤成 300 列的单行。少数确实需要更长 / 更宽的（类别词表见脚本的
  `EXCEPTION_CATEGORIES`：协议契约、表格式常量、逐条清单、vendored 出处）：在块内加一行带理由的
  `# wing: long-comment-ok <为什么必须长>`（Rust 用 `//`，须与块连在同一段）；全部例外一眼可查：
  `git grep -nE '^[^:]+:[0-9]+:\s*(#|//) wing: long-comment-ok'`。Go 注释由评审人工把关。
- Wing 的普通提交和 `--amend` 通过检查后，钩子只在有 `WING_SESSION_ID` 和非空 `WING_MODEL_NAME` 时补署名，
  如 `Co-authored-by: DeepSeek Flash <deepseek-flash@users.noreply.github.com>`。它经 `wing info --json` 读取
  当前会话的 `model_display_name`，归一化（大小写、空格及 `-` / `_` 等价）后命中 `.githooks/commit-msg` 的
  `MODEL_DISPLAY_NAMES` 白名单才写入；输出以白名单的大小写和空格为准，按作者和共同作者邮箱去重。
  无 `WING_SESSION_ID` 或 `WING_MODEL_NAME` 的手工终端静默跳过；展示名缺失、查询失败或不在白名单时阻止提交，
  提示 agent 先确认自己是谁、在 Wing 配置中设置规范 `display_name` 并把正规化名字加入白名单。
  空消息、合并、回退、`fixup!` / `squash!` / `amend!` 和 PR 标题不补署名；确需绕过用 `git commit --no-verify`。
  - `prepare-commit-msg` 在 Git 私有目录暂存模板正文摘要，未改模板由 Git 决定是否中止。署名插在末尾注释和 scissors 前，
    支持固定的 `core.commentChar` / `core.commentString`。注释符为 `auto` 时跳过署名。
- commit message 英文，`type(scope): description` 格式（`.githooks/commit-msg` 强制；
  新克隆先 `git config core.hooksPath .githooks` 启用钩子，PR 标题用同一份判据）。
- 0.x.x 阶段自有组件须同步升级，不留 legacy 兼容分支：不为不一致版本做兼容。
- 升级须保全用户 YAML、已验证的存量文件和安装路径。旧网关停写后由当前 Go 网关接管，禁止新旧运行时并行写入。
  变更读写逻辑时，须注明正式版本及真实写入器，用其生成的[存量样本](gateway/internal/app/testdata/v010/README.md)验证当前 Go 网关读回、续写、重启复读和冷备恢复。不能仅凭旧解析器能接受某种输入就引入类型强转。
- 存储回归须覆盖坏数据和权限拒绝。已有会话元数据损坏或不可读时，须拒绝恢复执行，禁止覆盖原件或按文件缺失回退到默认 YOLO 和工具权限。
- 审查问题分级沿用 [wing-review 技能](.agents/skills/wing-review/SKILL.md) 的 `[B]` 阻断 / `[S]` 建议 / `[N]` 备注；下文审查标准中的 `[B]` 指阻断级。

## 审查标准

Wing 0.x 要求自有组件同步升级。新增仅为已退役行为服务的识别、别名、双形态、启动或恢复提醒、重复推送、UI 或测试契约，按 `[B]` 指出具体调用链。本节 `[B]` 是对 wing-review 一般分级表的特别约定：即使只增加维护或交互成本，仅供退役行为的提醒或契约仍按 `[B]`。审查先问，在当前配套版本、全新数据、现有外部协议和正常宿主上下线状态下，这段代码还有谁需要。若唯一理由是告知用户某旧能力已消失，把说明放进一次性升级文档。禁止把保全原文件解释为复活旧功能。若当前运行也触发，分开审查是否需要保存状态、是否需要逐次播报、删除后是否会扩大权限或隐藏实际失败。真实写入器存量读回、数据无损保全、故障恢复及仍在用的外部协议要分别举证。不要因 `legacy` 等词是否出现就下结论。

评审同时核对产品边界。MCP 默认信任和跨 Session 主动选择 ACP 宿主工具是本轮已拍板的产品边界（见团队任务书决定）。在当前产品边界与 0.x 配套版本内，缺少 Wing 二次授权、未为 T3 建状态管理、普通恢复不做全史碰撞审计均不构成缺陷。要求额外机制时仍须给出正常写入器、真实数据或公开协议可达的具体例子和测量成本；正常安全缺陷或可达攻击路径仍按 `[B]` 上报。不得仅凭理论可能性把这些机制加回实现或测试。

## 内置工具声明

保持模型熟悉的工具名和参数。描述只保留调用所需的语义与限制，避免重复参数表、实现细节和防御性指令。新增回执文字须考虑每次调用的开销。

新增内置工具应通过 `InstallBuiltins` 或 `InstallMemory` 注册。`TestBuiltinDeclarations` 将真实注册的全部内置工具与 `gateway/internal/tools/testdata/builtin-declarations.json` 对比。若有意修改，在 `gateway/` 运行 `go test ./internal/tools -run '^TestBuiltinDeclarations$' -update-tool-declarations`，逐项审阅快照差异，在 PR 中说明动机和开销。快照改动会触发 `tool-schema` 标签和一条维护者提醒。
