> 来源 `T/D/verify/handoff.md`，原件第 1–45 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D 组最终候选独立终验

**终验阻塞。** 候选的 D 生产行覆盖率为 **93.65%（28,338/30,260）**，达到 90% 目标。指定 B 和 C-join 均真实无冲突合并，合并树 D 域 546 项单测全过。实网仍能复现 Todo 状态转换失序和 Memory 公开读写共用单 owner。Audit 专用端口未接入，全包及 Clippy 仍失败。验证工作树、设施库与运行目录独占，所有自有测试进程已退出。

| 身份 | SHA 或树对象 |
| --- | --- |
| D 最终候选 `verify/rp-D-final-candidate` | `c8d85cc0ded818ab77f460deb45829c722764291` |
| B 叠加的真实 merge | `fd2c42504c265339edf68f627c23a14e180e49c2` |
| B+C 终验 `verify/rp-D-final-integrated` | `cbe0dc166ccb048c85589887904875161e325251`，树 `8ae20e7c4a723d70b0184b92dfa7a057d2cfc119` |
| 实际叠加输入 | B `3c8fafbb865439ae8a452624a6e9ebf9f12eba17`，C-join `4d9534c2b315c00529343730eea2c127db4f4007` |
| 独立验证设施 | `7c4f6665bcbbdefd48058e3293c801c22e26f7c1` |

候选门禁与生产插桩首算完成后创建合并分支。D 候选的真网关插桩进程随后用同 SHA 的独立 ELF 完成。B/C 第二父节点与输入逐一核对，C-join 的祖先包含初轮冲突的 history 和 entry。D 候选分支保持指定 SHA，产品范围无编辑。真实 merge（`final/logs/final-merge.log`） · 六域冻结输入（`final/logs/prepare.log`） · [设施与命令](verification/facility-notes.md)

## 标准门禁与覆盖

| 门禁 | 最终 D `c8d85cc0` | B/C 终验 `cbe0dc16` |
| --- | --- | --- |
| build、fmt、diff、注释与注释自检 | 全部 0 | 全部 0 |
| 全包库测试，另有入口测试 4/4 | 996 通过、3 失败 | 1099 通过、2 失败、4 忽略 |
| D 域库测试 | 545 通过、1 失败。唯一失败是同 SID ReadImage 触发旧 C `storage queue is full` | 546/546。ReadImage 严格组件测试单跑也通过 |
| Clippy `-D warnings` | 退出 0，Cargo 仍提示四项既有 manifest 依赖 | 退出 101，10 项 dead code。`provider::TokenCount::storage_bytes` 与 `session/http/budget.rs` 的 9 项旧定义或 helper |
| Linux D 生产行覆盖 | **28,338/30,260，93.65%**，单位仅正常 ELF 中的生产映射行 | 补充插桩 **28,234/30,260，93.30%**，只统计同样 D 四个源码目录 |

两树的全包共同失败是 Aside 规则夹具仍期望 256 KiB 旧容量拒绝，以及 Compaction 子进程的消费屏障等待超时。后者在读到首文本后先等 `discarded_attempt`，Provider 消费协议要求继续拉取实际 Retry 帧。C 合并修复了上一轮 rewind 的旧限制断言。合并树的并行插桩另有一次大 replay 的 `subscribe` HTTP 超时，普通全包及独立插桩同名原规模用例均通过。保留首次非零状态及精确重放，当前证据支持负载敏感，未判定为同样的常规复现。D 标准（`final/logs/final-d-checks.log`） · 合并标准（`final/logs/final-integrated-checks.log`） · 库失败细节（`final/logs/final-integrated/tests.log`） · Clippy（`final/logs/final-integrated/clippy.log`） · D 覆盖（`final/logs/final-d-coverage/summary.log`） · 合并覆盖（`final/logs/final-integrated-coverage/summary.log`） · 独立插桩 replay（`final/logs/integrated-replay-isolated/run.log`）

## 真实 HTTP/WS 验收

| 路径 | 合并结果与原件 |
| --- | --- |
| Wake | 144/144 实际 WS、历史与 `done/1`。72 个 body 在 `100 Continue` 阶段仍挂起时独立请求 200，放行后 73 ACK 和持久登记。24 个源同批完成，重复登记及再完成无重复投递。三个 Ask 的源 WS、同目标 WS 和历史顺序 `A,H,B`，计数 `active/3`。源注册互斥的分步组件试验通过。另过旧 34 目标屏障、坏行、完整大 payload 和原 30 个 stock 场景。容量与顺序（`final/logs/integrated-wake.log`） · 73 ACK（`final/logs/integrated-wake-wire-wake/wake-controls.log`） · 30 个原场景（`final/logs/integrated-wake-stock/wake-stock.log`） |
| 工具 | 9 宿主远程突发 297/297 成功并落盘，零 WS 或容量拒绝。同批第 17 个在前 16 个挂起时进入，17 个结果按模型顺序落盘。原同路径 Write、混合别名 Write/Edit、独立目标先行、部分 FIFO 写后取消、远程断连和上传暂存回收都通过。16 张同 SID PNG 原字节读回，缺图真实失败。上传跨刷新 2,097,169 字节，升限落盘、降限拒绝，真实已知字段仍按原规则校验。严格 297（`final/logs/integrated-tools-wire-tools/tools-remote_global_burst-strict.log`） · 原规模矩阵（`final/logs/integrated-tools/wire-tools.log`） · 上传/注册（`final/logs/integrated-tools/tools-group.log`） |
| Todo 阻塞 | 最新主叠加能送出完整 WS 和 64 条持久工具结果。标准两轮转换只有 18/32、22/32，锁定 PY 同规模为 32/32。旧订阅 `Lagged` 本轮该探针已消失。C `agent/tools.rs` 仍在进 D 的 `mutation_order` 前逐调用 `compute().await`，完成先后可以重排首次 D 入场。修复需传入模型下标所对应的已登记顺位，并保持预备并行、无关目标先行、失败和取消释放。首轮（`final/logs/integrated-tools-wire-tools/tools-same_target_todos.log`） · 独立再现（`final/logs/integrated-todo-repro/tools-same_target_todos.log`） · PY（`final/logs/py-final-reference.log`） |
| Provider | 65 MiB SSE 注释、5 MiB 事件和精确 17,825,792 字节业务正文通过。生产进程退出后，在同一会话盘上启动第二进程，公开 resume/get 逐字节读回，历史字节和上游一次调用保持。缺省 2000 个真实上游连接，第 2001 个排队且异 Provider 先完成，取消后队尾放行。4096 个逻辑在途时额外第 4097 个异 Provider 完成。null=100、显式 1、重载、401/429、真实 EOF 与取消通过。单图 69 字节在 null、69、`2^63`、`u64::MAX` 完整到达上游，68 使用占位。连接配置正 u64 与 Anthropic 输出 token 正 u64 精确传递。容量（`final/logs/integrated-provider-confirmed/wire-provider.log`） · 重启原件（`final/logs/integrated-provider-confirmed/provider-restart.log`） · 单图（`final/logs/integrated-provider-confirmed/provider-image.log`） · 宽值（`final/logs/integrated-provider-confirmed/provider-wide.log`） |
| Fleet 与终端 | Fleet 六 Target 的 516 个已到上游且仍阻塞时独立第 517 个完成，逐正文及 SSH 清理通过。原早响、正常与缺失/错误 Pong、独立 Close、环境阈值和正常 trailer 场景通过。终端同批 Pong 确认下一 Ping、后一独立批未提前读、131,076 字节输入及 viewer 更替。同批 Close 顺序完整。在慢 socket 背压超过 5.5 秒时健康连接先收 1012，原 Close 不重发。解除后按序收到 7,340,032 个回放数据字节、历史尾、1012 和 EOF，网关退出 0，全部 PTY 清理。D 本身前一平台路径在同屏障完整送达后退出 1。另三套原 14 个真终端场景、真实慢 socket abort 通过。Fleet（`final/logs/integrated-fleet-wire-fleet/fleet516.log`） · 终端（`final/logs/integrated-terminal/terminal-group.log`） · 旧平台对照（`final/logs/d-terminal/terminal-group.log`） |
| Audit、Memory 和日志 | 六条真网关 Audit 事实关机重启后可读，健康 prefix、真 SQLite Memory trigger rollback 和重开补尾通过。定向 Audit 17 项通过，含真 BUSY、unknown receipt、4096/2048 丢失恢复及去掉 D 整批写 deadline 后的健康拆行。C `memory_reads_take_separate_snapshots_while_the_writer_waits` 定向通过。真实公开接口 66 条 GET 全部完成发送时，生产 Memory writer 正在外部真实 WAL 锁等待。健康 HTTP 可用，放锁前 **0/66** Memory 读完成，放锁后 **66/66** 成功并核对更新值。`services::open_service_storage` 仍只传 `storage.memory_db`，C 新只读口未接入。`Ops::new` 仍把 main 和 `usage_reads` 交 Audit，Python 独立 `Database(shared.path)` 的专用写端及独立 receipt witness 待组合根。正常 tracing 共用 4096 FIFO 与 64 WARN 保留位，日志线程创建失败走直发 fallback 的差异仍留交接。后台（`final/logs/integrated-background/wire-background.log`） · Audit 定向（`final/logs/integrated-targeted/audit_.log`） · C 独立只读（`final/logs/integrated-targeted/memory_reads_take_separate_snapshots_while_the_writer_waits.log`） · 公开内存失败（`final/logs/integrated-memory-confirmed/memory-read-gate.log`） |

## 其余未决和证据边界

- 请求模型可消费的 JSON／YAML 值仍受定宽整数、深度与 alias 表示约束。终验重现 135 层未知字段成功、同深度 `ToolParam.default` 422，以及 `18446744073709551617` 的默认值在真实上游 schema 中变成浮点。`2^64` 设置与过宽 retry 参数仍有差异。保留非法 JSON 或不精确业务值的失败可见性，由共享表示接线修复。注册差异（`final/logs/integrated-tools/tools-group.log`） · 重载差异（`final/logs/integrated-provider-confirmed/provider-wide.log`）
- Provider 101 响应头的 PY 真路径成功，合并版报错，报告退出 0 只是锁定原差异。Fleet 32,769 个重复头仍 502，WS 拒绝体长 chunk/trailer 行仍出现 Rust 429，对照 PY 的 502。HTTP/1 读写时钟、物理池 idle 差异与 Fleet 极端应用写背压时同批 Pong 尚需依赖或传输接线。Provider 头部（`final/logs/integrated-provider-confirmed-wire-provider/provider-response-headers.log`） · Fleet parser（`final/logs/integrated-fleet/fleet-parser.log`） · Fleet chunk（`final/logs/integrated-fleet/fleet-chunk-line.log`）
- Bash 的 `^printf yes(?:[xy]{500000})?$` 仍因库编译预算进入确认，其他已支持长字面/lookaround 与危险性无关的负例继续保持现有审批形状。锁定 AnyIO 40 工位实际归于同步 workspace handler 及其 FileResponse。CPython/uvloop 的 `asyncio.to_thread` 共享执行器是另一作用域，Glob、上传及其他有依据调用的根接线仍待完成。保留独立的 Read 4 工位。实网 Bash（`final/logs/integrated-tools/tools-group.log`） · [锁定依赖与执行器](decisions.md)
- 重启首轮直接 `get` 返回 404，补验通过公开 `resume` 触发应有冷加载再 `get`，保留完整字节断言。Memory 首轮捕获 0/66 后误按 PATCH 回执读取 `summary`，补验根据原回执校验 ID，并以 GET 和 SQLite 数据核对正文。两段首轮原件没有覆盖替换。重启首轮（`final/logs/integrated-provider/provider-restart.log`） · Memory 首轮（`final/logs/integrated-memory-gate/run.log`）

已完成的独立审查为 `〔会话标识〕`，本轮没有复审或派工。初轮 D/叠加验收和审查处置保留，当前以指定最终候选和合并树的新原件裁决。[前轮交接](handoff-first.md) · [初轮审查](review.md) · [台账](ledger.md)
