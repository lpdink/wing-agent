# Wing 0.x 退役行为与兼容代码审计清单

基线 `1cfc85756a5e0af1cfeec196761927312316c3d8`。本清单供[团队任务书](develop-followup.md)逐项处置。**先清 A，B 只收敛指定行为，C 先举证，D 作为防误删对照。** 不要求为了清空关键词删除真实用户数据、现行协议、动态工具选择或故障处理。这里没有批准改写冻结样本。

六个独立分区覆盖 Go 配置和应用、存储和会话、HTTP/WS 与运行时、Rust 界面和 CLI、Rust 协议和 ACP、SDK/Probe/构建与文档。对基线 1,423 个已跟踪文件按文件清单、关键词、结构和调用点检索，对高相关项复核了实现、消费端、测试、提交与公开评审。未跟踪目录、用户私有脚本、仓库外调用方不在范围内。未逐行证明每个 `default`、别名和错误分支的历史来源。下述路径行号均指基线。`G/` 代表 `gateway/internal/`，`R/` 代表 `crates/wing/src/`，`API/` 代表 `crates/wing-api-client/src/`，`P/` 代表 `libs/wing-probe/scenarios/`。

## 与本轮工具重构的交界

MCP 的授权是独立的产品删除项，详见[任务书第二节](develop-followup.md)。`crates/wing/src/acp/mcp/policy.rs` 整文件、信任清单和参数、`ask::allow_mcp` 与 MCP 专用的 `session/request_permission` 一并删除。ACP v1/v2 载体、MCP 连接标识、普通 Bash 的权限确认、用户问答和真实调用失败继续工作。T3 当作无状态工具来源，不为线程状态增加新约束。B1 的离线语义按普通远程宿主统一实现。

## 为什么 #606 的审查给出了相反建议

- [评审原文](https://github.com/lpdink/wing-agent/pull/606#pullrequestreview-6547008765)审的是 `c361c954`。机器人明确检查了退役名和旧网关分支，把已有工具范围缩小视为当前恢复行为，未报 B。它在[行内建议](https://github.com/lpdink/wing-agent/pull/606#discussion_r5087532540)中认为恢复提醒只有订阅首包一个出口，建议增加可查询字段或覆盖 stdio、ACP，并指出重复订阅可能重复显示。
- [最初提交](https://github.com/lpdink/wing-agent/commit/1bba6db9d5b7f9598a77a7b66d551ca9b6a5fe2c)已经加了 Gateway 恢复提示。[后续提交](https://github.com/lpdink/wing-agent/commit/09c3fc8c588d846bdeaa03d9363071ecf07485e1)补了 stdio 与 ACP，最终 PR head 是 `1168b14c`。TUI 原有 `WingEvent::Notice` 渲染就能显示，#606 在 TUI 主要删除 Todo 专用 UI、修改图片显示。不要把所有 Notice 卡片认成这次新增的兼容代码。
- [工作流](../.github/workflows/wing-review.yml#L122) 明确禁止新旧组件混用，另要求保全用户数据和安装路径。现有文字允许把发现列 B 或 S，未写明退役提醒必须阻断。`toolWarning` 对同版本的远程宿主缺席也会触发，所以只搜索退役名或 `legacy` 抓不到这个设计。新规则应审查“为什么要在每次启动或订阅重播”，并要求能举出当前实际调用方。此前已批准的一次性样本替换不构成未来许可。

## A · 可直接下发的删除或收紧项

| 编号 | 位置与触发 | 处理及配套验证 |
|---|---|---|
| A1 | [settings/sparse.go](../gateway/internal/settings/sparse.go#L96) `inactiveWarnings`、`nonemptySetting` 按名字识别非空 `hooks`、`safe_command_patterns`。`G/settings/boot.go:30,91`、`G/app/app.go:216`、`G/app/reload.go:104–110,139` 把失效说明送进启动日志与重载明细，`G/settings/document.go:134` 将其加入保存结果。 | 整条点名识别与提醒链删除，包括仅供它使用的 `BootResult.Warnings`、`warnSettings`、旧字段判空。旧键按普通未知 YAML 保留。不要让提交的新旧键复活执行行为。保留 `SaveResult.Warnings` 空数组契约和真实配置错误。 |
| A2 | A1 的测试契约散布于 `G/settings/policy_test.go:11–85`、`G/app/policy_test.go:32–34`、`P/test_go_policy.py:14–100`、`P/test_go_discovery_settings.py:28,53–54`、`R/cmd/config/write.rs:1284,1329–1346`。 | 删固定失效文案断言。用任意未知键与真实配置丢失风险验证往返、无回显、不可执行、保存回执。保留 `P/test_probe_tools_bash.py:314–331` 的 Bash 确认语义及未知字段保全，避免再引入特判。 |
| A3 | `README.md:126`、`gateway/README.md:92`、`.agents/skills/wing-cli/SKILL.md:21`、`docs/upgrade.md:158` 解释旧策略，部分明确承诺触发提醒。 | 删除运行期提醒承诺和重复指引。需要人工迁移的事实集中在升级说明。不要修改 `G/app/testdata/v010/core/config.yaml` 的旧注释。 |
| A4 | [CacheReportResponse](../crates/wing-api-client/src/models.rs#L878) 全字段 `serde(default)`，`API/client.rs:2333–2353` 专门喂入 `{}` 并当空账本成功。`G/cacheledger/report.go:80–94` 现行空报告仍有 session_id、summary、forks、calls。 | 删除旧空对象的兜底与正向测试，把缺必要结构视为协议错误。保留合法的空数组、零汇总和可空比率。无需在此决定整个 `wing cache` 去留。 |
| A5 | `R/stdio/mod.rs:474–477` 的 `ensure_gateway_running` 明示 compatibility entry point，仅查到 `crates/wing/tests/setup_preflight_e2e.rs:223` 在调。 | 让测试直用公开的 `R/cmd/common.rs:117`，删除薄别名。若发现仍承诺对外库 API，提交具体契约再决定。 |
| A6 | `scripts/capacity/report.py:507–525` 的 `NON_FLAG_ARG_KEYS`、`_replay_keys` 在缺回放键声明时猜测旧版或手写 run.json。`scripts/capacity/run.py` 已输出 `args_replayable`。 | 统一按现行声明重建命令。旧文件仍可展示时明确缺少复现信息，不能猜出错误命令。同步 `scripts/capacity/selftest.py:1686–1699`。若手写产物仍是正式输入，单独写清约定。 |
| A7 | `crates/wing/examples/render_probe.rs:581–638` 同时尝试扁平字段和 `content_blocks`，注释明确指向旧记录。[现行磁盘解码](../gateway/internal/conversation/codec.go#L169) 拒绝 assistant 派生字段。 | 仅去掉**磁盘 assistant** 的旧扁平形状。普通 user/tool 的 `content` 仍是现行输入。检查示例支持的输入源，不能按同名字段全局删。 |
| A8 | `G/settings/schema.go:62` 的 `Deprecated`、`G/httpapi/openapi.json` 的 `SettingNodeProto.deprecated`、`API/models.rs:1822`。基线声明表无值、网关无赋值、Rust 无产品消费。合成测试中的 `gateway.port_next`、`WING_LOG_DIR` 非现行设置。 | 删除这条未使用的预留通道，独立做公开协议审查。同步 `API/models.rs:2884,3009,3064,3183`、`R/config/catalog.rs:474`、`R/cmd/setup.rs:904`、`R/cmd/config/testkit.rs:49`、设置面板构造及当前 Go 生成样本。不得重算 `v010`。 |
| A9 | `R/app/replay.rs:1024–1057` 测试名声称缺 `start_line` 时回退到 1，输入实际显式传入两个 1。`R/protocol/events.rs:555–556,1405–1420` 要求必填。 | 更正测试名和覆盖声明，继续验证真实缺键失败。不要为满足旧测试名添加兼容代码。 |

## B · 明确拆除提示，分开处理当前业务语义

| 编号 | 位置与发现 | 删除边界 |
|---|---|---|
| B1 | [binding.go](../gateway/internal/session/binding.go#L240) 恢复时若显式清单部分失效或重名，记日志、生成 `toolWarning`，在 `binding` 和 `Execution` 间传递，位置 46、70、254–259、276、317。[service.go](../gateway/internal/session/service.go#L576) 每次符合过滤条件的订阅再发送一次 `notice`。 | 按产品决定删除这组恢复专用日志、跨层字符串和每次订阅重播。不要换成新字段、只提醒一次的标记或按工具名分支。保留显式清单上限、零工具、可用子集、冲突不扩权和原 metadata。宿主下线是正常状态，实际调用失败由调用路径反馈。 |
| B2 | `R/app/projection.rs:235–248` 通用 TUI Notice，`R/protocol/events.rs:866` `non_retry_warning`，`R/stdio/renderer.rs:23,265` stderr，`R/acp/translate.rs:394–397` `[Wing warning]`。后两者随 #606 扩展，现可转发其他真实警告。 | 删除对 B1 文案与重复播报的要求。审查转发通道，保留真正有现用生产者的必要故障信号。对照 `G/session/aside.go:205`、`G/session/compact.go:418`、`G/turn/tools.go:80,132` 的取消超时、压缩失败、写入结果不明等。不能删整个 `notice` 或把诊断伪装成模型回答。 |
| B3 | `G/session/binding_atomic_test.go:65,107`、`P/test_tool_restore_clients.py:36,73`、`P/test_subscribe_kinds.py`、`R/acp/translate.rs:1425`、`crates/wing/tests/stdio_one_shot_e2e.rs:363–382`、`docs/upgrade.md:145–157`。 | 远程宿主退出再恢复可在同版本复现。改为验证有效工具、未授权工具不可执行、重连无旧告警刷屏、命令输出不被污染。真实非重试错误用当前故障样本测试。不要为了过测删掉整个权限回归。 |
| B4 | `R/app/projection.rs:562–576` 明确以 old gateway 为理由，从本地快照按模型 ID 或调用名补显示名。`G/session/update.go:230` 现行网关也能合法没有 display name。 | 删除仅为旧网关保留的猜测，避免用过时显示名覆盖已清空的标签。现行空标签、不同 Provider 同调用名、重载后取消标签要单测。 |
| B5 | `R/cmd/common.rs:296–320`、`R/cmd/lifecycle.rs:134–139`、`R/cmd/run.rs:295–300` 对请求了 parent/title 但读回缺席只记日志。`API/models.rs:459–472` 提到旧网关吞字段。 | 删混版理由，逐一验证新建与认领已有会话的返回语义。认领返回实际记录。仅当证实警告只为旧端服务时移除对应日志。不要去掉真实读回或 tags 落地检查。 |
| B6 | `R/cmd/status.rs:47–68` 版本差异提醒、`R/cmd/start.rs` 复用健康网关、`R/cmd/asks.rs:208–240` 事件解码失败说明、`R/cmd/wait.rs:41–49` 与 `API/client.rs:1677` 的 404。 | 可精简“旧网关”解释。版本诊断、无 Git 的构建、已逐出会话的 404 和错误可见性都是现用行为。未发现 wait 为老网关改调另一个端点。 |
| B7 | `G/session/binding.go:88–94` 恢复时找不到原模板会选默认模板。`G/session/list.go:245` 另有展示回退。 | 单列当前配置变动问题。核查旧模板被删除且无显式覆盖时的实际工具与 YOLO。原件损坏或不可读必须拒绝执行。不要靠增加恢复提醒替代正确的绑定决策，也勿把展示回退直接套到执行路径。 |

## C · 可能有历史包袱，先查证再动

| 编号 | 候选点 | 处置依据 |
|---|---|---|
| C1 | `G/wake/aliases.go:8–73`、`G/wake/service.go:27,81,105,185,295`、`G/wake/store.go:301`。启动时规范旧 Wake 记录并处理重名。 | 这是会改变实际触发与去重的数据接管。当前注册已解析规范 ID。先按发布写入器和 `wake/testdata/python_alias.sql` 复核旧数据范围，禁止直接删后造成漏唤醒或重复触发。 |
| C2 | `G/session/list.go:314–349` 局部时间、重复时刻、ID 前缀回退，`G/observability/catalog_time.go` 的 ISO 扩展，`G/memory/types.go:159` 的 historical 时间，`G/wake/isotime.go` 的日期文法。 | **Go 自己**在 `session/journal.go:85` 写无时区时间。不可删这种布局。逐项举证周日期、逗号小数、夏令时等是否为历史接管或用户输入。 |
| C3 | `G/conversation/message.go:116` 空 sender、`G/conversation/codec.go:179` 非文本 content、`G/storage/history_json.go:13` 非有限数值读视图、`G/media/image.go:154` 历史尺寸、`P/test_tool_success_persist.py:186` 人工抹掉 `tool_success`。 | 保留合法缺值和未知成功状态，不把未知推断为成功。人工改写样本可测损坏容错，不能单独证明某正式版本曾写该形状。 |
| C4 | `G/settings/validate.go:339–383`、`G/settings/yamlvalue/value.go`、`G/scalar/scalar.go`、`G/httpapi/request_scalars.go`、`G/httpapi/request_json.go:41`、`G/observability/usage.go:209–230`、`G/httpapi/list.go:276`。旧 Python 式标量宽容、BOM、日期和缺省行。 | 分别核对 YAML、HTTP query、JSON body、磁盘四种输入。现行字符串参数、原值无损写回和有证据的数值边界继续支持。无写入器证据的类型强转不能以“可能有旧数据”作理由。 |
| C5 | `G/commands/markdown.go:17–53` 同时接受 JSON 和 YAML frontmatter，`commands_test.go` 覆盖两种。 | 属于用户写的文件格式。先核对支持范围，不能凭存在两套语法判为旧组件分支。 |
| C6 | `G/storage/testdata/python_*`、`G/sqlite/testdata/python_schema.sha256`、`G/wake/testdata/python_alias.sql`。 | 树内未找到与 `G/app/testdata/v010/README.md` 同等详细的生成记录。补正式版本、写入器和复现方式，或明确标成合成边界用例。无证据断定真伪，不能据此删除测试或重写基准样本。 |
| C7 | `R/util/program_status.rs:49–58,73–80` 的 `BlockKind::Permission/Auth` 仅补齐 OSC 词表。`crates/wing/tests/program_status_guard.rs:55–90` 约束生产方。 | 无现用发射者的预留枚举可以单独精简。它们没有触发退役提示。保留实际 Question 和终端协议测试。 |
| C8 | `G/provider/openai.go:31,75,160`、`G/turn/events.go:103`、`G/observability/metrics/events.go:44` 的 `function_call`。 | 旧外部 Provider 信号用于识别模型试图调用工具、避免误判成功。不能当 Wing 组件混用删掉。若决定不支持，仍需明确失败。 |
| C9 | `R/stdio/mod.rs:396–460` 未知旗标过滤，`R/stdio/stdin_handler.rs:74,125,622` SDK 控制消息与 no-op，`R/cmd/mod.rs` 的 `--resume-session-at` 拒绝。 | Claude SDK 外部协议。单独审视静默吞参数和成功回执的语义，不在本次清理中改变启动或批准行为。 |

## D · 文案残留、误报及保全项目

- 旧实现措辞可独立清理。`G/app/metrics_routes.go:262,284` 和 `P/test_log_context.py:22,81` 将当前请求阶段日志锁在 `[DONE] openai_compat`。`G/observability/logging/logging.go` 的格式与级别仍有现行使用者。调整时保留请求关联与阶段验证。`gateway/metrics.md:90–92` 的旧面板说明可集中到升级文档，`wing_event_bus_subscriber_errors_total` 已撤，`wing_event_loop_*` 仍有实际 Go 心跳采集。`G/httpapi/ws.go`、`G/session/session.go` 过滤的 `llm_call_finished` 仍供 stop reason 指标消费。
- `libs/wing-sdk/README.md:70`、`gateway/README.md:102` 提及混版忽略图片。`R/protocol/events.rs:36–48,1246,1548`、`R/protocol/attribution.rs:18,40`、`R/protocol/client_request.rs:68,142`、`API/client.rs:242`、`API/tool_host.rs:59` 的旧来源、旧字段负向断言和注释可按当前协议改写。`R/shared/tips.rs:7`、`R/ui/cells/notice.rs:3`、`R/app/tests/welcome.rs:71` 的旧 UI 描述没有对应生产兼容分支。
- Python 运行时旧出处还见 `P/test_compact_tool_call_without_id.py:3`、`P/test_read_media.py:55`、`P/test_session_id_isolation.py:4`、`P/test_probe_context_resources.py:4`、`P/test_tool_hot_switch.py:41,106`、`P/test_subscribe_kinds.py:7`、`P/test_probe_context_cache_forks.py:36`、`libs/wing-probe/wing_probe/history/{invariants.py:549,view.py:46,467,601}`、`wing_probe/compact.py:27`、`libs/wing-probe/tests/{test_history_view.py:38,test_redline_assertions.py:8}`、`libs/wing-sdk/wing_sdk/tools/__init__.py:7`。删过时内部指针，保留黑盒语义验证。`scripts/perf/ab.py:1399` 的 legacy 测试实际检查可选阈值，PyPI `/legacy/` 是现用上传端点。
- 完整保留 YAML extras、备份、解析失败、密钥无法回填和错位丢失告警，见 `G/settings/document.go:117–145`、`settings/secrets.go:151–165`。保留存量 JSONL/gzip、SQLite 迁移、memory schema 拒绝覆盖、媒体、精确整数以及 `G/app/testdata/v010` 和 Rust `tests/fixtures/v010` 的读回验证。按 [AGENTS.md](../AGENTS.md#开发) 与 [OPENAPI.md](../gateway/internal/httpapi/OPENAPI.md) 执行。
- `R/protocol/history.rs`、`R/protocol/media.rs`、`R/app/replay.rs`、`R/ui/cells/{thinking,tool_call}.rs` 的来源、计时和未知调用通用显示是当前重放需求。`R/acp/wire.rs` 的 ACP v1/v2、`R/acp/ask.rs` 的客户端能力协商、`R/acp/mcp/transport.rs` 的 T3 载体、`R/gateway/client.rs` 的 `session_list_watch` 能力、OpenAI/Anthropic 投影均有当前用途。不能把所有可选值、`Unknown` 或能力协商一并删除。
- `R/cmd/discover.rs`、`R/util/wing_home.rs`、`R/config/store.rs`、`scripts/ci/smoke_wheels.py` 和当前安装入口属于有效部署路径。未发现需复活的退役内置工具、旧命令路由或旧模板参数别名。现行 `int`、`/ss`、`/config`、`/set` 等入口与拒绝已删除拼写的测试分开处理。

后续 PR 请在描述中对照编号列明处置、保留理由及验证。若改动只删掉提示，却让旧字段继续生效、删掉显式授权上限、隐藏正在发生的错误或动了用户文件，清理不算完成。
