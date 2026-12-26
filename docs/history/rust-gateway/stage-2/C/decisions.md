> 来源 `T/C/decisions.md`，原件第 1–100 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# C 会话执行和存储决策总表

## 正式 R1 · A3 正确性 B1 / 架构 B1

`5695c0fa38f0b96e74ddc9826c23ef4f5614b12a` → `99e6e796039864ea364efabaca82f5f75926b0c1`。只改 `agent/tests.rs::Disk::write_aux_owned`。R0 `a97bd697` 的夹具 `Disk::write_aux` 已在 220–229 行向裸临时文件编码；本轮大样本对照以首次正式失败的 R1 为基线。没有将 R1 计数回填给 R0。

| 对象与持有期 | 依据与裁决 | 实测和风险 |
|---|---|---|
| 每次测试 aux 写的临时文件，从序列化开始至 flush | 仅用 `BufWriter` 合并小片段。写满即向原文件写出，可继续流式编码，不拒绝、截断或改变资源准入。显式返回编码、写入和 flush 错误，成功后仍 `sync_all`、`persist`、回读、删 guard 再通知。保持 PY 后台结果持久化先于发布的不变量 | A3 源证（`../A/formal/fix-accept/evidence/compact-source-proofs.txt`） · [两样本](agent/formal-compact/timings.tsv.md) · 变更（`agent/formal-compact/product.diff`） |
| 生产 `storage::disk::write_aux` 及测试 `append_records` | 生产已有聚合后 `write_all`。夹具历史写处于本次等待窗口之外，保留原路径。未增配额、批次、工位、超时或重试 | 调用链（`agent/formal-compact/execution-chain.log`） · 未改项（`agent/formal-compact/unchanged-source.log`）。正式跟踪下单项总时长仍可超过 60 秒 |

两套均复现原红且修后目标过。默认首次目录越界和 LLVM 独立 Bash 断言失败均保留。见[编号处置](global-disposition.md)、[交接和待决](handoff.md)。

## 全局双审退修 · 前阶段决策

冻结 `44562e4b`，最终 `33a3340870ec4e1e0f5632ae627df0403db27362`。[全局逐项表](global-disposition.md) 给出提交、PY、R0、冻结、合流、证据及剩余差异。

| 编号 | 执行语义、持有期和裁决 | 证据 |
|---|---|---|
| 正 S1、架构 N 存储线程 | `storage/executor.rs` 保留独立作业实际入场。删除永久空闲等待，工作结束在同一状态锁下接管已接受的异常 cleanup 或退场。active 仅决定是否尚有接管者，tracker 跟踪已启动作业至物理收尾。真实错误保留。未改 D 的共享成员 | [实现与交错](join/global-s1/mechanism.md) · 合流 TID 与 errno 11（`verify/global/s1/public.log`） |
| 正 S6、C-E16 普通送达 | `session/owner/mod.rs::post_message` 预检和复查通过后发布单独 `delivered`，真实保存成功后入箱。同 SID gate 和 RID claim 跨写入错误与回滚。普通输入取消旧的保存后成组发布，内部 Wake 保留原序，定向 Ask 另走答复分支。保留公开存储错误映射 | 四端 EIO（`entry/global-s6/matrix.json`） · 合流与分支差异（`verify/global/probe-readout.json`） |

## 第五阶段 · 双亲合流与远端精确派发（历史记录）

本阶段取代第四阶段远端宽值待决和超限回放失败结论。真实合并 `82fa09652293462f863481d47a061d3bdfd36520`，第一亲 `c512e28c61e93eee1083fa05e5ebefea12fb2e57`、第二亲 `d0941683c53ecc11a9d3904b7496767dca10c9d3`，后续精确直发 `b903071aa789558e7da4205fe176a073fe834d96`。原编号沿用 [Agent 决策](agent/decisions.md)、[B 合流交接](../B/phase4/join/handoff.md) 和 [独立验证表](verify/decisions.md)。

| 原项 | 执行链、对象和持有期 | 对照与不变量 | 最终处置及验证 |
|---|---|---|---|
| C r5 remote-wide | `tools/host/remote.rs → RemoteCall.arguments → RemoteWrite → registry → ToolWrite → connection → wire::tool_frame`。按单次调用持有至实际发送、取消、过期或断开 | R0 先拒宽整数或深值。上次交付及双亲版生成成功但发送前拒绝。PY `RemoteToolManager._dispatch` 按 host 发送锁和回执直发 `ToolCallRequest.model_dump_json()`，裸整数原值可达 | 受管实参迁移所有权，原 writer 工作线程编码并按真实回执结算，取消和早退安全释放。两协议宿主收到正负宽整数、140 层树，普通对象、转义键、同形字符串类型保留，冷开与后继一致。[五版 R0、前版、双亲、PY、最终](agent/phase5/comparison.tsv.md) · 实收复算（`verify/phase5/probe-readout.json`） |
| 直发序列化与错误 | `wire.rs::tool_frame` 在原截止内检查远端消息对应的非空容器数，保留首 poll 登记与代际隔离 | PY 锁定 Pydantic 每参数 254 层通过、255 层失败，非有限值在直发层输出 null。按事件预算限制该直发无依据 | 255 层报告写失败、坏帧零误投，后续仍可发送。排队取消与过期无迟发，取消或超时的迟回不入历史，未授权零调用。无新增队列、重试或额度。原生邻界（`agent/phase5/native-remote.log`） · 98 项（`agent/phase5/test.log`） · [双协议](verify/phase5/remote.tsv.md) |
| B-join-G04、C B3/S2 | `Journal::publish_fact` 在 tip 锁内持久确认、选择并预留顺序，锁外等真实帧准入。`reserve_event` 按物理连接持有帧字节直至发送完成或放弃 | PY `gateway/server.py` 128 MiB 为每连接待发事件字节。旧独立工具事实反例为零持费。若在 tip 内等待，第一项阻塞会卡住同 SID 后续事实 | 最终首投影仍扣住时 130034967 + 4194677 超过 134217728，慢端 1013。健康端 33 份完整内容按物理 UUID 顺序一致。同 SID 后续已落盘准入，独立 SID 已完成。快照 UUID 不重复收费，errno 11 保留事实及健康端错误终态。压力（`verify/phase5/b-pressure.log`） · 锁外（`verify/phase5/b-tip.log`） · 去重（`verify/phase5/b-uuid.log`） · 故障（`verify/phase5/b-errno.log`） |
| C 正 B1、C-E15、C-S09 和 B 首回放 | 双亲测试读者统一业务帧期限，真实 Ping 刷出同载荷 Pong。保持持久确认、首回放切点和归档后无迟写 | 上轮（`verify/phase4/b-replay-evidence.log`） 插桩订阅超时，B 父普通 steer 和归档曾到期。合并时保留原规模、时限和有效断言 | [合并裁决](join/phase5/merge-notes.md) 仅手工合 wire 冲突并接通首亲一处 metadata 测试读口。原盘与插桩节点（`verify/phase5/gate-readout.json`） 均过。另用真实历史（`verify/phase5/b-real-replay.log`） 验 HTTP 200、过量 WS 1013、健康端与重连 |

## 第四阶段 · Xdeep 新生成工具参数与最小后继边界（历史记录）

受验 `831de151f223ce6222a5e30c42f018a64cc0be7d`，直接父 `1635e1ab62ebc44050dd69021dcf9437c56deee5`。原问题见 [Xdeep 逐项表](../Xdeep/join/decisions.md)。四版矩阵（`agent/phase4/comparison-release.tsv`） 比较 R0 `a97bd697`、指定父提交、PY `39694111` 与本次产品。按输入、发布、执行、落盘分开判定。源码与执行链（`agent/phase4/execution-chain.log`） · 原生实测（`agent/phase4/native-event.log`） · 独立效果复算（`verify/phase4/effects-audit.json`）

| 原项 | Rust 执行链及作用期 | R0、合流与 PY 判据 | 处置、失败行为与验证 |
|---|---|---|---|
| Xdeep 新工具生成 | `provider/{decode,tool_json,transport}.rs`，每个调用聚合参数并解析为对象，流式起始块和增量分开处理 | R0 结构预算拒绝 140 层，两版旧 Rust 都拒绝大于 u64 的整数。合流版也受 serde 默认递归限制。PY 的 OpenAI 参数串、Anthropic delta 保留原值，Anthropic 流式初始 input 不作为最终实参 | 复用历史语法校验和标量表示，显式栈组装对象、替换重键、迭代释放。两种流式路径精确保留 140 层与 `18446744073709551617`，两条非流式 HTTP 路径也通过。畸形 JSON、非对象与无效 UTF-8 仍走错误路径。锁定 CPython 实测的参数解析容器边界及十进制位数按各自入口处理，40000 层及 4301 位样本在执行前失败。边界（`agent/phase4/native-generated.log`） · 非流式（`agent/phase4/sync-configured.log`） |
| 新生成后的工具消费 | `agent/{stream,tools,prompt}.rs` → `tools/builtin/` → `services/memory/request.rs`，每次准备、实际执行和错误释放 | 旧 `Value` 递归投影和普通对象类型判断会使深值溢栈或把宽整数标记当成字典。PY 同步类型校验、权限和审批是行为约束 | 使用受管值、迭代复制和析构，实际消费端保持类型身份，Memory 限直接读取和错误释放。512 KiB 栈下 8000 层混合结构验证 clone、debug、编码与 drop。Bash 获批才写盘，拒绝、取消和错误命令类型未写，Grep 用宽 head_limit 命中。64 Todo 三端 32/32。见 [执行证据](agent/handoff.md) · 次序（`agent/phase4/todo-release.log`） |
| 投影、持久化及重放 | `agent/{mod,history,tools}.rs` 生成 `assistant_turn`、工具直播、成对确认和下一轮请求 | PY `Message.dump_for_history`、`AssistantTurnEvent`、工具直播与 `ToolCallRequest` 有不同 Pydantic 包装层次。所测非空容器界为 251、253、254，不能统一套成工具准入上限 | 按对应序列化位置执行。251 层真实 Write 落盘确认，252 与 1100 层已写文件后才报持久化失败，未确认工具对不进冷历史，后继仍能推进。非有限数在 WS 与盘上为 null，OpenAI 当轮后继仍保留原有非有限语义。邻界（`verify/phase4/effects-audit.json`） · 非有限（`agent/phase4/effects-release-scalars.log`） |
| Xdeep 最小后继边界 · 远端未决 | `tools/host/remote.rs → RemoteCall.arguments: Document → platform/ws/registry.rs::try_send → ToolWrite → wire.rs::direct_frame` | PY 同输入的宿主能收到裸宽整数。上游 Rust 在生成阶段已拒绝。当前独立直发对普通 `Document` 做标准 serde 编码，无法输出内部标量为同值裸整数。B 正接该任务计费 | 140 层和取消已通过。对不可无损表达的实参在派发前显式失败，宿主零调用，历史和后继请求保真。跨域接线须在直发端支持受管值或精确编码，并同时保留首次 poll 准入、取消、截止、回执和 B 的计费。未改 B 负责面。Rust（`verify/phase4/effects/delivery-openai-remote-wide/runtime.log`） · PY（`verify/phase4/effects/py-openai-remote-wide/runtime.log`） |

## 第三阶段 · C 正 B1 高水位集成退修

本批 `e259ae67816dbe5a2f39b8a61be2821a6af67bd5` → `d614cd81f22a50078d127a76540f1d6036296096` → `cf9d724a5a70a82b90ba29cfa9585f59cbb682ce`。R0 `a97bd697` 与 PY `39694111` 依据见 R0 与 PY 摘录（`join/phase3/comparison-sources.log`）、[C-E13 旧对照](entry/decisions.md)。本轮时序对照取指定集成上游及两次交付，未将旧 R0 结果作为新版本测量值。

| ID | 对象、路径与作用期 | 对照及保留依据 | 处置与复验 |
|---|---|---|---|
| C 正 B1，C-E13 | `owner/live.rs` 的当批确认和本 SID 近期 1024 ID 查重 | PY `agent/inbox.py:64–93,142–158` 与 `react_loop.py:193–268` 分开维护活跃、近期与实际确认。原 06c564bb 负对照（`entry/logs/b1-revision-baseline.log`） 1025 已写后误判未确认 | 保留 reservation 独立结算和近期表。两批都拒末 ID，1024 拒首 ID，1025 复用首 ID 并完成后继。上游至交付的 steer 测试字节一致（`verify/phase3/steer-fixture.sha256`），原 90 秒两批合计、公开回执、唯一合并、全量原文、二次 Provider 均保留 |
| C-E15 | `owner/tests/composed/wire.rs::frame` 每个期待业务帧含所有控制帧共用 8 秒 | `e259ae67` 普通和 LLVM 分别在 20.145 与 20.115 秒误拒合法 Ping。心跳期间仍需同载荷 Pong，不能刷新业务期限 | `d614cd81` 刷出 Tungstenite 自动排队的 Pong，合法 Pong 后继续读。Close、Binary、断开、错误业务帧和非法消息仍失败。两端测试和真实抓包核实载荷，见 [原盘报告](entry/phase3/report.md) |
| C-E16 | `owner/mod.rs::post_message` → `Live::save` → `Bus::send_admitted`，同 SID 确认后才可见 | PY `session/session.py:1455–1501` 每次输入在转发前写互动时间。完整测量中 2049 次 HTTP ACK 约 56.085 秒，save 54.010 秒，Gate/加载 34 毫秒。4103 次 WS 编码和读端解析分别约 95 和 52 毫秒，未发现随积压增长的重复编解码 | 两次收件人遍历合为已有组发布，两独立事件分开过滤并按序投递。原 Gate 和 ACK 不变。原入口修复仍有 LLVM 90.020 秒超时，[采样](entry/phase3/report.md) 定位主要等待在交互元数据同步 |
| C-S09 | `Live::save → save_metadata → Store::at → metadata::save/install`，同一 SID 的存储写持有至实际结算 | R0 两个文件顺序 fsync。PY `store/file.py:688–702`、`common/fs.py:60–100` 同步后替换。Rust 旧新证明防止中途中断或替换导致不可判定的归档、恢复和离线回迁。独立文件可同时同步，proof 须在两者成功且身份复核后才可见 | `cf9d724a` 每笔普通更新临时启动一个 scoped 线程，原存储任务等两路完成，失败按真实 OS 错误收口。保留同 SID lane、三个目录屏障、未知写处理。两版各 10415 次成功 fsync，2059 对由串行到重叠 10.755 秒，未引入额度。替换、故障、取消、归档恢复与 cutback 见 [机制](join/phase3/mechanism.md)、[回归及实测](join/phase3/verification.md) |

独立终验普通和插桩的两批用时 80.17 和 56.62 秒。普通距限 9.83 秒，磁盘调度会改变余量。新线程创建失败按 IO 错误返回。临时文件校验和重命名仍是不同系统调用，保留同 SID 写者及离线 cutback 独占前提。B 回放订阅超时与 HTTP budget Clippy 诊断均未动。[独立终验及原件](verify/handoff-01.md) · 高水位检查点（`verify/phase3/steer-result.json`）

## 第二阶段 · 历史结果

上游 `561420da5f8169442d797e7aaa53b6e5924cf6f5`，交付 `0052d747dc7ffeaac4af65863fa02047d3ad5170`。PY、R0 及旧判据不变。下方第一阶段覆盖率、1025 通过、旧 HTTP 和 D 入口状态仅归旧提交。实证详见 [建序](agent/decisions.md)、[测试与清理](join/phase2/verification.md)、[跨域矩阵](verify/decisions.md)、[复验命令与证据边界](verify/handoff-01.md)。

| 原项 | Rust 执行链、对象及持有期 | R0 和本批基线 | PY 或确定性交错 | 处置、验证与待决 |
|---|---|---|---|---|
| D 正 B2、架 B5、D-tools-8 | `agent/tools.rs::execute_batch` → `MutationTurn` → `SessionTools` → `Builtins::invoke`。同批默认 Todo、Write/Edit 在任何可挂起的准备前按模型顺序预登记。识别同目标后以规范路径锁维持物理变更与 Diff 的顺序 | R0 工具 16 一批，64 Todo 物理记录仅 24/32 正确且 WS Lagged。D 的 18/32、22/32 与 561420da 的 18/32、冻结对照 16/32 均显示错序 | PY `agent/tool_executor.py` 依模型次序派发，默认三类变更进入无挂起段。同 SID Todo 若先完成后建立会丢三任务完成提示。返回向量有序不保证副作用有序 | `4c676829` 保留准备、路径解析并行，取消、拒绝、失败和未消费时释放。另 SID Todo 和独立 Write 在首项仍暂停时完成。最终 64 项 WS、历史、JSONL 一致且 32/32 同 PY。门控（`agent/phase2/gate-delivery.log`） · 合并复算（`verify/phase2/final-0052d747/todo-audit.json`）。任务内转发是现实现依赖 |
| D 正 B10、架 B5/B7 | `agent/aside/tests.rs` 原 262145 字节规则和 `agent/compact/tests.rs` 九条 SSE、真实截断与 Retry ACK | R0 `config/resources.rs` 256 KiB 拒绝。新配置接受完整规则但旧测试期待失败。新 SSE 续拉需消费后续事件，首条后等丢弃会自锁 | PY `context/resources.py:187` 全读。`common/with_retry.py:118–143` 先处理失败再退避。分离任务须等待草稿重置确认后才重试 | `84014057` 保留原规模和失败取消断言，确认系统消息全文。以 `HistoryOwner::refresh` 真实重置持闸，解除后仅落盘替换结果。取消时无重试通知、第二请求或草稿。16 张 ReadImage 原测试本批通过。[负对照及修复](join/phase2/verification.md) |
| C 正 S3、架 B5、D 架 B7 | `provider/token_count.rs` 原候选持有期估算，Agent 旧帧夹具 | R0 `agent/compact/mod.rs:194` 曾扣账，561420da 仅剩孤立定义 | PY `context/manager.py:972–1012` 持久化 usage，未据候选快照计费 | 删 `storage_bytes` 和旧夹具。宽 token、双协议和冷读通过。严格 Clippy 仍有 B `session/http/budget.rs` 九处未使用诊断，原件（`verify/phase2/final-0052d747/clippy.log`） |
| D 正 S3、架 S1、D-tools-22 | `tools/builtin/search.rs`、`tools/host/routes.rs`、owner list/cache、B 传输 | R0 Glob 前置已等。合并版 rg 后排序等 Tokio，上传暂存先等，实际直达存储、列表和历史在满池时完成 | CPython 3.12.13/uvloop 0.23.0 在本机 16 CPU 默认线程数 `min(32,(os.cpu_count() or 1)+4)` 为 20。`glob.py:56`、`gateway/routes/session.py:451,587,743` 只在排序、最终持久化、列表和缓存报表共享此执行器，物理闭包完成才释放 | 该等待与业务容量拒绝不同，不能将 20 或 Tokio 512 当网关总预算。实际成员与等待阶段尚有差异，未增统一额度。三端矩阵（`verify/phase2/records/summary.json`） · 合并复验（`verify/phase2/f52-matrix/wire.jsonl`） |
| D 正 S3、架 S1、D-tools-2/17 | `tools/builtin/files.rs` 仅 Read 扫描 4 个许可，host workspace 与 gzip | R0 第九个工作区读与 stat 503。当前 workspace 40 个实际打开，第 41 等候，释放后均完成；但 Read 扫描和 workspace 仍需共享 Tokio | PY `read.py:67,112–122,159` 4 个独立扫描工作者，排队取消未打开、运行取消物理工作完成才还工位。AnyIO 默认 40 服务四个同步 workspace 路由和 FileResponse，Starlette gzip 大块另用 40，小块内联 | 机制造成的等待分开登记。独立 Read 在 PY 默认池满时完成，Rust 在 4 许可外还会等待 512 共享池，实际阻断待接线。workspace 同有额外依赖。321091 字节响应在默认池满时 identity 与 gzip 完整一致。依赖（`verify/phase2/records/py-inventory.log`） · 取消与持有（`verify/phase2/um2/wire.jsonl`） |
| C 正架 S1、D 正 S3 | Agent/Provider、`provider/mod.rs:339,345` 与 `provider/transport.rs:469,521–535`、Memory/Usage/Audit | 已确认用户输入、两个 SID 可到 turn_started，Provider 准备和已开始的流终态仍会等共享 Tokio。真实工具轮先停在 tool_call_stream | PY 默认池满时真实 Read、第二个 Provider 和 done 可先完成。Memory 写者独立，读和 Usage 使用默认池，Audit 自有 writer，stop/join 另走默认 | 工具直达与 Provider 前阻分开核验，不能从工具名推断停在 Read。Rust 饱和时 Memory GET 已完成、POST 先等 JSON，metrics/usage 先等编码。DB/Audit 由 D 接线，Trace 与定时任务未做全量动态确认。真实工具轮（`verify/phase2/f52-toolflow/wire.jsonl`） · 服务（`verify/phase2/us/wire.jsonl`） |
| C 正 B1 旧回归与 B replay | `session/owner/tests/composed/wire.rs:158` 仅收 Text；`steer_batch.rs:59–63` 原 90 秒覆盖两个批次 | 旧 C 支持 1024/1025。本轮组合新增保活交错，原盘和插桩均在合法 Ping 失败 | 不能关闭保活、丢帧、调高时限或改小样本 | 仅外部诊断读者收 Ping 并刷新 Pong，1024 正常收口，1025 在全部 ACK 检查点前到原总时限，未证通过。插桩另有 B replay 订阅超时。见 原盘（`verify/phase2/final-0052d747/standard.log`）、诊断（`verify/phase2/steer-ping-0052d747/diagnostic.log`） |

## 第一阶段记录

交付 `799ac0264302c6fe1f68ace4c996f8040a8467d5`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。Rust 路径相对 `crates/wing-gateway/src/`，PY 路径相对 `libs/core/wing/`。本表和以下逐机制分表共同构成 C 组结果。表内独立步骤的旧 SHA、失败及交界说明是不同时间的证据。处置取下表最终状态，复验命令与日志见[交接](handoff.md)。

| 逐项分表 | 证据与适用范围 |
|---|---|
| [C-E01–14](entry/decisions.md) | 入口、状态、发布、订阅、Inbox、Wake、Dream、关闭、在飞批次，E13–14 为组审后结果 |
| [C-H01–12](history/decisions.md) | 历史、投影、冷开、列表、fork、切面和执行线程，H09–12 为组审处理，H12 的 entry 和 agent 续修已合入 |
| [C-A01–15](agent/decisions.md) | Agent、ReAct、压缩、历史、spill、Aside、工具，上游旧阈值与最终执行器实验证据分别记录 |
| [C-S01–20](storage/decisions.md) | 存储、SQLite、索引、文件身份与深度，S16、S18–20 指明未合入的候选及原因 |
| [C-J01–13](join/decisions.md) | 组内接线、各层先后阻断与保留锁的交错，J10.1–3 取代早期 J10 的宽切面，J12–13 补齐共享池验证 |
| [C-V01–05](verify/decisions.md) | 三轮真实网关输入、阈值、持有期和明确失败，V02 分打开和扫描，最后一表对应 799ac026 |

## 最终状态及优先于阶段结论的修订

| ID | Rust 执行链 | 对象、持有期及原满载行为 | PY 依据或必要交错 | 最终处置 | 对照、证据与风险 |
|---|---|---|---|---|---|
| C01 | `session/owner/mod.rs` job、Gate，`operations.rs` settings，`dream.rs` install | 每 Core 256 请求、64 控制至完成，每 SID 16 等待者，拒绝请求。关闭每批 16 | `session/manager.py:1094–1129,1703–1798`。stop 与登记间漏任务会提前关闭，首次 attach 与安装交错会漏 Dream | 删配额，保留登记、同 SID 加载与设置代际、关停等待 | R0 命中准入拒绝。321 jobs、65 控制、20 等待、18 关闭见 C-E 和 C-J01 |
| C02 | `post_message` → `live.rs` claim、Batch → `history.rs` confirmed inputs | 64 条、16 MiB 每 SID 及 128 MiB 共享输入租约至确认或移除。独立近期 RID 表 1024 条 | `agent/inbox.py:64–93,142–158`、`agent/react_loop.py:193–268`。同 RID 不能被两次认领，近期表旋转会淘汰成功批次首项 | 删输入配额。保留 1024 近期去重与在飞占用，改用批次凭证决定确认，未知写仍 fence | R0 第 65 条 503，最终 V01 的 72 积压、73 条有序唯一落盘。受审版 1025 误报，最终 1024、1025 均获后继 Provider 及成功终态。见 C-E13、C-J02 |
| C03 | `load_locked` → history topology → Agent journal → storage scan | 冷开 4 槽、历史行和字节、常驻、水合、拓扑、活跃链以及 16 行尾缓存。满时拒绝或要求重开 | `context/chain.py:170–254`、`store/file.py:315–334`。未确认行不能进入可见切面，父链或代际不符仍须重开 | 删除各层容量判断与 ring，保留提交写者与可见代际 | R0 第五冷开、第三扫描被挡。最终各 6 个冷闸仍持有时暖 SID 已完成。长历史、尾部 18 行、真实 EIO 见 C-J03–04、C-V02、C-A |
| C04 | `projection.rs`、`operations.rs`、`history/topology.rs`、`operations/fork.rs` | 读和投影各类 2 工位、4 次变化 409、字节拒绝、每 fork 4/16 许可、物理行与媒体阈值 | `runtime.py:882–932`、`session/fork.py:24–62`。两次读源间若有提交会混代。State 保持原切点，逐节点借用索引，发布前重验 owner | 删除预算、长链持锁和转换期源 Gate。保留准确前缀、源代际、child 占名及 EIO 不发布 | R0 第五 fork 503、200 万行 rewind 拒绝，最终受控旧读期间新确认和另一 SID 前进，长前缀复制、冷开和父链通过。C-H、C-J05–06，B 出口另列 |
| C05 | `live.rs`、`stream.rs` → `Hub` → socket feed | 每 Hub 256 订阅、128 条、缓存 16 MiB/大项 96 MiB、草稿 4 MiB、timing 256 及准备工位，满时拒绝或丢刷新 | `session/session.py:805–871`、`gateway/server.py:603–715`。原子注册与切面、单流发布次序不能拆 | 删本地丢弃、截断及工位。保留真实关闭、错误通知、代际及 FIFO | 257 订阅、97 MiB、18 MiB 积压、共享 refresh 取消和后继有序见 C-E、C-J05/07。B 的连接级计费、重绑和 EOF 联调未完成 |
| C06 | `agent/` history、compact、tools、aside、stream、spill | 写回、水合及工具固定工位、字节账、缓存、8/64 Aside 和问题长度、观察者确认阻断 HTTP | `agent/tool_executor.py:175–228,274–401`、`agent/aside.py:333–360`、`spill.py:44–46,68–140`。已生成答案不依赖旁观者写回，工具提交仍按顺序 | 删除无依据准入、跳过和提前终止。保留真实模型取消、独立副任务确认、64 MiB 单 spill、早于 spill 的完整事件和回执告警 | 第九与第 65 Aside、慢端 HTTP 409→200、17 Ask 到达并确认，spill 成功与 EIO，五项大型样本见 C-A、C-J08。N1 提示同源待接口协同 |
| C07 | `storage/executor.rs`、`session.rs`、`scan.rs`、`spill.rs`、`session/append.rs` | 固定 8/2 作业、64 准入、每 SID 8 等待、读句柄/聚合字节、fork stage、spill writer 32 等拒绝或排队 | `store/file.py:404–484,730–746`、`store/history.py:12,185–226`。同名跨后端和真实别名认领排他，大小写不同独立目录各自前进 | 按需文件作业，真实 OS 拒绝可见。保留同文件写序、已承接清理、trace 32 MiB 单行和正确代际。普通文件 JSON 深度见 C12 | 原大小写折叠导致挂起。返修后 `CaseReview` 目录 fsync 未放行时 `casereview` 水合完成，FUSE 同 inode 不重复，EAGAIN 后同名可再建。C-S、C-J11 |
| C08 | `storage/session/archive_index.rs` → movement、archive | 早期固定 4 次重试耗尽 409，受审版目录锁跨慢盘及无关 lane 等待 | `store/file.py:1391–1450`。旧行不能贴新代，索引更新丢失会损坏时间与可见性 | 删固定次数和跨慢盘的全表排他。冻结目录事实及稳定读端，索引变更仍按真实版本串行提交。保留 PY 归档压缩 8 KiB 候选、256 个成功文件或 256 MiB 原始字节后停止 | 同一目录换代前未取得读端时该条在下次扫描呈现。元数据、标题、索引修复分别暂停时 B 仍获 ACK，反向等待也通过。原盘 300 对 15.22 秒。C-J10.1–3、C-S17 |
| C09 | `database/worker.rs`、`database/connection.rs`，Wake handoff | SQLite 64 条及队列寿命、每 SID handoff 32。满时拒绝或延迟交付 | `db/database.py:193,436,509–512`、`memory/sqlite.py:559,667,694`、`wake/service.py:451–501`。事务不能与另一 job 混写，真实提交后才交接 Wake | 去掉队列计数和自创寿命，保留连接 owner、真实 busy、回滚、WAL 顺序、同源 epoch 和一次性结果 | 41 Ask 与 Done、持写锁时 34 个读请求完成。D 生产端口和 Audit 接线未联合验证。C-S、C-J09 |
| C10 | Agent compute、owner 历史/事件、workspace、SQLite join | Tokio 1.54.1 默认共享 512 阻塞线程，受审版满时无关 SID 无法进入 Provider，停机等不到回执 | `agent/tool_executor.py:176–214`、`session/session.py:737–761`、`gateway/app.py:120–133`。必须先收齐真实 owner 结果再关停 | 独立执行阻塞操作，单独 join 线程只处理已启动连接的退出。保留同 SID 提交和运行错误 | 1/512 两种门内独立工具、确认、workspace、冷开和完整关闭均成功。C-H11、C-E14、C-A02 补充、C-J12–13。按需线程及空闲存储线程有真实 OS 成本 |
| C11 | B `session/http`、`boundary/event`、`platform/ws` 和 D `services`、`provider` | 旧入口、编码、重放和传输叠加，旧 Memory 32 槽和 Wake 原始事件大小上限 | `gateway/frames.py:33–39`、`gateway/server.py:82,644–715`、`memory/sqlite.py`、`wake/service.py:451–501` | 外域接线待联合候选验证，精确保留每连接 128 MiB 含写入中，8 MiB 分片、16 MiB 单帧，保留真实审核日志策略 | C 候选 88,081,389 字节历史冷开 200，原外围 GET 与初始回放 503。架构 B3–5/B7/S2、正确性 B3/S3 见交接 |
| C12 | `storage/json.rs` → `boundary/storage.rs` → 目录、fork、Agent、投影 | 仍有 R0 普通文件 JSON 1000 层拒绝，1100/1500 层导致 500 | 锁定 CPython 3.12.13 `_json` 的 C 递归余量依调用栈。1100、1500、9986 层样本合法，40000 层读跳行、写整批失败 | **B6 待决，未批准该限制**。单独移除会使合法样本在跨域 `Document` 递归析构时崩溃。隔离候选 `420466cd` 禁止单独合入 | C-S16、18–20 的原生矩阵、同字节 GDB 调用链与字段原型。需全域更换记录所有权并复验，不能用更大的固定值近似 |
