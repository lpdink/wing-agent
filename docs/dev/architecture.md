# 架构与数据流

## 三层结构

```
Frontends (wing 二进制)          Gateway (FastAPI)          Runtime (Python)
─────────────────────           ─────────────────          ─────────────────
TUI 模式（默认，ratatui）   ──►  GatewayServer          ──►  WingRuntime（协调者）
stdio 模式（wing -p，NDJSON）◄─  · routes/session/system     ├─ SessionManager（多会话）
                                 · routes/health/ws          ├─ SessionStore（持久化）
GatewayClient(WS) + ApiClient    · auth（opt-in）            ├─ ContextManager（压缩/回退）
                                                             └─ EventBus（事件路由）
```

- **Runtime** 是服务层协调者，本身不实现业务：路由 handler 只做参数校验 + 构造响应，逻辑下沉到 `Session` / `ContextManager`（PR #14）。
- **Gateway** 是 FastAPI 进程，持有 `EventBus` 订阅，把 Runtime 产生的事件经 WS 推给已订阅客户端。
- **Frontends** 都在 `wing` 二进制里，共享同一套 Gateway + Runtime。

## 网关启动与配置

启动路径是**永不抛的两段式**（细节见 [settings.md](settings.md)）：`config/boot.py::boot_config()` 读
`$WING_HOME/core/config.yaml` 并给出四种结局之一（文件缺失并写出由声明生成的模板 / YAML 语法错 /
校验不过 / 成功）——任何意外都收敛成一条可展示的 problem（最外层兜底），网关**不再因配置非法而退出**。
`boot.ok` 为真 ⇒ 正常模式（建 `WingRuntime`、注册逐出 / 归档 job、加载 hooks / prompt commands）；否则
**降级启动 = setup mode**。

- **setup mode** 仅放行[HTTP API 中列出的路径](http-api.md#配置不可用时的降级面setup-mode)，
  其余 HTTP 请求返回 **503 `error="setup_mode"`**。`/ws` 在 accept 之前以 1013 关闭。
  鉴权收紧为 **loopback-only 免 key**（非 loopback 403）。
- **`server.runtime` 恒非 Optional**：setup mode 下是只服务保存事务的替身（其余访问 →
  `SetupModeError` → 503 安全网），所以路由层没有一处 Optional 分支。
- **就地转入正常模式**：`POST /api/settings/set` 写出一份合法配置后调
  `GatewayServer._enter_operational()`（六步、幂等：`config.yaml` → `log level` → `prompt commands`
  → `runtime` → `background jobs` → `auth`），**不重启进程**；任一步失败 ⇒ 停在 setup mode、
  文件不回滚、回执如实报明细。**反向不成立**：正常模式永不退回 setup mode（外部改坏文件 +
  `/api/system/reload` 仍是"报错 + 保留旧配置"）。
- **三种前端形态共用一次预检**（`GET /api/settings/status`）：TUI 在 WS 连接前预检，配置不可用则先跑
  **无 session 的 setup 循环**（向导，同一个设置面板 + 问题清单首屏）；stdio（`wing -p`）与 ACP 把
  problems 打到 stderr 并以 **78（`EX_CONFIG`）** 退出（stdout 只承载协议帧）。

**配置生效**有两条管道，落点不同但实现只有一份：

| 场景 | 实现 | 明细名字（**对外契约**） |
|---|---|---|
| 已在正常模式，保存 / `/api/system/reload` | `system.reload_system()` | `config.yaml → hooks → prompt commands → provider → skills & rules → log level`（只许在末尾追加） |
| setup mode 保存后转入正常模式 | `GatewayServer._enter_operational()` | `config.yaml / log level / prompt commands / runtime / background jobs / auth` |

逐项独立 try/except：config 项失败立即中止（后续项不再尝试），其余项失败继续；**失败不回滚文件**
（配置本身是合法的），回执按 `ReloadResult` 逐项上报。provider 池的 retire 语义使热重载对在途请求透明
（见下节）。

## 数据流（一次对话）

```
用户输入
  → HTTP POST /api/session/send
  → WingRuntime → Session.agent loop（LLM 调用 + 工具并发执行）
  → 产生 ReAct 事件 → EventBus
  → Gateway 经 WS 推给订阅者
  → 前端 handle_event → 状态变更 → 渲染
```

工具调用经 `asyncio.gather` **并发执行**（PR #33）；工具结果以 `tool_call_id` 精确回填，避免并发 Ask 时的饥饿（PR #37）；超长结果内置截断（头尾保留 + 全文落临时文件，PR #19，见 `tool_result_truncate` 配置）。

工具参数 JSON 解析是容错契约（`provider/base.parse_tool_args`，**永不抛**）：笨模型吐出非法 args（尾逗号、非 object 等）时不触发整轮重试——那会丢弃已生成的 thinking/content/tool call——而是置 `arguments={}` 并在 `ToolCall.arguments_error` 记录错误现场（含完整原始文本），`ToolExecutor` 见它短路执行（不走工具、不走 hook），把错误作为工具结果回灌给模型自纠。回放时该 call 序列化为 `{}` 参数，教学信息由 tool result 承载。

## 四种前端形态

### 输出的失败契约（四种形态共用）

stdout 的下游随时可以走（`wing ps | head`、`| grep -q`、编排器把管道关掉）。两个开关都在 `util/sigpipe.rs`，谁在哪装：

- **流式前端**（stdio / ACP / 编排 CLI）：`main` 在解析参数之前把 SIGPIPE 恢复成默认处置（Rust 运行期默认 `SIG_IGN`）。读端一走，内核在 `write` 里终止进程（shell 看到 **141**，与 `seq` / `grep` 一致）——`cmd` 下的 `print!` / `println!`、stdio 的帧口、clap 的帮助输出都不再各自把 EPIPE 翻成 panic（101 + 回溯）。判定成败时配 `set -o pipefail`：141 的意思是「消费者走了」，不是 wing 出错。（仅 unix：非 unix 平台没有 SIGPIPE，写关闭的管道仍是普通 `EPIPE` 错误路径。）
- **终端 owner**（TUI / 首次运行向导）：处置相反。它的 stdout 是 tty（只会 `EIO`），进程里会撞上 EPIPE 的是**别的**管道——剪贴板 helper 的 stdin、stdin 接驳的 stop pipe；那几处把 `Err` 当可恢复错误（换下一个 helper / 落回 OSC52），而终端 owner 无论如何得活着把 raw 模式与鼠标上报关掉。所以 `TuiSessionGuard` 在会话期设回 `SIG_IGN`、退出时恢复。

只影响**管道 / FIFO**：socket 写走 `MSG_NOSIGNAL`（macOS `SO_NOSIGPIPE`），WS / HTTP 的对端关闭仍是普通的 `EPIPE` 错误。新前端照这两条归类。

### TUI 模式（默认）

`wing`（无 `-p`）进入 ratatui 事件循环。核心是 `App` 状态机：

- 用户操作 / 命令 → `AppIntent`（意图，无副作用）→ `runner.rs` 执行（发起 HTTP/WS）；
- WS 事件 → `handle_event()` → 状态变更 → `draw()` 渲染。

斜杠命令大多被前端拦截转 HTTP（如 `/compact`→`POST /api/session/compact`）；`/clear`、`/copy` 纯前端本地处理；用户 `.md` prompt 命令展开为文本后作为普通消息发送（见 glossary「命令」）。

**状态栏用量与退出摘要**：状态栏的输入 / 输出 / 缓存命中累计以 `sync_session.usage` 快照为基线（attach / 切换 / 恢复都赋值，此后 live `llm_call_metrics` 加增量——resume 不再从 0 累起），基线只用 WS 快照而不用 HTTP `/api/session/info`（两个通道无定序）。任意正常退出（含双击 Ctrl+C）在终端恢复后打印一份退出摘要（`cmd/exit_summary.rs`，复用 CLI 表格引擎）：本地素材（墙钟 / 状态栏累计）来自 `run_app` 的返回值，服务端账本由 TUI 入口在恢复**之后**另取（2s 有界——不响应的网关只降级、不冻结画面；读数分三态：完整 / 网关可达但没带账本 / 不可达，注记各自说明）。摘要只属于 TUI 形态——stdio / ACP 的 stdout 是协议通道，由 `tests/exit_summary_shape.rs` 守门（含 `cmd/mod.rs` 内必须落在 `run_tui` 的函数级判定）。

**流式增量渲染**：Reasoning / assistant 长文本的 delta 不再每帧全量重渲染（O(n²) 整轮）。`render/markdown/stream.rs` 的 `StreamingRender` 把流式文本切成 markdown 块——已闭合块渲染一次提升为不可变稳定前缀，每帧只重渲染活动尾部；未闭合代码块走行级缓存（Content 保留 syntect 有状态高亮、Thinking 永久 plain）。`CachedCell` 的流式分支不 bump generation（细粒度失效），渲染循环对预折行 cell 直接逐行 blit（去 `Paragraph` Composer 与 clone），高度 O(1)。WS 事件只置脏，draw 由 16ms 帧间隔合帧（输入旁路节流）。turn 结束 `finalize` 全量对账兜底任何增量漂移。基准与对账矩阵：`crates/wing/benches/stream_render.rs`、`tests/stream_render_{reconcile,throughput}.rs`（512KB 平均帧 18.2ms→13µs，p99<0.6ms，支撑 3000 tokens/s）。

**工具参数（`tool_call_stream`）是同一模式的第二个实例**：片段追加退化为 O(1)（只 push + 置 dirty），解析 / 语法高亮 / 渲染缓存失效推迟到帧边界每格至多一次（`CachedCell::compute_*` → `flush_pending_args`；`is_final` 与权威 args 强制冲刷）——旧的 per-fragment 全量重解析是 O(n²)，会把 256 有界事件通道顶满。基准：`crates/wing/benches/tool_args_stream.rs`（append ~20–40ns/片段且与 payload 无关；帧成本 ∝ payload、每帧一次）。

**终端差分与 VS16 表情符号（issue #181）**：`Terminal::draw` 只发「变过的格子」，而 `CrosstermBackend` 用 `x == last.x + 1` 判断相邻（假设上一个符号只推进了 1 列）。ratatui 0.30 的 `BufferDiff` 对 VS16 表情符号（基字符 + `U+FE0F`，`unicode-width` 与 `Buffer::set_stringn` 都认它是 2 列）会**额外重发它覆盖的尾随格**（上游对「终端不清尾随格」的 workaround）⇒ 那格以及它之后整行都被打印到右一列；偏位后的写入压到中文宽字的半格上时，终端把该宽字**整字**清空 —— 屏幕上「某个字缺一块」，而缓冲区一直是对的（所以选中/复制正常，focus 或 resize 触发的整屏重绘也能让它回来）。

修法：每帧渲染完、交给 ratatui 做 diff 之前，逐格把「symbol 含 `U+FE0F` 且 `cell_width() > 1`」的格子钉上 `CellDiffOption::ForcedWidth(真实列宽)`（`ui/emoji_width.rs`；与 `ui/chat_view/link.rs` 的 OSC8 注入同一手法、同一条规矩——forced 值必须是终端真正推进的列数）。钉住后这些格子走 diff 的**普通宽字分支**（尾随格与 CJK 一样被跳过），同一行里再也不会出现「紧跟在宽字后面、却按相邻写」的格子。**这条规矩只有一把尺**：`render::markdown::symbol_width`（= ratatui 的 `CellWidth`，即 unicode-width + 半角片假名浊音符补偿），OSC8 注入的走格与钉宽、buffer 文本走格（`ui::selection::grapheme_width`）、这个 pass 全用它——用纯 `unicode-width` 量 `ｶﾞ` 会少算一列，同样的漂移就回来了。代价：这条路径上等于关掉上游对 VS16 的清尾随格 workaround，即把 VS16 表情符号降级为与 CJK 宽字同一种行为（布局本来也按 2 列算）；上游 ratatui#2721 已把 backend 的相邻性判断改成按上一格的真实宽度（`x == p.x + cell_width()`，crossterm/termion/termina 三处），等含它的版本发版后可重新评估移除这个 pass——**判据是可观测的**：`crates/wing/tests/vs16_row_drift.rs` 的 drift 臂（未打 pass 的那一臂）转 clean 即说明上游已修好。**不要**用「回合结束强制整屏重绘」兜底：闪屏，且 `needs_full_redraw` 与 `images.invalidate()` 绑定，会连带把图片全部重编码。两个绘制面（TUI 主循环、首次运行向导）都经 `tui::draw_frame`（唯一的出帧口）走这个 pass；回归测试 `crates/wing/tests/vs16_row_drift.rs`（真 `Buffer::diff` + backend 相邻性规则 + 终端网格模型，断言「终端网格 == buffer」）。

### stdio 模式（`wing -p`，PR #1）

无 human-in-the-loop 的头模式，**兼容 Claude Code 的 NDJSON 协议**——把 `wing` alias 为 `claude` 即可接入现有编排生态。

```bash
wing -p "列出文件"                          # text（默认）：仅输出最终结果
wing -p "列出文件" --output-format json      # json：单个 result 对象
wing -p "列出文件" --output-format stream-json  # 实时 NDJSON 流
```

`stream-json` 消息类型：`system/init`（tools/model/cwd）· `assistant`（content blocks + usage）· `user`（tool_result blocks）· `result`（终止信号：累计 usage / turns / 耗时）· `stream_event`（`--include-partial-messages` 下的增量帧，见下）。支持 SDK 双向 stdin 握手（`--input-format stream-json`）。**未识别的 `--xxx` 参数被静默忽略**，确保外部编排层传递的 Claude 专有参数（如 `--permission-mode`）不报错。

`--agent <name>`（名字来自 `wing agents`）选会话的 agent 模板（缺省 = 网关默认，与 `wing run --agent` 同词汇同口径）：只作用于创建路径——resume / 收养既有 `--session-id` 时它不生效（会话保持自己的 agent，日志记一条 warning）。

**终态帧（一轮的收口）**：`result` 是每轮的终止信号，来源有三个——正常 / 失败轮的 `turn_result`；被打断轮次的**合成**终态帧（后端对被打断的轮次不发 `turn_result`）；以及**轮末信号 `done` 之前本轮一个终态帧都没有**时补的失败终态帧（`subtype=error_during_execution`、`errors=[本轮后端 `error` 的原文]`（没有 `error` 时用一句兜底文案说明「这一轮没有终态帧」）、不带 `result`、退出码非零；text 模式的错误文本走 stderr，stdout 只有协议帧）。第三条是 #246 的收口：`done` 覆盖 `run_turn` 的**全部**收口路径（唯一例外是被打断的轮次——取消从 `except Exception` 之外逃出 `run_turn`，那条路径由 `interrupted` 的合成帧收口），而 `agent/core.py::_run` 的兜底 except 只发 `error` + `done`、不发 `turn_result`，只认 `turn_result` 会让一次性流程在 WS 保持打开时永久等下去。账本以轮为单位，在**三个关轮点**各自归零（`turn_started`；`done`；`interrupted`——后端对被打断的轮次既不发 `turn_result` 也不发 `done`）：兜底路径可能在轮边界之前就崩（连 `turn_started` 都没有），被打断的轮次前面可能还有一轮的终态帧没等到 `done`，这两种形状都要能从零记账。本轮已有终态帧之后再收到 `done` 只关轮、**不**再报一次「本轮结束」（否则常驻模式下一条迟到的 `done` 会替下一条消息的轮收口，提前退出并丢掉那一轮的输出）。

**同一族仍会挂起的路径**（都不在 #246 的修复面内，登记在此以免被当成"已经没有了"）：① 空 content 投递——后端 `run_turn` 对空输入直接 return，不发任何事件；② worker 被 `BaseException` 掀翻——见上文 `_on_worker_done` 的已知边界，连 `done` 都没有；③ 网关静默失联——WS 保持打开但不再有事件。另外两条**不是** stdio 的问题，但值得放在一起看：④ 帧级 `error`（`gateway/routes/ws.py` 在 `runtime.post` / 帧校验失败时直发 `ErrorEvent`，两者都没有）只作用于**经 WS 上行**的前端（TUI / ACP 各自把 `error` 当终态），而 stdio 的上行一律走 HTTP（`POST /api/session/send`），失败在那里就响亮返回；⑤ 常驻模式下一次兜底收口（`error` + `done`、无 `turn_started`）会把驱动侧的在飞标记清掉，若此时 stdin 已关闭，进程按失败码收口——要走到"消息还排在 inbox 里却被丢弃"的场景，前提是 `run_turn` 在 `inbox.get()` 之前就抛异常（现实几乎不可达），且此刻的观感是**响亮的失败**（失败终态帧 + 非零退出码），不是静默丢输出。

**流式增量**（`--include-partial-messages`）：置位时，每条 assistant 消息的快照帧（`assistant`）之前先逐条输出 `stream_event` 帧（`SDKPartialAssistantMessage` 形状：`{type, event, parent_tool_use_id:null, session_id, uuid}`，`event` 是 Anthropic SSE 的 `RawMessageStreamEvent`）——`message_start`（含 `message.id`）→ 每条块的 `content_block_start` / `content_block_delta`（`text_delta` / `thinking_delta`；tool_use 的 `input_json_delta` 是 provider 侧增量原样透传，`is_final` 收口块）→ `content_block_stop` → `message_delta`（stop_reason / output_tokens 与快照帧同值）→ `message_stop`。要点：

- **id 一致性（硬要求）**：`message_start.message.id` == 同一消息快照帧 `message.id`（消费方的流式/快照去重键）。跨帧关联在渲染器本地完成（`crates/wing/src/stdio/stream.rs`）：首增量铸 `msg_<hex>`、快照帧复用它产出 `message.id`（跨帧关联只发生在渲染器本地——核心事件面无需携带消息 id）；
- **帧序**：流式收口先于快照帧（SDK 契约：最终完整消息仍会作为独立消息到来）；**打断轮与错误轮的终态帧之前也会先收口**（不留悬空 `message_start`，合成 `result` 帧仍是最后一条）；轮边界（`turn_started`）防御性收口，跨轮不泄漏；
- **多消息/多轮**：一轮可含多条 assistant 消息，各自独立 `message_start…message_stop`（按 deltas→快照帧边界切分）；无增量的消息不伪造流式帧；
- **零行为变化**：不带 flag 时 delta 不产帧、快照 id 仍是 `msg_{事件 uuid}`（逐字节不变）；该 flag 只在 `--output-format stream-json` 下有意义（其余输出形态记一条 warn 说明），且只服务 stdio 模式（子命令路径显式拒绝，不静默忽略）。

**常驻多轮**（`--input-format stream-json` + `--output-format stream-json`，SDK 系消费方的 prompt 队列形态）：进程长开，**终态帧只结束当前轮**——`result`（含被打断轮次的合成终态帧）之后进程继续等 stdin 的下一条消息或 EOF：

- 轮间 / 轮中投递的 `user` 消息**不丢弃**：逐条转发 `POST /api/session/send`，由网关 inbox 决定 steer（并入当前轮）还是排队（成新轮）。投递失败（网关不可达等）响亮失败：stderr + 非零退出——编排器在等这一轮的输出，静默继续等于让它挂死；
- **stdin EOF = 收尾**：空闲 → 立即退出；有在途轮（含刚转发、轮还没起，以及首轮 prompt）→ 等该轮终态后退出；**退出码 = 最后一轮结果**（成功 / 被打断 = 0，失败轮 = 非零；逐轮权威状态在各自的 `result` 帧里）。在轮中被排队、当前轮结束才轮到的那条消息**不再等待**（消费方关 stdin 即表示不再关心后续输出）；WS 断开仍按现状 FAILURE 退出；
- 空文本消息不发（后端对空 content 不起轮、不发终态帧，发了只会让 EOF 收尾等一个不存在的终态）；
- 每轮边界由后端的 `turn_started` 事件给出（渲染器的相位账本据此重置）；control_request 应答纪律（`initialize` / `interrupt` / 未知 subtype）与逐轮 `result` 帧不变；
- **行为不变的部分**：text/json 输出模式与非 stream-json 输入一律保持一次性语义（`json` 的契约仍是「单个 result 对象」）；`-p` 给 prompt 时它是首轮，stdin 后续消息仍成新轮。

会话身份与会话恢复（SDK 系消费方自带 id 的用法）：

- `--session-id <id>`：**create-or-adopt**——该 id 不存在则以它建会话（编排方自己生成的 UUID / 任意安全 id 就此生效），已存在则收养既有会话（同 resume 语义：模板与 workspace 来自 metadata、`agent` 覆盖只应用 resume 子集）。与 `-r/--resume` 互斥。**id 在同一个文件系统上只对应一个会话**：大小写 / Unicode 归一化不敏感的文件系统（macOS APFS 默认 / Windows NTFS）上，`team-a` 与 `Team-A` 是同一份日志——网关按**磁盘真名**回应（日志留一条 warning），stdio 侧发现"请求 id ≠ 回应 id"即拒绝继续（`session_id_mismatch_error`），绝不静默换 id；
- `-r/--resume <id>`：恢复既有会话，`--model` / `--effort` / `--tools` 作为参数覆盖生效（与创建路径同语义、同持久化）。`--model` 的值是 **model_id**（引用词；网关未命中回 400，绝不猜 / 不回落），`--provider` 已删除（provider 不是引用维度——模型由 id 唯一确定）。`--agent` / `--system-prompt` / `--append-system-prompt` / `--max-turns` **不生效**（选模板会改请求前缀，与后三者同属创建期语义；会话保持自己的 agent，日志会记一条 warning）。`--tools` 走的是运行期热切换：**链非空时声明集冻结**（请求里仍是老 tools，KV cache 不碎），改动以 System Reminder 告知模型；链空或压缩后同步到新声明集。**aliases**：`-r <别名>`（同文件系统的大小写 / 归一化变体）按**磁盘真名**恢复并在 stderr 的 `session_id:` 行回显真名、日志留 warning——与 `--session-id` 的 create 路径**故意不同**（那条会硬拒绝别名：create 可能"新建"，一个名字不能有两种命运，而 resume 只可能"恢复"，按真名继续是确定的）；
- `--resume-session-at`：wing 没有会话截断能力，**出现即非零退出 + 明确文案**（绝不静默忽略——被忽略会让编排方以为上下文已回退，与 wing 的实际状态错位）。

> 在后台执行 `wing -p "request" > /tmp/result.md` 等价于调度了一个拥有任意命令执行权限的子 agent。多 agent 不易驾驭，yolo 本身危险，编排者应审慎使用。

### ACP 模式（`wing acp`）

stdio 上的 **Agent Client Protocol（ACP）v1** agent 服务端：把本机 wing 网关桥接给
Zed / omnigent 等 ACP 客户端（前者配在 `settings.json` 的 `agent_servers`）。一个进程
服务多个会话——单条 WS 连接的事件按 `meta.session_id` 分流到每会话通道，同会话的
`session/prompt` 串行化（第二个排队等前一个终态）。

`wing acp` 的 stdout 只承载 ACP 帧（日志与其它形态同走 `$WING_HOME/tui/logs/`），实现
ACP 会话全生命周期与流式映射：`initialize`（固定回 v1 + 能力广告）、`session/new`（用客户端
`cwd` 建 wing 会话，应答后补 `available_commands_update`）、`session/prompt`（wing 事件 →
`session/update`：文本 / 思考分片、工具卡片、diff、标题、用量）、`session/cancel`（→
`/api/session/interrupt`，在途轮次回 `stopReason: cancelled`）、`session/list`、
`session/load`（历史回放）/ `session/resume`、`session/close`、`session/set_config_option`
（模型热切换）。Ask 走 permission / elicitation / 回退三径（`ask.rs`）。网关拒绝定向答复时，
ACP 在日志记录会话及答复请求 ID，`session/prompt` 继续等待当前轮次的终态。映射规则与并发/收尾
语义见 `crates/wing/src/acp/`（`translate.rs` 纯函数映射 + 单测，`session.rs` 的 SessionHub）。

### 编排 CLI（`wing run` / `wait` / `ps` …，PR #64）

面向脚本与外部编排器的非交互子命令，全部走 HTTP；`--json` 输出可直接被 agent 消费：

- `wing run [--agent <name>] "<prompt>"`：建会话（`--agent` 选模板，缺省 = 网关默认模板）+ 发送 prompt 后**立即返回 session id**（非阻塞）；在 agent 的 shell 里（`WING_SESSION_ID` 有值）发送请求带 `origin_session_id`（**只报事实**：正文原样，网关在模型请求序列化时前缀一行 `[wing] comes from wing session: <sid>`；回答 ask 的 `--tool-call-id` 不报——[session-lineage.md](session-lineage.md) §1.2）；`wing wait <sid>…` 阻塞至会话进入 idle/inactive（HTTP 轮询 + WS `TurnResult` 双通道，`--timeout` 兜底）。事件流终止（帧超限 / Close 帧 / 读错误）时**立即报错退出**（stderr 含关闭原因与未完成 session，非零退出码）——不空转、不静默降级为纯 HTTP 轮询；细节见 `gateway/client.rs` 的 `CloseReason`；
- `wing ps [--all] [--tag T] [--parent SID] [--flat] [--tree] [--watch] [--json]` / `wing info <sid>`：
  会话列表 / 单会话运行时信息（model、tools、tokens、status、parent）。人类输出默认是
  **一层一个任务 + `CREW` 列**（`--parent` 只列该会话的直接子、`--tree` 血缘树、`--flat`
  平铺，`--json` 是机器面）；
- `wing tail|head <sid> -n N -t <element>[,…]`：消息窗口（类 Unix head/tail；平铺元素模型——`-t` 逗号分隔 / 可重复即**并集**（`user,content` = 用户文本 + 助手文本，其余元素一个字节都不出），元素取 user / assistant（= reasoning+content+tool_call）/ reasoning / content / tool_call / tool_result，输出侧按同一元素集剥离，文本与 `--json` 一致（例外：tool_result 文本模式为 500 字符 peek、`--json` 为存储全文；`all` 保持原样 payload 且是唯一渲染「角色无元素归属」行——如 rewind 哨兵——的视图）；未知取值由 clap 报错，不静默降级为不过滤）；
- **控制面补全**（TUI 已有而 CLI 缺失的语义，日常运维不必再手搓 curl）：
  - `wing new [--workspace] [--agent] [--tag]` / `wing resume <sid>` / `wing update <sid> [flags]`：建空会话（`--agent` 选模板、workspace 默认 cwd、标签创建即带标）、显式水合（打印状态摘要）、**部分**状态更新——只发显式给出的字段（`--model` 是引用词 `model_id`；`--agent` / `--title` / `--thinking` / `--effort` / `--yolo` / `--workspace` / `--tools`（全量替换）；一个字段都不给即在发请求前拒绝）；
  - `wing branches <sid>` / `wing fork <sid> --at <uuid>` / `wing rewind <sid> --to <uuid>`：消息节点导航——`branches` 给出可回退 / 分叉的 uuid（表格 + `--json`，uuid 不截断），`fork` 产出新会话 id + draft、`rewind` 把当前会话截回目标之前，两者都把目标消息文本作为 **draft** 回吐（目标不在新 / 截断后的链里，供调用方重发）；`current` 是哨兵（fork = 全链拷贝，rewind = 文档化 no-op）；
  - `wing interrupt <sid>`（可见别名 `int`）/ `wing compact <sid> [instruction]`：中断在飞 turn / 手动压缩（`instruction` 为可选侧重指令，无它时压缩 prompt 不变）；
  - `wing reload`：系统热重载；逐项结果**按网关自己的名字序**如实打印（名字序是对外契约），任一失败即非零退出；
  - **Ask 定向回答**：`wing asks <sid> [--wait N]` 给出在挂 ask 的 `tool_call_id`（Ask 的 tool call 属于**未提交** assistant 消息，`wing tail` 看不到——只有订阅时的会话快照/实时事件携带它；`--wait` 等 ask 出现，超时非零），`wing run -r <sid> -p "<header>: <answer>" --tool-call-id <id>`（stdio 模式同名顶层旗标）把消息路由到该 ask 的 feedback waiter；ask 落链后 `wing tail <sid> -t tool_call` 同样可见 call id；
  - 会话级命令沿用 `wing tail` / `info` 的 **404 → resume → 重试一次** 惯例（`branches` / `fork` / `rewind` / `compact` / `update` 命中"已逐出"时先水合）；`interrupt` **刻意不水合**——没有在跑的东西可中断，报错说明并指向 `wing ps --all`；
- `wing models|tools|agents`：系统查询；`wing start|stop|restart|status`：网关守护进程生命周期（`restart` = stop + start 语法糖，默认的 TUI / stdio 启动路径会自动拉起网关）。
- `-w/--watch`（每 2 秒重绘）只声明在 `wing ps` / `wing usage` 上（全局旗标只有 `--json`）：**旗标必须写在子命令之后**（`wing -w ps` 不再解析），写在别的子命令上是 clap 的用法错误（退出码 2），不会静默 no-op 成「以为自己在看实时流」。

## 远程工具（PR #47 / #50）

工具不必跑在 gateway 进程里。外部 **tool host** 经 HTTP 注册工具、经一条常驻 WS 服务调用，让工具可跑在另一台机器 / 容器 / 编排器里——这是迈向"工具与编排留在外部"的第一步。

**dispatch 模型（闭包，非事件 RPC）**：注册时 gateway 为每个远程工具构造一个捕获 `(RemoteToolManager, client_id, tool_name)` 的 async 闭包，装进 `Tool.function`。agent 调用时闭包生成 `call_id`，经该 client 的 WS 发 `tool_call_request` 帧，await 一个由 WS 读循环在匹配 `tool_call_result` 帧时 resolve 的 future。请求/响应关联全在 manager 的 future 表里——EventBus（仅出站通知）不被打扰，**核心完全网络无关**。

**身份与权限解耦**：任何角色都可在 WS 连接经 `?client_id=<id>` 自选 client_id（先来先得到、全量唯一性校验、`default` 保留），声明 client_id 即具备注册资格。RBAC 角色独立：`admin` 全量，`tool_runtime` 纯工具执行（仅 `POST /api/tools/register` + 工具 WS，不收事件、不能发用户消息）。

**生命周期与缓存保护**：断连是首要失败信号——`fail_client` 立即失败在途调用并注销工具；`gateway.remote_tool_timeout`（默认 1800s）仅为安全网。**KV cache 保护**：断连只清全局 registry，绝不动已加载 agent 绑定的工具表——持有的工具引用仍可调用，清晰返回 "not connected"。

**动态工具切换（PR #50）**：工具集可运行期经 `POST /api/session/update`（`tools`）变更。难点在于改 OpenAI `tools` 字段会使服务端 KV 前缀 cache 失效。策略（唯一事实 `Agent._tools` + 唯一入口 `set_tools()`，policy 下沉到拥有链状态的 ContextManager）：

- **冷**（链空 / 首次初始化）：declared 与可执行集同步更新，无提醒。
- **热**（链非空）：declared 冻结，注入 user-role System Reminder（完整工具 schema + namespace 标注）。
- **压缩后**：declared 自动同步（前缀 cache 本就已失效）。

**SDK**：Rust `wing-api-client::tool_host`（builder）与 Python `wing-sdk`（decorator）让注册/服务工具原生化。编排留在外部（agent 之间自己软编排；TUI 只提供"发消息 + 看事件"），内核不内置编排状态机。

## 会话生命周期

| 操作 | 端点 | 要点 |
|------|------|------|
| create | `POST /api/session/create` | 选 `backend: file\|memory`；session id 缺省**由后端生成**（编排方可带 id 收养）；`before_session_start` hook 在创建时跑，但**不落盘**——新会话是内存草稿（见下「会话物化」） |
| resume | `POST /api/session/resume` | 同一个 session id 换入内存：还原 template_name + workspace + 模型绑定 + 提示词与动态状态（metadata 记录优先于模板/配置默认，见 glossary「持久会话状态」）；**不触发** `before_session_start`（不是新会话） |
| fork | `POST /api/session/fork` | 写完整 metadata（workspace/forked_from/template + 源生效状态快照：模型 / 提示词 / 工具 / 开关），继承源 backend；**子会话 = 源记录前缀**（append 顺序，日志级拷贝 + uuid 全量重映射；活跃链由 tip 回溯自然得出，压缩节点即止——被压缩区间随行但不活跃，即"回得去"）；**属于创建新 session**（新 session id）→ `before_session_start` 在子会话上生效 |
| rewind | `POST /api/session/rewind` | 丢弃指定消息之后的内容 |
| compact | `POST /api/session/compact` | 委托 `WingAgent.compact()`（准入 409 / 与 turn 互斥 / 可中断）→ `ContextManager.do_manual_compact()` |
| interrupt | `POST /api/session/interrupt` | 委托 `Session.agent.interrupt()`；打断对账见下 |
| release | `POST /api/session/release` | 逐出内存态（显式 eviction）；钉住条件不满足时 409 |
| archive | `POST /api/session/archive` | 归档 / 恢复（设置归档状态）；纯移动（字节不变）；钉住条件不满足时 409 |

### 会话物化（materialization）

**空会话不是会话**：新建的会话在**第一条用户消息**到来前只是内存草稿——不写
`metadata.json` / `history.jsonl`，也不进用量目录（`session_catalog`）。`Session.post()`
是新建会话的**唯一**出生触发器（`Session.materialize`）：标题、`last_interaction`、hook
注入的追加系统提示词、创建期覆盖 / 标签 / 血缘与模型记录全部随那**一次** metadata 写落盘
（写失败保持草稿，下一次消息重试）。

为什么：TUI 打开即建会话（见下「会话创建与 TUI」的取舍），"只开不用就退出"的那批如果
落盘，就会在磁盘与 `wing usage` 里积累成永远为 0 的活动。物化把「打开」与「用过」分开。

- **静默走漏的目录仍可能有**：显式 id 的 create-or-adopt 仍会 `mkdir` 认领目录（别名归一的
  机制），媒体 / 用户文件上传也会写进会话目录；这些空目录与孤立字节**不是会话**
  （`SessionStore.exists` 判 metadata / history）——列表、归档、统计都不认它们；
- **草稿状态的边界**：物化之前打标 / 切模型 / `session/update` 只改内存对象（它们是草稿的
  一部分，随第一条消息一起落盘）；从未发消息 → 这些设置随草稿丢弃（没有可观察的落点）；
- **既有会话不受影响**：resume / 收养 / fork 的子会话构造时已在盘上（`store.exists` 为真），
  显式动作照常立即落盘；
- **用量目录跟着物化走**：`session_catalog` 行（血缘 / workspace / 模板归属的素材）在第一条
  消息时登记；fork 的子会话生来就有历史，在 fork 时登记。
- **逐出 = 草稿销毁**：草稿没有磁盘状态，被逐出（空闲 TTL）后 id 即 404——`wing new` 拿到的
  id 只在这一段工作里有效（重启同理）。持久消费者另论：登记唤醒触发器是对「这个会话要活到
  重启之后」的显式承诺，`SessionManager.ensure_durable` 因此把草稿**就地物化**
  （`Session.materialize`），而不是登记一个重启后必然失败的触发器。
- **已知取舍**：`ensure_durable` 物化出的是「无标题、无标签、无 history」的会话——它不进列表
  （展示判据要有 history 或标签），也不可归档（归档准入 = 展示判据），因此这份 metadata 会留在
  盘上（每个几百字节），直到该会话真的收到第一条消息。量级由「登记在草稿上的唤醒」决定，
  不做额外清理路径（删目录是破坏性动作，换不来什么磁盘）。

### 会话逐出（eviction）

**内存态是缓存**：`SessionManager._sessions` 是"在场会话"的工作集，磁盘（`history.jsonl` + `metadata.json`）是唯一事实来源。逐出 = 让该会话经历一次"gateway 重启"——只回收运行期资源（worker task；provider 实例归共享池，不随会话关闭），磁盘一概不动。

| 维度 | 口径 |
|------|------|
| 判定 | `_blocked_reason()` 为 None **且**空闲时长 > `sessions.eviction.idle_ttl_seconds`；四类钉住（任一命中即不逐出）：`status != idle`（working / waiting 有在飞 turn）、inbox 有待处理输入（`agent.post()` 直投路径不 touch 计时器，只看 timer 会漏判）、非持久后端（memory 逐出 = 数据销毁）、有 client 订阅（EventBus 路由表） |
| 计时 | `touch` = 任何携带该 session_id 的事件（`SessionReaper` 订阅 EventBus）——"会话状态变化即重置计时器"；create / resume 初始化 |
| 触发 | `BackgroundScheduler`（gateway lifespan 启停）周期扫描（`sweep_interval_seconds`，启动时读取）；`release` 立即判定（忽略空闲时长，不忽略钉住条件） |
| 拆解 | pop 同步原子摘除 → `Session.aclose()`（`agent.shutdown()`，异步收尾；agent 只持 provider name，无 client 所有权要终结） |
| 水合 | 被逐出 ≠ 不存在：`resume` / `subscribe` / `send`（HTTP 与 WS 上行）按需水合；空会话（无消息、无磁盘痕迹）逐出后不可恢复 |
| 可见痕迹 | `/api/session/list` 的 `status: inactive` 是主信号；此外 `session/get` / `info` / `branches` 对已逐出会话回 404（`wing tail` / `head` / `info` 内部 404→resume），`release` 返回 `not loaded` |

`BackgroundScheduler`（`wing/background.py`）是通用周期任务宿主（单 task 顺序执行、job 异常隔离、start/stop 显式，`add_job` 支持首轮延迟）——现有两个 job：逐出（`SessionReaper`）与自动归档（`SessionArchiver`）；将来的后台机制（dreaming 等）直接复用。两个 *er 都只做"读配置 + 一次扫描"，不依赖调度器即可单测。

### 会话归档（archive）

**归档区是冷存储**：`<sessions root>/.archive/`（点前缀 = 存储保留命名空间，不可寻址成会话）。归档 = 目录 **rename**（字节零变化）；恢复 = rename 回来 + 刷新 `last_interaction`（显式兴趣信号：否则下一轮 sweep 按旧年龄立刻收回去）。归档后的会话从 `/api/session/list` 消失（= ps 性能的解法：根目录只留活跃批），且**冻结**——对它的任何按 id 解析（resume / send / tag / create-or-adopt）都以 `SessionArchivedError` 结束，映射 404 + `error="session_archived"`（可行动提示；刻意不是 `LookupError` 的子类，路由的 `except LookupError` 不会把它吞成普通 404）。

| 维度 | 口径 |
|------|------|
| 判定 | 年龄 = `metadata.last_interaction` → 回退 session id 前缀；**都取不到则跳过**（不发明时间）。阈值 `sessions.archive.idle_days`（默认 90；`<= 0` = 关闭） |
| 豁免 | 带 `pin` 标签的会话不自动归档（`session.tags.PIN_TAG`——后端感知的唯一保留标签；显式归档不受限） |
| 触发 | `BackgroundScheduler` 的 `session-archive` job：启动延迟 `startup_delay_seconds` 先扫一轮，此后每 `sweep_interval_seconds`（默认一天）；阈值每轮现读（热重载生效） |
| 两阶段 | ① 线程内枚举候选（读 metadata 判年龄，不阻塞事件循环）；② 事件循环上终检（重读磁盘事实——期间被交互 / 被 pin / 已消失的当场失效）并复用显式归档路径。**在内存里的一律不动**：sweep 只管不在工作集里的会话（内存 tier 的回收是逐出 job 的职责；用户刚 resume 打开的会话不能被后台从脚下收走——resume 刻意不写 metadata，年龄刷新这条路走不通）。**候选之间 `await asyncio.sleep(0)`**：老用户升级后的首轮可能上千条，整批不许是一个同步长块（单条候选内部仍是一个轮次） |
| 顺序 | 先逐出（同步 flush → **封盘 `Session.detach`** → pop）再 rename（同一事件循环轮次内，无 await 插入）——**绝不容许活 Session 把目录写回 live 区**（两个 `history.jsonl` = 数据分裂）。封盘堵的是「迟到的落盘」：`usage.flush` 失败会保留脏标记等下一个落盘点（teardown 的 `aclose` / 节流重试），那个落盘点落在 rename 之后就会把 `<root>/<sid>/` 连父目录写回来 |
| 索引 | 归档时登记 `.archive/index.json`（条目 = 归档时刻事实快照 + `archived_at`）；列表 = 读索引 + 与目录**双向对账**（目录才是事实源）：目录消失的条目剔除、未登记的目录（手工拷入 / rename 后索引没写上）当场收编、索引缺失或损坏则整体重建（`archived_at` 留空）。批量 sweep 走 `index_batch`：块内攒、块尾一次落盘（否则 n 条候选 = n 次整份读改写 = O(n²) + n 次 fsync） |
| 冲突 | live 与归档区**双存在**（手工拷贝等异常态）→ 两个方向都 `RuntimeError`（409），不猜谁对 |

**不做的**（刻意缺席）：容量上限 / LRU（只有 TTL）；逐出以外的入口不自动水合（`session/get`、`info`、`branches` 对已逐出会话仍 404——`wing tail` 的 404→resume 是既有惯例，需要时按同一模式补）；动态状态（tools 热切换的冻结声明集、thinking / yolo）不落盘，逐出后按模板默认重建（与重启同语义）。

### 中断提交语义

**不变量**：上下文中每个带 `tool_calls` 的 assistant 消息后必须跟齐每个 call_id 的 tool 消息——悬空 `tool_calls` 会被服务端拒绝，破坏 session。

面向现代模型的生成时序（reasoning → content → tool_calls，tool 流完响应才结束），打断分四种情况，其中两种需要对账：

- **流式三段**（reasoning / content / tool 参数流式）中打断：`_call_llm` 在 `except CancelledError` 中从 caller 持有的 accumulator 快照已累积的部分块——text/thinking 任意长度保留（半截无害），**未终结的 tool 块由 provider 剔除**（半截参数不可解析，且无配对结果会破坏不变量）——组装 partial assistant Message（`stop_reason="interrupted"`）提交进上下文，然后 re-raise。用户可放心打断长思考：已花费 tokens 的内容不丢，模型下轮请求能看到自己的半成品。
- **工具执行中**打断：LLM 响应已完整。`interrupt()`（async）cancel 旧 worker 并等待其拆卸完成后重建——等待是**有界取消阶梯**（单次 6s × 最多 3 次取消，单次收口最坏 ~18s；排队在另一个 interrupt 之后总等待还会叠加；取消被吸收时重投取消兜底）→ 旧 worker 的 `exec_tool_calls` 在 `except CancelledError` 中收拢每个 call 的最终结果——已完成的取**真结果**，被取消的合成一句话结果（`"Tool call interrupted by user."`）——经 `_InterruptedToolResults` 抛给 `_llm_turn`，本轮消息沿**正常路径** `add_messages` 提交，然后重新抛出**原始** `CancelledError`（保留取消调用栈）让 worker 终止（不重抛则取消被消化，agent 会继续跑下一轮 LLM）。`shutdown()`（switch_template）走同一路径，免费获得同样保证。

**provider accumulator 协议**：`ModelProvider.generate(..., accumulator=)` 接受 caller 注入的不透明容器（`StreamAccumulator`），每次尝试（含重试）开始时填充新状态——取消后 caller 仍可经 `snapshot_blocks()` 读取已累积内容。`with_retry` 只捕 `Exception`（CancelledError 是 BaseException），取消直通，不会被重试吞掉（`test_with_retry.py` 钉死）。

**三段超时口径（响应头 / 响应体停滞 / 总时长）**：`timeout_first_chunk` 只包住 `send(stream=True)` 即**响应头**，`timeout_total` 是总时长；响应体自身的停滞由 `provider/transport.py` 的 `lines_with_idle_timeout()` 判定——**硬编码 120s**（`STREAM_IDLE_TIMEOUT`，无配置项），两次读取间隔超过它即判停滞并抛 `TimeoutError`，交由既有 `with_retry` 重试（不另写重试逻辑）。两个 provider 的响应体循环共用它。日志文案与新事件口径：收到响应头记 `response header received`（不再谎称 `stream call connected`），重试通知走 `notice` 事件（见下节）。

**无效轮次与自动重试**：单轮生成若「不进入下一次 ReAct 且不合法」——（a）无 content 且无收敛（已终结）的 tool call（含全空与只有 reasoning——reasoning 不作为收尾依据），或（b）有 content、tool call 起了头但一个都没收敛（流被上游截断，如网关在非法 JSON 工具调用处直接切断；流未正常结束、无权威块数组的形态——如 Anthropic 在 `message_stop` 前被切断——同判）——判定为**无效轮次**（`ReActLoop._call_llm_validated`，抛 `InvalidGenerationError`）：（a）不提交任何内容；（b）提交 content、不提交 tool call（与 provider 剔除未收敛块的口径一致）。随后交给 `with_retry(retry_on=(InvalidGenerationError,), label="模型生成")` 有界重试（参数经 `ReActLoop._config` 跟随**当前 provider 配置**的 `max_retries` / `max_retry_delay`；重试通知走 `notice`）。**有任一收敛 tool call 则永不重试**（自然进入下一轮）。截断检测用 `unfinished_tool_calls()` 计数（含无 id 的半截调用，无盲区）；`retry_on` 过滤保证语义重试不与 provider 层的传输重试叠加放大；无效尝试置空 `_current_acc`（被丢弃的内容不进未提交投影），其 usage 照常计入 turn 账。重试耗尽沿 turn 错误路径上报（`turn_result` error + `error` 事件）：无效轮次绝不作为成功 turn 提交。规则（b）会在链上产生相邻 assistant 消息——Anthropic 序列化器按既有交替规则**合并连续同角色消息**（等价于未截断时「text + tool_use 同一条」的形态）；已知边界：该轮的重试请求以 assistant 结尾（续跑语义），Anthropic 开 thinking 时 prefill 是否被拒待真实环境验证（被拒则该轮重试失败、内容不丢）。

**stop_reason 捕获**：两个 provider 都把协议原值（`end_turn`/`max_tokens`/`tool_use`/`stop`/`length`）挂在响应帧的 usage 上——Anthropic 的终帧同时带 token 与值；OpenAI 兼容的带内 usage 帧（token 所在）附上此刻已知的值，零 token 的流尾终帧携带权威值。`_call_llm` **按帧全量取它**（不随 metrics 的 token 过滤丢帧），组装进 `Message.stop_reason`（**唯一落盘审计位置**；`usage.stop_reason` 只是随行快照，OpenAI 带内帧可能缺）。直播的 `LLMCallMetricsEvent.stop_reason`（persist=false，不落盘；audit 经 event_bus 追加进 `wing.db` 的 `audit_llm_call` 行）与 `assistant_turn.stop_reason` 与它同源——后者翻译成 Claude 词表（`length` → `max_tokens`、`stop` / `stop_sequence` 等收敛），stdio 前端直接透传；ACP 的 `StopReason` 另由 turn 终态（`turn_result` / `interrupted`）推导，不读该字段。Anthropic 的 max_tokens 砍在 tool args 中间时，未终结的 tool 块从权威块数组剔除（半截 tool_use 不再被当作完整调用执行）；该剔除与未提交投影共用同一实现（`_ordered_finalized_blocks`）。

合成结果和正常结果都发射 `ToolCallResultEvent` / `ToolResultTurnEvent`。TUI 据此更新工具卡状态，stdio 据此输出工具结果消息。Bash 卡片用 `tool_execution_timing` 事件和会话快照中的进程计时恢复已耗时，收到结束计时后显示固定时长。结果到达或回合结束时，仍在走动的计时器会被清除。缺少进程计时的卡片省略时长。

**时序**：runtime 先 await `agent.interrupt()`（补提交随之完成）再 emit `InterruptedEvent`（persist=true，落盘于 partial Message 之后，链序正确）——客户端观察到 Interrupted 时 store 已一致。收尸 gather 带 5s 兜底超时，行为不端的工具（吞掉取消）不会无限挂起补提交路径。打断在入口（等锁之前）同步丢弃**当时**已排队的输入与 pending ask，被放弃的输入以 `request_id` 列表随 `InterruptedEvent.dropped_request_ids` 下发——前端据此只把真正被放弃的 pending 消息标为 discarded；锁等待期间新投递的消息（客户端 POST 已应答）不在其中，留给随后的消费者（重建的新 worker、保留 worker 的续期继任者），不被排队中的 interrupt 吞掉。hooks 只在拿到锁之后触发——排队中的请求不提前杀掉在途 turn 的前台工具。

**降级路径（worker 不响应取消）**：worker 在取消阶梯内始终不终止时，`interrupt()` 保留旧 worker（绝不重建第二个消费者）、打 ERROR + 广播 notice（TUI 显示"打断未生效"）后立即返回——锁必然释放、RPC 必然应答。此时 `InterruptedEvent` 可能先于（甚至永久早于）partial Message——链序保证在降级路径下让位于"会话不失去打断能力"。被保留的 worker 随后终止，终局续期自动重建消费者（`shutdown()` 置位的 `_closing` 闸门同时挡住终局续期与 `interrupt()` 的重建——逐出 / 模板切换后不会被复活）。

**消费者不死与上报路径不可失败（#187）**：终局续期是**通用**的——每个消费者任务都由 `_spawn_worker()` 创建并挂上 `_on_worker_done`，只要它不是被取消（意图性收口：interrupt 阶梯 / shutdown）、仍是当前 worker、且 agent 未关闭，就以异常收场即自动重建（否则 inbox 里的消息再无人消费：status 仍是 idle、投递没有任何反应，即"僵尸态"）。三条闸门都以 `self._worker is worker` 为准绳（同步回调里串行判定），与 `_arm_worker_renewal`（阶梯放手后被保留 worker 的续期，它连取消收场也兜住）互不抢建，绝不出现第二个消费者。已知边界：worker 被 `BaseException` 掀翻时只重建消费者、不替客户端收口（本轮没有 `turn_result` / `error` / `done`，前端等下一次投递的事件回 idle）。

与它配对的是**上报路径不可失败**：兜底 handler 的收尾动作（`turn_result` / `error` / `done`）与它报告的故障常常同源——落盘正是刚坏掉的资源（如 ENOSPC）。`AgentEventSink.best_effort()` 窗口把这条契约写在调用点上：落盘失败降级为 ERROR 日志，事件仍尽力广播（前端靠它复位 working 态），绝不抛出（严格发射会在 except 块里再抛一次，同层接不住，异常逃出 `run_turn` 与 worker 的 drain 循环——这正是 #187 的僵尸链路）。runtime 侧 session 级上报（`WingRuntime._emit_session_event`：打断 / 回退 / 压缩 / 状态变更的**已生效**动作报告）走同一原语 `emit_best_effort`——落盘失败不再让 `POST /api/session/interrupt` 返回 500、也不再把事件本身丢掉。代价是磁盘上可能缺这条记录（报告是记账，不是事实）：resume 重放以磁盘为准。

## 模型调用：无状态 provider 与共享池

**模型身份与 provider 的角色**：模型的引用词是全局唯一的 **model_id**（配置 `providers[].models[].id`，
显式声明可选、缺省 = 调用名）——一切请求 / 协议 / CLI / metadata 引用它，解析 = 单键查表
（`Config.find_model()`，无候选集合、无优先级、无回落；`agents[].model` 在配置加载期就按 id 空间校验）。
**provider 不再是引用词**：它是「展示分组 + 运行期事实」（同名模型跨 provider 时以 id 消歧），
只回答「调用名发往哪个 base_url」这类运行期问题；调用名（name）与展示名（display_name）分工同理——
前者是发给上游的值，后者是渲染素材。**模型目录 = 配置静态声明的同步投影**：远端 `GET /models`
发现机制已退役，`/api/models` 不再有任何网络依赖（目录的每个 id 全局唯一，是对外可依赖的合同）。

会话列表（含订阅）、`/api/session/get` 和同步重放从当前配置解析展示名。配置移除 provider 后，
旧实例仍可供已绑定会话发请求，此时展示名回落为 `None`。`/api/session/info` 同时读取请求使用的
运行期状态，provider 无法构造时该端点会报错。

provider 实例是**无状态**的（配置 + 连接池），生命周期归 `wing.provider.pool` 的**全进程共享池**——每 provider name 一个实例（懒建），全部会话共用（模型目录 = 配置静态投影，**不经池**，见上）。旧版「每 agent 一份 client 表」会按 会话数 × provider 数 放大 socket 占用（httpx keepalive 连接只在下次使用连接池时才被过期检查，会一直挂着），reload 的逐会话重建还会把在途请求的 client 关死（#172：重试栈绑死在已关闭实例上，永不成功）。

- agent 只持有 **provider name** 与调用名（`WingAgent.provider_name` / `model`，同源同刻——切换模型时由 model_id 单键查表一次性写入），实例经 `get_provider(name)` 实时解析；切模型 = 换 name，无需创建/关闭任何 client。
- provider 的 HTTPX 客户端遵循进程环境的代理设置（包括 SOCKS 和 `NO_PROXY`）。
- 一切**会话级参数**经 `RequestOptions` 在每次调用时注入（`WingAgent.request_options()` → `generate(..., options=)`）：

| 参数 | 用途 | 缺省 |
|------|------|------|
| `session_id` | 缓存亲和：`explicit_cache_mode` 的 OpenAI 兼容 provider 下发 `prompt_cache_key`（压缩调用与主调用同一 key）；Anthropic 走 cache_control，不需要 | 无（不下发） |
| `media` | 请求期媒体投影的读接口（序列化图片时按 id 读字节） | 无媒体存储（图片位退化占位） |
| `thinking` / `reasoning_effort` | 会话级开关覆盖（状态住 `WingAgent`，随 metadata 记录持久化） | None = 跟随 provider 配置基线 |

**退场（retire）语义**：`/api/system/reload` 的 provider 步骤调用 `reset_providers()`——按新配置**先建后换**（任一构建失败池保持原样），被替换的旧实例 `retire()`：在途计数归零才真正 `aclose`，**在途请求不受影响**，新请求立即由池解析到新实例。因此 reload 对会话完全透明（比「打断 + 重试自愈」更强）：不打断在途、无需重贴记录、无逐会话重建；配置中已移除的 name 保留旧实例（钉在它上面的会话不被拆解）。

**竞态守卫**：已关闭实例上的新调用抛 `ProviderClosedError` 快速失败（不进重试栈空转——对死 client 重试永远不可能成功）；ReActLoop 每次 attempt 在发起前重新解析当前 provider，且「解析 → 首次迭代」之间无 await（晚解析纪律）——池换新与在途迭代之间不存在竞态窗口。

## 事件系统与统一日志

**事件是唯一事实来源**：history.jsonl 是混合日志，承载两种记录——Message 记录（`role ∈ user/assistant/tool/system`，进入 LLM 上下文）与事件记录（`role="event"`，携带事件自身字段）。所有记录共享链拓扑（uuid/parent_uuid），事件参与链构建；`Message` 与前端 `ChatView` 都是同一日志的投影。记录级判别只用 `role`。

**未提交内容的单一权威 = provider accumulator**：turn 进行中"已生成但未提交"的内容只有一处权威——caller（`ReActLoop`）持有的流累积状态（`_current_acc`，一轮 LLM 调用生命周期：`_call_llm` 入口新建、轮提交/中断补提交/turn 收口后置空）。对外两个覆盖互斥的投影，按需快照、不缓存副本：

- `snapshot_blocks(acc)`：**已终结**块（text/thinking 任意长度保留，未终结 tool 块剔除）——中断补提交与未提交 Message 投影**同源**（resume 与打断变成同一个操作）。
- `pending_tool_calls(acc)`：**未终结** tool 调用的原始 args 文本（`PendingToolView`）——活工具卡渲染素材，后端不解析半截 JSON（局部解析在客户端 `partial_json.rs`）。截断检测走 `unfinished_tool_calls(acc)` 计数口径（含无 id 的半截调用，见上节「无效轮次与自动重试」）。

**落盘只存事实，不存副本**：`persist=true` 事件（diff/ask/interrupted/error/compact_done）在完整产生时即时落盘进链；流式 delta（`persist=false`）纯广播——不落盘、不进任何内存缓冲，其内容由轮提交时的 Message 记录承载。`tool_call_result` / `llm_call_metrics` 是 Message 孪生（`role="tool"` Message / `Message.usage` + `Message.stop_reason`），已停止落盘（事件本身保留：audit 与 TUI 直播经 event_bus 依赖）；前者的成功位也随 Message 落盘（`Message.tool_success`，审计元数据、不进请求体）——**位随 Message 落盘，事件不落盘**。`turn_result` 保留落盘但 `result` 字段（最终文本孪生）经 `disk_exclude` 排除出磁盘记录（wire 帧仍携带，stdio 消费）。

**persist 分流原则**：`WingEvent.persist` 是 `ClassVar[bool]`（非 pydantic 字段——旧的 `Field(exclude=True)` 会被子类重声明静默击穿），基类默认 true。判据两条同时成立：**是事实**（读回来仍成立，非一次性信号）**且无 Message 孪生**。false 仅限（a）流式 delta，（b）与 Message 完全孪生且体积可观的事件（AssistantTurn/ToolResultTurn/ToolCall/ToolCallResult/LLMCallMetrics），（c）可从权威状态实时重建的协议/查询事件（Sync/SessionInit/ContextStats/BranchTargets/Delivered/SessionStateChanged），（d）一次性通知（`notice`——如「LLM 调用失败，N 秒后重试」）。

**error 与 notice 的语义边界**：`error` = 真错误（前端终结 turn、渲染错误单元、未聚焦时 OSC 9 通知）；`notice` = 提醒（`level` + `message`，不终结 turn、不发通知、不落盘）。重试通知走 `notice`——重试中的 turn 并没有结束，而 `error` 在前端是「这一轮结束了」的**终结信号**（曾把「会自愈的失败」误报成真错误：spinner 停、耗时停、状态错位）。

**三个序列化边界**分别处理磁盘记录、事件字典和快照内的消息投影。`Message.dump_for_history()` 供 typed Message 落盘使用：assistant 的 `content_blocks` 是唯一存储，派生的 `content`、`reasoning_content`、`tool_calls` 一律不写；非 assistant 的扁平字段是存储值，照常保留。`TrackedList._to_record` 汇合 typed Message 与事件的磁盘投影，剥除 `target` 和 `disk_exclude` 字段，经 `canonical_record` 确保规范形，再追加 `ts`。raw fork 也走同一规范形。`event/__init__.py::wire_dump` 处理 WS 直播事件、SyncSession 外层和 `events` 中的每条事实事件，剥除各事件字典顶层的 null、`parent_uuid`、`unzip_last_uuid`、`role`、`target`，保留非空的 `uuid`。快照内的 `messages` 和 `uncommitted` 由 `serialize_message` 投影：assistant 的扁平字段由块数组**实时派生**后投影（wire 投影不是第二份存储），也可包含 `uuid: null`、媒体名或工具参数中的 null。

**rewind/fork/compact 凭链序免费工作**：事件是链节点——set_tip 后边界外事件移出活跃链；fork 拷贝混合链前缀（事件随行）；compact 后被压缩区间的事件与消息一并离开活跃链（被压缩的 diff 自然不再重放，无孤儿处理）。

**中途订阅完整视图**：`_push_sync` 的 SyncSessionEvent 是**状态 + 素材**：`status`（快照时刻的运行状态 idle / working / waiting，**权威**）+ `turn_started_at`（恢复当前 turn 的已耗时）+ 四组重放素材——`messages`（已提交 Message 投影）+ `uncommitted`（**单个**未提交 assistant Message 投影，已终结块）+ `uncommitted_tools`（未终结调用的原始 args 片段）+ `events`（活跃链上的**事实类**事件，按链序）。前端组装顺序 **messages → uncommitted → uncommitted_tools → events → live 流**：`messages` 与 `uncommitted` 走同一条 `replay_messages` 路径，`uncommitted_tools` 走既有 live `ToolCallStream` 分支（客户端局部解析），`events` 最后锚定。这个顺序让"diff 渲染在其 ToolCall 卡片之前"的缺陷结构性消失——产生 diff 的 tool_use 是已终结块，必在 `uncommitted` 投影里先建出锚点 cell。`events` 的下发过滤归属后端单点（`FACT_EVENTS` + `ask` 的 waiter 谓词，见下）。

**working 状态由 `status` 回答，MUST NOT 由内容反推**：中途订阅者听不到已经过去的 `turn_started`（落盘，但被 `FACT_EVENTS` 过滤在快照的 `events` 之外；`Done` 之前不会再有第二个），所以"在不在跑"必须由快照显式给出。在飞的 turn 可以暂时没有可回放的内容。一轮 LLM 调用尚未吐出任何已终结块时（首帧未到——含 TTFT 与 `get_messages_for_llm` 里 await 后台 compact 的窗口；以及每个多轮 turn 都要穿过的**轮边界**）两个投影都是空的，而 turn 确在 working。旧实现据内容推断，这两个相位下 resume/join 会把 working 读成 idle——spinner 不转、标题不切、耗时不计，live 事件却照常渲染（它们不经过 `turn.working`）。`status` 取自 `Session.status`（优先级 waiting > working > idle），前端把 working / waiting 都当"turn 在飞行"（与直播一致：ask 挂起时 spinner 照转），idle / inactive 则清掉残留的 working（视图被切会话 / 重连替换时，上一轮的 `Done` 已被跨会话过滤吃掉）。

**服务端 turn 相位**由 `WingAgent._turn_started_at` 的有无表示。`ReActLoop.run_turn` 取出输入批次后、提交输入前记录 UTC 起时，正常收口、错误和取消都在 `finally` 清空。等待工具反馈仍属于同一个 turn，沿用同一起时，且 `waiting` 优先于 `working`。该时间戳的设置和清空也决定在飞状态，供压缩与逐出等准入检查使用。`turn_result.duration_ms` 仍由该 turn 的局部累计器计量。

**客户端以 `status` 为准**。该字段必填且取值严格，缺失或未知即协议错误。公开的 `turn_started_at` 供客户端恢复当前 turn 的已耗时，空闲快照省略该字段。

**ask 是两个事件类型**：每条 ask 轮次落 `AskEvent`（提问）+ `AskSettledEvent`（怎么收场的），结算的唯一发射点是 `WingAgent.ask_feedback` 的四条退出路径。`get_active_events()` 的重放规则是「`ask_settled` 一律下发；`ask` 按 waiter 且只认该 id 的最后一笔」。前端只从事件渲染（`ChatView::settle_ask` 是 live 与 replay 的同一个入口），**永不**拿 ask 去关联 tool_calls / 工具结果——**完整契约（事件形状 / 四态 / 重放 / 渲染 / 已知边界）见 [ask.md](ask.md)**；定向答复交给对应的活跃 waiter，waiter 失效时网关回 HTTP 400 或带 `feedback_waiter_inactive` 的 WS `error`。

**前端重放**：`replay.rs` 两段式——先 replay_messages（建 ToolCall/thinking/text cell，`AskUserQuestion` 的 tool_call 与其结果不建卡），再 replay_events（**能力分发**：diff 按 tool_call_id 锚定插入对应 ToolCall cell 后；`ask` 渲染为可答卡片、`ask_settled` 走 `ChatView::settle_ask`（与 live 同一入口）渲染为已结算卡并落到那条工具调用的链位；无渲染器的类型跳过以保持前向容忍；未知锚点 fallback append，与直播路径同款兜底）。前端**不再编码"孪生事件不得渲染"这类策略**——过滤已在后端 `FACT_EVENTS` 完成，前端只做能力分发。

**diff 载荷是窗口，不是文件**（`diff-payload-window`）：`DiffContentEvent.old_text/new_text` 只携带**变更区域 ± 3 行**（`tools/internal/diff_window.py` 的 `DIFF_CONTEXT_LINES`），外加窗口首行在各自修订版中的 1 起绝对行号 `old_start_line` / `new_start_line`（必填，网关恒发窗口）。Write / 新建文件仍发全量（`old_text=None` 即"全是新增"）；`replace_all` 每个匹配位置一条事件（同一 `tool_call_id`、按位置升序），前端按既有锚点顺序逐个插入 diff cell。前端**不折叠**：`DiffView` 逐行渲染后端给的窗口，gutter 行号与 `@@` 头由 `*_start_line` 推算（`LayoutConfig.diff_context` 已删除，前端不再有"上下文行数"这个策略旋钮）。窗口化把 diff 载荷从"随文件大小"降到"随变更区域大小"（实测 67 条事件 10.1 MB → 0.21 MB、渲染行 121k → 2.0k）。

**newest.json 已移除**：快照的消费者（重放）由混合日志承担；存在性判据与标题回退收敛为 history.jsonl。磁盘遗留的 newest.json 不读不写不删。

## 持久化（PR #39）

`SessionStore` 是会话**唯一**的持久化所有者（metadata + message log + aux）。历史上四个独立写者导致 fork 丢 workspace 等结构性 bug，现统一收口。

```
Session / SessionManager
        │
SessionStore (ABC) ── load/save_metadata · open_log → MessageLog · list/resolve
  ├── FileSessionStore     (~/.wing/core/sessions/，混合日志零迁移)
  └── MemorySessionStore   (进程内，不落盘)
  └── [未来: Sqlite / Pg / Supabase / Redis —— 增量实现，非架构改动]

TrackedList = 纯内存链拓扑引擎（uuid/parentUuid、trace、find、set_tip），
              ChainNode 家族混排（Message + WingEvent）；所有 I/O 委托
              MessageLog；log=None 即纯内存
MessageLog  = 追加式混合记录 + aux kv（pending compaction 存于此）；读接口
              **流式**（`iter_all`：边读边构造，不物化整份历史——fork 命中
              目标即停，MiB 级日志的装载 / 分叉峰值因此显著下降）
```

接口与存储无关：`SessionStore` 14 方法（含会话私有内容寻址媒体的 `write_media` / `read_media` / `media_exists` / `media_path`，以及用户文件的 `write_file`）+ `MessageLog` 5 方法，全是 kv / append-only / listing 语义，不泄漏路径 / fsync / glob。一个 PG 后端就是几张表（sessions / messages / aux / 媒体字节 / 文件字节）。

**混合日志按记录级 role 分发**：`TrackedList.load` 走 `EVENT_TYPES` 注册表还原事件节点（未知 type 跳过——前向容忍），没有事件记录的日志就是纯消息重放。读不回来的记录跳过并留一行可 grep 的 WARN（`history record skipped (unreadable)`）——它会让其上游的链前缀断开，不能无声；Rust 重放侧（`app/replay.rs`）对同一批记录打同族 WARN（带 `event_type` / `uuid`）。

**历史记录的规范形**（`store/records.py` 的 `canonical_record`，落盘前必过；`_to_record` 与 fork 的复制前缀共用）：

- **null 不写**——缺席即默认。`model_dump(exclude_none=True)` 覆盖 model 字段（含嵌套：
  `thinking.signature` / `tool_use.input_error` / `usage.stop_reason` …），wrap 序列化器
  在内层 handler 之后注入的顶层键由字典过滤兜住。`0` / `False` / `""` 照常写（显式建模）；
  **自由载荷**（工具参数 `input` / `arguments`、`questions`）里的 null 是数据，不动。
- **派生字段不写**——assistant 的 `content` / `reasoning_content` / `tool_calls` 是
  `content_blocks` 的派生物（`Message` 的访问器实时计算），无条件剥。实测：派生物占
  `history.jsonl` 体积的 ~31%（reasoning 20% + tool_calls 10% + content 0.7%）。

**Message 加载路径只认块数组**：`Message._route_flat` 对 assistant 收到扁平内容即
报错（构造与加载同一判据），带扁平字段的历史记录由 `TrackedList.load` 的逐条容错跳过
——旧形态不支持、不迁移（被跳过的 assistant 记录会切断它之前的链前缀，可能留下
孤儿 tool 记录：这类会话需要重新开始，属"旧数据不支持"的既定后果）。**反方向同样报错**：
非 assistant（user / tool / system）收到**块数组**也 raise——它们只存扁平 `content`，
块进字段就等于正文在请求里凭空消失。两侧的 null 判据不同：非 assistant 侧判「值非
`null`」（显式 `null` 等同缺席，同 `exclude_none` / `canonical_record` 的口径）；assistant
侧判「键是否出现」，记录里显式写 `null` 同样算携带。这类非 assistant 记录同样被
`TrackedList.load` 跳过（同样切断链前缀）。**直接读 raw record 的路径**必须按 blocks 派生（或用 `Message`
访问器），否则会读到一个不存在的键——目前四处：`first_user_title`（只读 user 记录，
天然安全）、fork 的 draft（`_record_draft`）、`render_probe --jsonl`（调试工具）、
probe 的事实视图（`derive_flat_fields`）。

规则只作用于**新写入**：已经落盘的历史冗余不回收（不重写 append-only 日志、不提供迁移
脚本、也不再解释它）。

### 文件日志回截与升级

文件日志追加遇到 `OSError` 时会尝试回截到追加前的字节偏移并同步。回截失败时，
同一个 `FileSessionStore` 的读端只看到已确认的前缀。会话逐出后重新水合仍复用
该上界，下一次追加前会先重试回截。网关重启会丢失这个内存上界，冷读可能把
未回截的完整记录纳入历史。若文件尾部残留一条没有换行的截断记录，重启后追加的
第一条新记录会与残行粘连。即使追加和 `fsync` 已成功并返回确认，下次冷读也会把
粘连的非法 JSON 当作坏行跳过，新记录随之丢失。

#269 曾在追加和回截均失败后尽力写入 `.history-recovery.json`，保存已确认的字节
偏移。当前网关忽略该文件，含旧标记的会话可能在升级后暴露此前被遮住的尾部。
部署方应在升级前根据旧版的写入故障记录或离线备份定位受影响会话。将携带旧标记
或回截仍未确认的会话隔离出新版网关的读写范围。停写后，将 `history.jsonl` 与
`.history-recovery.json` 成对备份到隔离目录，在临时 `WING_HOME` 中用对应旧版
核验已确认的前缀，再决定何时恢复使用。单独移走标记会丢失用于核验的偏移。

截断行与完整半批一起处理。单独补换行只能分隔后续记录，无法确认此前完整行的批次
归属或恢复工具调用配对。常规追加继续使用现有 JSONL 格式，无需额外探查文件末尾。
参见 [#149](https://github.com/lpdink/wing-agent/issues/149)。

### 会话用量账本（`metadata.json.usage`）

会话的累计用量与运行时长（计数 / token / 时长，见 `SessionUsage`）持久在
`metadata.json.usage`，跨 release（逐出水合）与网关重启延续；无记录会话没有这个
记录，读出即零、不回填。它与 audit（`wing.db` 的 `audit_*` 追加行）链路**无关**：审计是进程级旁路遥测，
本账本是会话自身的持久状态，两者不共享读写。

- **记账来源 = 直播事件**。`SessionManager` 订阅一次 EventBus，按 `session_id`
  从工作集找到对应 `Session`，交给它处理 `user_message_accepted` / `llm_call_metrics` /
  `tool_call_result` / `turn_result`。`user_message_committed` 走同一入口刷新会话列表。
  LLM 调用时长在 ReAct 层测量、工具执行时长在 `tool_executor` 测量，两者随既有事件携带
  （`duration_ms`；工具侧 `None` = 中断合成的结果，不算一次执行）。账本全量等于前端基线加直播增量。
- **记账生命周期**。EventBus 弱引用 `SessionManager`。已注册的 `Session` 通过 `on_list_change`
  绑定方法强引用管理器，因此调用方只保留会话句柄时也能继续记账。`detach()` 解除该绑定。
- **落盘时机**：回合收尾（`turn_result`）、会话释放（`Session.aclose`）与网关
  退出（`lifespan` finally 的 `SessionManager.flush_usage`）是显式落盘点；
  回合中途另有 10s 节流的兜底，进程被硬杀时丢失窗口有界。写的是全量覆盖
  （幂等）；失败降级为 warning 并保留脏标记，下一个落盘点重试。
- **对外出口**：`GET /api/session/info.usage` 与 `sync_session.usage`（快照）。
  前端拿 `sync_session` 做基线——它与其后的 live 事件同一条有序 WS 通道；
  HTTP 快照与 WS 帧无跨通道定序，不能用来做基线（会把在途事件重复计入）。
- **口径边界**：`llm_calls` / token / `llm_time_ms` 只覆盖 ReAct 循环内的
  调用——上下文压缩（compaction）与其它旁路调用不计；`tool_calls` /
  `tool_time_ms` 只覆盖**真实执行**的调用（参数非法 / 未知工具的两条短路与
  中断合成的结果都不计）。见 `SessionUsage` 的字段说明（唯一契约处）。
- **fork 从零开始**：子会话是新会话，账本不复制源会话的先前进度（「本会话
  花了多少」不因分叉被继承）。

### 审计（`wing.db` 的 `audit_*` 追加行）

审计是**进程级旁路遥测**，与会话持久化（`SessionStore` / `metadata.json`）正交：
`wing/db/` 提供进程级 SQLite（`$WING_HOME/core/wing.db`，WAL + `user_version` 迁移，
打开失败即降级），`wing/audit/` 订阅 EventBus 后把四类事实各追加一行——
`LLMCallMetricsEvent` → `audit_llm_call`、`ToolCallResultEvent` → `audit_tool_call`
（`duration_ms is None` 的中断合成结果不写，那不是一次执行）、`CompactDoneEvent` →
`audit_compaction`、`UserMessageAcceptedEvent` → `audit_user_message`。写路径是「一条
事件一条 INSERT」（同步、自动提交），没有聚合计账、没有全量 JSON 重写。读路径只有一处：
`GET /api/usage`（`wing/metrics/` 读时聚合，口径见 [usage.md](usage.md)）。目录布局 /
降级语义见 [config-logging.md](config-logging.md)，表结构事实见 `wing/db/migrations.py`。

## 压缩与缓存哲学

- **不在上下文中施加魔法**：从不注入隐藏 system prompt。
- **理论最高缓存命中率**：除压缩外绝不破坏缓存前缀；`explicit_cache_mode` 可为支持的 provider（如 DashScope）追加 `cache_control` 标记（PR #17）。
- **前缀身份 = 会话状态**：一次请求的"前缀"不止消息——`system` 段（含 `append_system_prompt`）、`tools` 声明、影响服务端处理的开关（`enable_thinking` / `preserve_thinking` / `reasoning_effort`）都参与缓存身份。因此这些会话级状态全部持久化在 `metadata.json`（`system_prompt` / `append_system_prompt` / `tools` / `thinking` / `reasoning_effort` / `yolo` / `max_turns`），resume / fork 重建 agent 后逐字节复现——否则重建后的请求从第 0 个 token 起就与重建前不同，整个上下文无法命中缓存。`append_system_prompt` 由 `before_session_start` hook（如 workspace_env_inject）与 `AgentOverride.append_system_prompt` 共用同一字段写入、随**物化**（第一条用户消息）落盘。

**hook 的触发条件是 session id 是否变化**：create 与 fork 都在创建新 session（新 id）→ `before_session_start` 生效；resume 是同一个 id 换入内存 → 不触发，`append_system_prompt` 由持久记录还原（这就是"逐出 / 重启后 resume 不再丢提示词、也不再碎前缀"的修复点）。fork 的复制口径：提示词 / 工具集 / yolo / max_turns 取源会话此刻的 **live 有效值**（子会话先继承，`before_session_start` 随后在新会话上叠加注入——不自幂等的 hook 会叠出一层重复内容，属钩子自身的问题，钩子系统重做时收口）；`thinking` / `reasoning_effort` 只拷**显式记录**——provider 派生默认值（如 anthropic 未配置 thinking）不得被固化成子会话的显式配置，否则请求体会带上源会话没有的字段。

**fork 不承诺前缀复用**：子会话是新的 session id（`prompt_cache_key` 随之变化，见下），上游缓存本就要重建；这套语义只在 **resume**（同一个 session id）上追求逐字节复现。注意区分两件事：fork 的**记录口径**（拷贝范围）与**活跃链口径**（上下文）——前者保"回得去"，后者保"不复活"。
- **fork 的记录口径 = 记录前缀（append 顺序）**：子会话 = 源会话在 fork 点之前的**全部记录**（`_fork_slice`），uuid 全量重映射后写进子会话日志，再经加载路径构造内存态（"内存里就长得像重启后加载出来的样子"）。这样两件事同时成立：
  - **回得去**：被压缩区间、rewind 留在记录里的分叉都随行走（子会话的 `/fork` 候选与源会话一致，仍能回到压缩前的 User Message）；
  - **不上链**：活跃链由 tip 沿 `parent_uuid` 回溯自然得出——压缩节点是根（`parent_uuid=None` + `unzip_last_uuid` 指向区间末），已摘要内容不复活；选压缩**之前**的节点时压缩节点被切在前缀之外，子会话里压缩仿佛没发生过。
  没有链遍历（`walk_full_chain` / `trace_chain` 都退出 fork 路径）：活跃链是加载语义的**结果**，不是拷贝时要算的东西。
- **压缩节点的 `unzip_last_uuid` 是压缩区间的唯一编码**：任何复制 / 重链路径都必须把它带上——丢了，被压缩区间（乃至整段历史）就从 `/rewind`、`/fork` 候选里消失。已覆盖的两条路径：fork（记录前缀拷贝 + 全量重映射，见上）与 rewind（回退行复制 parent 时带上，回退到"压缩后第一条消息"不再塌候选）。
- 压缩双阈值（`context_window_tokens` = 换入点，`keep_recent_tokens` = 触发点与换入点之差、也就是留给异步摘要的余量 → 换入后的保留区）是**模型级声明**（`providers[].models[]`，唯一配置来源）：会话构造与换模型时解析进 `Compactor`——生效窗口跟随当前模型，`/api/session/info` 的 `context_window_tokens` 即此刻的生效值；压缩由 `context/compaction.py` 的 LLM 摘要策略完成。换模型只改后续判定：已生成的 pending compact 是链快照的预计算（切点算好、uuid 自校验），换窗口不重算它，apply 只看新窗口。**切点停在触发那次测量的末端**（`pick_cut`：携带那条 `prompt_tokens` 的 assistant 之前——它的度量不含自己的产出，换入后留下的正是"测量之后新增的那段"），两个阈值都锚在服务端 usage 上、本地估算只在一条可信 usage 都没有时兜底；**手动压缩**是全量压缩 + 会话级独占操作（非 idle 409、压缩期间 inbox 不交付输入、可被 interrupt 取消）。完整判据与准入矩阵见 [compaction.md](compaction.md)。
- **token 口径锚在链上的 `usage_boundary_uuid` 边界上**（`ContextManager._usage_trust_start`）：压缩换入会把「压缩前窗口」的 `prompt_tokens` 留在链上（保留区整条复制、`usage` 随行），而保留区虽在链序上位于压缩节点之后，它的 usage 同样产生于换入之前（prompt 里含已被摘要掉的区段）。边界记的是**信任从这里恢复的那个节点**：自动压缩写「换入时刻的链尖」（保留区末条，没有保留区时是压缩节点自己）、手动压缩写自己、rewind 回退行写自己（压缩换入重链接保留区时，保留区里的边界随 relink 重映射）。读取侧取**所有可解析边界里最靠后的那个起点**，只采信它之后的服务端 usage；链上没有边界（从未压缩 / rewind 的会话）→ 全链可采信（下一次压缩或 rewind 即带边界）；最后一条边界不可解析（被 rewind 剪断 / 日志损坏）→ 一条都不采信、退回估算。这份 `usage` 本身是**审计事实**（那一轮服务端回了什么），照旧留在记录里，只是不再当作"当前 context 大小"。

**KV cache 的已知边界（有意不处理）**：

- **冻结声明集不持久化**：热切换工具（`session/update` 的 `tools`）会把 `_declared_tools` 冻结在旧集合以保护**本进程**的前缀，但重启后 resume 直接采用当前可执行集，fork 子会话也以自己的可执行集重建声明——"热切换工具后又重启 / fork"会改变 `tools` 声明（前缀碎裂一次）。远程工具与动态工具切换尚无系统化设计（工具将整体迁出网关），按最简单语义处理：fork 记录子会话自己的有效快照，源侧降级（远程工具 ref 失效）后 fork 会把降级结果固化进子记录。
- **fork 无法复用父会话的缓存**：fork 产生新的 session id——`prompt_cache_key = session_id`（`explicit_cache_mode`，PR #17）意味着上游若按该 key 隔离缓存，父→子无法共享缓存块；且 `before_session_start` 会在子会话上重新注入（前缀本就会变）。这是设计取舍（fork = 新会话），不是待修 bug。

## 构建信息注入（commit hash）

`wing status` 报告的 gateway commit 来自**构建/安装时注入**，运行期不做任何 git 调用——发版 wheel 与开发环境 `pip install libs/core` 行为一致：

```
libs/core/hatch_build.py（hatchling custom build hook，构建/安装时执行）
  WING_COMMIT_HASH 环境变量（CI 传 github.sha，截短 7 位）
    → 构建期 git rev-parse HEAD（仅采信跟踪了包目录的仓库）
    → 保留旧值（sdist 构建）→ None
        │ 写入
  wing/_build_info.py（生成文件，gitignore；随 wheel 分发）
        │ 只读（导入时定型 = 进程启动快照）
  wing/build_info.py ──► /api/health（version + commit）──► wing status · wing start · 启动日志
```

- 生成文件内容随 commit/版本变化才重写（mtime 稳定）；解析不到 commit 时保留已注入的旧值（从 sdist 构建 wheel 不会把上游 commit 冲成 None）。
- 生成文件缺失时 `wing/build_info.py` 返回 None，health 回落到发行包元数据。
- commit 反映**上次安装/构建时**的 HEAD：改完代码要做集成测试前，重新安装并重启 gateway，`wing status` 才不会显示旧 commit。
  - `pip install libs/core`（in-tree 构建）会重跑钩子；uv workspace 里必须用 **`uv sync --reinstall-package wing-gateway`**——普通 `uv sync` 只看 `libs/core/pyproject.toml` 的 mtime 决定是否复用 editable 构建缓存，源码改了、提交了都不重跑钩子，生成文件停在上一次构建的 commit（实测）。
- **两侧错配会被指出来**：`wing status` 在两侧都报出哈希且不相等时于 **stderr** 打一行 `Warning: CLI build … differs from gateway build …`（stdout 保持纯状态报告）。任一侧拿不到哈希——dev 构建不注入 `commit`、构建输入全断——不构成错配，保持沉默。
  - 比对口径是**构建注入的 commit**：同一 commit 上带未提交改动构建的两侧会被判为一致（构建不记录工作区状态）——这种情况 `wing status` 看不出来，得靠重装/重建的纪律。

### CLI 侧：`crates/wing/build_meta.rs`（`build.rs` 与 lib 单测共用一份源码）

三档来源，按**显式程度**排序：

1. `WING_COMMIT_HASH` 环境变量（CI 注入）；
2. 仓库的 `git rev-parse --short HEAD`（任何有 git 的构建）；
3. `crates/wing/build_commit` 文件（一行 commit，gitignore）——发布 workflow 在构建前写入。

第 3 档只为 manylinux 存在：maturin 的构建跑在 Docker 里，宿主 step 的 `env:` 不进容器、镜像也不带 git，另两条路会同时断——v0.7.0 的 Linux wheel 因此报 `wing 0.7.0 (unknown)`（`--version`、TUI 开屏身份行、build skew 检查都读这个常量）。文件档排在 git **之后**：一份陈旧残留不能让二进制永久报假 hash——它被 gitignore 藏着、`git status` 看不见，静默的假 hash 比 `unknown` 更危险。

这条不变量**只能在发布流水线验证**（CI 不构建 wheel：manylinux 要容器）：PR 期由 `build_meta.rs` 的单测守三档顺序，发布期由 `scripts/ci/assert_wheel_commit.py` 在构建后跑真实产物——CLI wheel 的 `--version` 必须等于本次 HEAD 的 7 位、版本已注入，gateway wheel 的 `_build_info.py` 必须带 commit。
