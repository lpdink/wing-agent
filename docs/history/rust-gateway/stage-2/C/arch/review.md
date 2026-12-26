> 来源 `T/C/arch/review.md`，原件第 1–108 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# C 组独立架构审查

**结论：需返修。** C 组仍有跨 SID 的存储锁耦合和额外的历史嵌套拒绝，归档切面与历史投影持锁范围需要收窄。B 组传输和 D 组 Memory 接线阻断了公开业务到达。整组 SHA 的严格 Clippy 当前失败。

- R0 `a97bd697550c1f79ef5fb9ee933c834252755772`
- 受审 R1 `4d9534c2b315c00529343730eea2c127db4f4007`
- 唯一 Python 行为基线 `3969411147d84ad89946a90a1cc1a3e16a94dc95`
- 独占树 `rp-C-arch`。范围为 `crates/wing-gateway/src/{session,agent,storage}`，`session/http` 和 `session/api.rs` 作为跨组接口追踪。以下 Rust 行号相对 `crates/wing-gateway/src/`，Python 行号相对基线的 `libs/core/wing/`。

## 提交与合并面

逐父检查 `8b285396`、`5865f1d3`、`34757c84`，并核对 R0 到 R1 的净变更。历史和投影线为 `309ca2c3`、`b0c86c12`、`74564586`，Agent 线为 `ae4b18b6`、`be2b86c6`，存储线为 `6582e4cd`、`1bc118ba`、`32d2b78d`，Owner 和订阅线为 `b42e072a`、`e0735f27`。组内交叉返修为 `73617387`、`4d9534c2`。范围共 15 个提交、73 个变更文件。工作区依赖声明和锁文件在此范围内相同。

## 问题与验收

### [B1] C · 存储将两个实际独立的 SID 绑到同一写者

- **位置与影响** `storage/session.rs:98` 将 SID 无条件 `to_lowercase()`。`storage/session.rs:306` 将同一套 `Namespace` 分给内存和文件后端。`storage/session.rs:329`、`:352` 将该锁用于整个 lane 操作，持有至阻塞工作完成。相同小写形式的 SID 会在 metadata、历史、resolve 等操作上互相排队。此行为从 R0 保留至 R1。
- **依据与实测** Python `store/file.py:923`、`:955`、`:988` 用真实目录项和实际文件身份判别别名。大小写敏感文件系统上的两个目录各有独立 SID。`store/memory.py:74`、`:92`、`:187` 直接使用原字符串。R1 生产二进制上，我用仓库已有的 `session/owner/tests/real/append_fault.c` 将 `CaseReview` 的 `/api/session/tag` 卡在其目录 `fsync`，通过文件事件确认命中。两个目录 inode 不同。`other-review` 在门控释放前完成 `/api/session/resume`，`casereview` 随后发起的 resume 一秒内仍挂起，释放后返回 200。
- **建议与验收** 将普通读写的 lane 绑定到已解析的 SID 或真实存储身份。把同一 SID 跨后端认领、实际文件别名和目标发布冲突留在命名空间认领边界。重复上述门控，使 `casereview` 在释放前完成水合并读回自己的数据。同时在支持实际别名的文件系统单独确认两个别名只认领一个会话，且同 SID 的归档、写入和 fork 发布仍有序。**验证结论：R1 公开接口复现。置信度高。**

### [B2] C · 归档目录切面将目录所有权与全表读写绑在一起

- **位置与影响** `storage/session/archive_index.rs:532` 拿全局写锁，直到 `:646` 才释放。期间包括可能重读并解析整个 `index.json`、枚举和校验每一 SID、等待各 SID 的 lane，以及经 `:624`、`:869` 从稳定句柄扫历史找标题。反向的 `storage/session/movement.rs:342` 先拿全局读锁，再经 `storage/session.rs:352` 等目标 SID 的 lane，并跨整个准备、安装、同步或 ACK I/O 持有。Tokio 的写者优先意味着 A 的 move 尚在等 A 的 lane 时，排在中间的列表写锁就能阻止后到的 B 进入 move；列表一旦取得切面，也能因 A 的标题扫描阻止已有独立 lane 的 B。
- **依据** Python 公开归档列表经 `gateway/routes/session.py` 的归档 GET 进入 `session/manager.py:1328`、`store/file.py:1391`。目录与索引对账在同步区间完成，归档的目录身份读取与移动需要一致性；`store/file.py:1173`、`:1201` 也维护文件写入、压缩安装和移动的顺序。R1 的文件标题在 `archive_index.rs:869` 已经从固定的历史句柄读取。这一步可和目录所有权切面分离。对索引读改写保留独立串行点也有实际交错依据，两个 move 同读旧表、分别替换会丢一条记录。
- **建议与验收** 让切面的边界覆盖目录身份、generation、可见性凭据和稳定读句柄的捕获，将标题扫描、全表解码或投影和修复移出该切面。先解决同 SID 等待再进目录提交临界区，保留同一代凭据校验及索引写者对账。门控 A 的捕获后读尾、再门控 A 取得 lane 之前的等待，两种情况下分别证明 B 越过移动提交和 ACK。再以 A 的 restore 后重归档交错校验旧切面行仍与旧 generation 对应，取消时无假确认。现有 `archive_index/tests.rs:233` 手持写锁证明等待可取消，未检验真实列表持锁期间另一个 move 的到达。**验证结论：代码交错成立，相关现有测试通过，未单独注入真实列表标题扫描停顿。置信度高。**

### [B3] B · C 的完整分支和回放仍在公开出口被拒绝

- **位置与影响** `session/owner/operations.rs:438` 与 `session/owner/mod.rs:1331` 生成完整结果。`session/http/routes.rs:359` 和 `session/http/wire.rs:338` 在该路径保留 16 MiB 响应上限以及四个读编码工位。`session/http/routes.rs:188`、`:209` 和 `session/http/budget.rs:53` 在 WS 初始回放、刷新分别检查 64 MiB 完整事件阈值；刷新失败转 `Lagged`，`platform/ws/connection.rs:821` 关闭失败的订阅。相邻旧策略包括 `platform/ws/mod.rs:70` 的连接、订阅、条数和全局字节限制，`platform/ws/queue.rs:94`、`:397` 的进程共享计费和有界发送，以及 `platform/ws/delivery.rs:21` 的 receipt 数限制。它们都在 C 的内部队列之后生效。C 的 Aside HTTP 结果已独立于 receipt 失败，平台仍负责最终可见的队列和发送结果。
- **依据与实测** Python `gateway/routes/session.py:714` → `gateway/projection.py:119` → `context/manager.py:1282` 完整遍历目标。相同 50,000 条、每条 100 个 `🚀` 的历史先经 HTTP resume，Python 分支 GET 返回 200、23,550,068 字节和 50,001 个目标，R0、R1 都返回 503 `session snapshot exceeds its byte budget`。小历史三端均为 200、2 个目标。相同 68 条各 1 MiB ASCII 的历史用真实 `/ws` 和 replay subscribe，R0 返回 503 `session projection capacity is exhausted`，R1 返回 503 `session snapshot exceeds its byte budget`。Python 返回 200，9 个分片共 71,311,020 出站字节，完整重组 68 条正文，随后顺序收到 `session_init`、`context_stats`。分片均位于 8 MiB 软阈值内。Python `gateway/frames.py:33` 和 `gateway/server.py:644` 的可执行限制是 8 MiB 分片、16 MiB 单帧硬限和每连接 128 MiB 待发帧字节。
- **建议与验收** B 组在 HTTP、WS、列表专有出口清除对应的自创拒绝策略，保留真实连接状态、同一连接事件顺序、分片及其原计费。以上同输入要求结果完整到达。再持住早期编码任务、写慢连接和初始 replay，证明后续独立请求、其他连接到达真实业务。越过正当的单连接待发字节限制后核对回收与显式失败，完整验证刷新、列表 reset 和断连。
- **跨层归属** `session/owner/{live.rs:37,stream.rs:17}` 仅使用 `event_resident_bytes_bounded` 来选内联或卸载，评估失败也进卸载分支。B 删旧预算时要给 C 保留独立的轻量执行分流入口，或由 C 将执行分流下沉到事件层，由 B 保有 wire 计费。**验证结论：HTTP/WS 拒绝均经真实三基线验证。其余出口上限经代码核对。置信度高。**

### [B4] D · Memory 独立读端口未接入生产，HTTP 与服务层仍会先拒绝

- **位置与影响** `storage/database/worker.rs:365` 已实现独立只读连接，`storage/mod.rs:421` 暴露 `memory_reads`。生产 `services/mod.rs:82` 只把 `memory_db` 交给 `open_memory_with_handle`。`services/memory/mod.rs:321`、`:393`、`:451` 使只读查询经同一端口和 32 个服务槽排队。`services/memory/routes.rs:226` 另有请求体容量拒绝。直接测试 `storage/database/tests.rs:1023` 证明读端口可用，覆盖不到实际启动接线。
- **依据与实测** Python `memory/sqlite.py:559`、`:667`、`:694`、`:709`、`:722` 首次初始化同一 schema，之后一个持久写者处理写操作，每次读通过独立只读连接和事务读取快照。Python `memory/service.py:276` 保留读写业务超时。真网关实验先写一条种子，再在各自隔离的 `memory.db` 上持有真实 SQLite `BEGIN IMMEDIATE`，并行提交 40 次合法 POST。R1 在锁仍持有时已返回请求体 503，随后独立 GET 返回 `Memory storage is overloaded` 的 503；释放后合计 32 次 201 和 8 次 503。Python 在持锁期间 GET 返回种子内容和 200，释放后 40 次 POST 均为 201。
- **建议与验收** D 组使生产 Memory 查询及对应 trace 读操作在可信 schema ready 后使用 C 的独立读端口，写者、初始化、迁移、事务和真正 SQLite busy 行为保持归属。清除该执行链上的自创槽及满载错误。用启动入口复验持住 writer 时 GET 真实读到早先确认数据、全部写请求完成并可回读；增加读事务快照、取消后清理、坏 schema 与真实 SQLITE_BUSY 场景。由于 Python 读事务用 `BEGIN` 和连接关闭收口，接线时还要验证 Rust 只读 authorizer 与 `services/memory/sql.rs:609` 的事务契约以及首次查询。**验证结论：真实 R1/PY 公开接口复现。置信度高。**

### [B5] B/D · 移除调用后留下孤立策略与未通过的集成静态检查

- **位置与依据** 严格 Clippy 在本 SHA 有四个 `dead_code` 错误。B 的 `session/http/budget.rs:11`、`:12` 和 `:109` 为 `MAX_PROJECTION_SOURCE_BYTES`、`MAX_RESIDENT_EVENT_BYTES`、`event_resident_bytes`。D 的 `provider/token_count.rs:92` 为旧容量估算所用的 `TokenCount::storage_bytes`。C 净 diff 已删除对应扣额调用，`storage/disk.rs:433` 仍通过原有序列化适配器写实际数值。
- **建议与验收** 由归属组删除孤立项及只覆盖旧行为的引用。B 保留 B3 所述的内联/卸载判别能力，D 保留原有 token 数值编码和精确回读。以整个拼装 SHA 的严格 Clippy 和原 token/disk 断言验收。**验证结论：`cargo clippy --offline --locked -j2 -p wing-gateway --all-targets -- -D warnings` 退出 101。置信度高。**

### [B6] C · 文件历史的固定嵌套深度拒绝了 Python 能打开的会话

- **位置与影响** `storage/json.rs:5`、`:26`、`:67` 固定在 1,000 层返回 `HistoryTooLarge`。普通文件历史通过 `storage/scan.rs:181`、`:268` 触发这条路径，公开 resume 返回 500。写入也经过同一限制，见 `storage/session/append.rs:219` 和 `storage/session.rs:1004`。阈值从 R0 保留到 R1。
- **依据与实测** Python `store/file.py:125`、`:315` 经 `store/history.py:16` 调用 `json.loads`，没有 1,000 层判定。隔离的锁定依赖 Python 网关和 R1 使用同一条合法 user JSONL 记录，附带 1,100 层的 `vendor_metadata`。Python resume 返回 200，分支返回原 uuid 和完整 `legal persisted history`。R1 resume 返回 500，网关日志为 `HistoryTooLarge`。同一 CPython 3.12.13 的 `json.loads`/`json.dumps` 还成功往返了 1,500 层样本。
- **建议与验收** 阈值没有足够的同语义基线。让普通历史可用性匹配实际可解析、可投影的 Python 历史，通过迭代或其它栈安全的解析、编码和数据生命周期处理保护正确性。用相同历史验收 resume、分支、重开、fork 和已确认 append，并分别验证真实不可解析的输入和 trace 特有的行长规则。**验证结论：真实 R1/PY 对照复现。置信度高。**

### [B7] D · Wake 接收完整终态时仍可因字节或工位拒绝投递

- **位置与影响** C 在 `session/owner/live.rs:1686`、`:1854` 将已确认的结果按序交给 Wake。`services/wake/mod.rs:40`、`:957`、`:1055`、`:1313` 仍按 256 事件、每事件 512 KiB 及 16 MiB 合计裁决。单个合法的大 `turn_result` 在空队列上也可记 loss 并返回 `Overloaded`，随后在 C 的 `live.rs:1871` 发布失败通知。D 的 `dispatch.rs:30`、`:345` 还设有全局及每次 fanout 固定工位。
- **依据** Python `wake/service.py:451`、`:476` 为每个合法 Done/Ask 创建任务，不先按事件字节或跨 source 配额裁决。`:478`、`:496` 顺序处理同一个事件的活动触发器。`:510` 进入 `wake/envelope.py:28`、`:50` 的 Done 摘要上限，源端原始大正文仍可触发合法投递。Rust `services/wake/envelope.rs:24` 同样实现合法摘要，但在过大的事件上到不了这层。
- **建议与验收** 在 D 移除缺乏 Python 依据的生产拒绝及跨 source 工位，保留同一 source/触发器对应的确认、整支静息、耗用次数、取消、失败通知和真实持久化错误。将一个超过 512 KiB 的 source 终态沿真实 Provider、Owner、Wake 写到 target，核对摘要、目标业务到达、唯一持久确认和次数扣减。再持住早期独立投递，在实际业务端观察越过旧计数的后续 source。**验证结论：生产代码链和 Python 摘要链均已确认，未独立运行大终态的端到端 Wake 场景。置信度高。**

### [S1] C · 全历史工作仍可阻塞事件循环任务和共享 CPU 执行资源

- **位置与交错** `session/owner/history/topology.rs:188`、`:197`、`:456` 在一把同步锁内跑完整链，`session/owner/projection.rs:350`、`:370` 从阻塞线程调用。此时同 SID 上 `Snapshot::capture_fields`（`:250`、`:256`）或 `ObservedLog::append_locked`（`history.rs:585`、`:603`）拿着 owner state 的同步锁等待拓扑锁，执行这些调用的 Tokio 线程会被卡住。`operations.rs:1895` 又在持 owner state 锁的阻塞闭包里生成全量 `fork_visibility`。`operations/fork.rs:90`、`:309` 的过滤、消息转换、`remap_row`、递归 `retained_bytes` 仍在 async 任务中逐记录执行。单记录无旧上限，超过原门槛的合法记录能放大这段工作。`live.rs:1078` 在同步 `EventSink` 上运行 `block_in_place`，当前线程 runtime 下直接 join 新线程，同一 task 内其它分支也不能在这个区间前进。
- **依赖与建议** `agent/history.rs:129`、`session/owner/projection.rs:630`、`stream.rs:87`，以及 `history/topology.rs:99`、`history.rs:483` 同用 Tokio 默认 blocking pool。锁定 `tokio 1.54.1` 的 `runtime/builder.rs:324` 默认额外 blocking 上限为 512，提交路径和订阅复制共享该工位。Python `agent/tool_executor.py:209` 并发启动全部工具，`gateway/session_list.py:109` 则确实执行 `to_thread`，两者的对象和作用域不同。优先使用 `confirmed_tail` 已实现的短节点借用和版本切面，对同类链遍历复用；将 fork 的大记录 CPU 工作与持锁发布分开。对新 offload 方式按调用方证明无跨业务工位卡死，特别是旧事件复制暂停时不挡 append 准备和工具到达。保留 state 发布与订阅注册的同一可见切面，以及后续单连接的帧序。验收用可控门闩暂停实际链遍历和大记录转换，同时推动同 SID 发布及无关 SID 的工作，断言旧读切面与新 after-ACK 切面皆正确。**验证结论：执行链与依赖默认值已核对。已有两工位探针和尾部短锁探针通过，共享池饱和及长链互锁未独立注入。置信度高。**

### [S2] B/C · HTTP replay 去重仍假定工具批次至多 64 条

- **位置与依据** `session/http/replay.rs:7`、`:57` 仅读末尾 64 个 tool 行才尝试定位成对的 assistant。若初始切面已含 65 条工具消息、同一批已经附接的延后 `assistant_turn`/`tool_result_turn` 随后出队（例如中断合成后 `agent/mod.rs:1048`、`:1083` 再 `:1110` 发布），第 65 条阻断 assistant 识别，整批可重复出现。`session/http/routes.rs:226` 将该假设用于公开流。Python `agent/tool_executor.py:209`、`agent/react_loop.py` 的整批结果以及 `gateway/routes/session.py:202` 的 replay 均没有这一条数前提。
- **建议与验收** 以批次的实际历史边界识别配对，或者由 C 的已确认切面向 B 提供轻量配对事实。验收应在实际 `/api/session/subscribe` 暂停绑定，交错已确认的 65+ 工具结果和同 RID 晚发事件，证明回放行与后继事件合并后每个结果只有一份，并验证下一批可完整到达。**验证结论：静态交错，未独立注入 65 条配对晚发。置信度中高。**

### [S3] C · 归档轮换验证在组合套件中缺乏稳定余量

- **位置与证据** `storage/tests.rs:1608` 在固定 30 秒内做 300 对 archive/restore 和 600 次并发 resolve/open_reader。独立完整库套件中实际于 `:1651` `Elapsed`。同一测试在同类 NVMe 临时环境单独运行通过，进程总耗时 30.08 秒。命中的断言是测试外层时限。业务断言尚无反例。
- **建议与验收** 将必须恢复的 move/read 交错用可控门闩直接验证，覆盖 rename 前、提交前、ACK 后及同 SID 数据读取。保有现有完整轮换负载作为附加耐久证据并记录阶段耗时。组合套件必须给出稳定结果及真实错误；一条单跑通过无法替代其组合结果。**验证结论：组合超时和独立通过均已观察。置信度高。**

### [N1] C/D · Spill 封顶提示里的字节数再定义了一次策略

- **位置与依据** `agent/spill.rs:60` 直接拼 `67108864`，实际封顶在 `storage/spill.rs:21`。Python `spill.py:68`、`:104` 由持有实际 `cap` 的 writer 生成提示，用户可见文案与执行值同源。
- **建议与验收** 由 spill receipt 提供实际封顶值或同源提示。默认仍以 64 MiB 验收，覆盖刚好等于上限、跨上限的 UTF-8 截点以及实际落盘失败。**验证结论：现值一致，问题是后续变动时的重复来源。置信度高。**

## 七项架构核对

1. **分层与归属。** Owner 管 SID/RID、固定回放切面和持久 ACK，storage 管文件身份、generation、移动和数据库连接，agent 管工具调度和模型上下文。B3、B4、B5 是明确的跨组接线问题。`libs/core/tests/test_layering.py` 的 `FAMILIES`/`FAMILY_RULES` 扫 Python，`crates/wing/tests/layer_guard.rs` 扫 `wing` 前端，本次新增的 Rust Gateway 私有文件无需在两处登记。
2. **最小 diff。** `agent/history_budget.rs`、owner 旧 permit、全局读写 byte lease 的删除直接达成目标。较重的生产变更集中在历史索引、订阅队列、阻塞执行和归档。逐文件核对后，主要可缩减范围为 B2 与 S1 所列全局/全表持有，以及 B5 的孤立预算。测试新增的门闩、进程夹具和大历史覆盖有实际用途。`session/owner/history/fork.rs:14` 所在模块由 `history.rs:24` 限定为测试，生产 fork 对照 `operations/fork.rs`。
3. **重复与模板代码。** `agent/history.rs:129`、`session/owner/mod.rs:1067`、`projection.rs:630` 和 `stream.rs:87` 有相近的 CPU 派发、取消和错误处理，语义分别涉及过期投影、已确认写入准备和顺序投递。按 S1 复用相同语义，同时保留确认操作必须 settle 的差异。Spill 文案重复见 N1。
4. **抽象。** `HistoryCut` 的物理行数和拒绝代数足以冻结只读节点，`confirmed_tail` 的短借用可以复用。`Hub` 按订阅者保持 FIFO，共享 payload 和缓存 refresh 解决确实存在的重复复制。`Namespace` 同时承载真实别名认领和普通状态操作，见 B1。新 `memory_reads` capability 可由 D 接线，见 B4。
5. **契约。** 同 SID state 锁保护 RID 检查、登记、队列入队与主回合认领。Python `agent/inbox.py:74`、`:142`、`:153` 及 `agent/aside.py:147` 在无挂起区间完成同样的判定及登记。移除这些窄同步会允许重复 RID 通过或让两个接收者认领同一轮。`ObservedLog::writer`、经确认提交后的镜像与 storage generation 一起防止迟写、重复 Wake 和未确认历史可见。`Bus` 的订阅注册先于切面外工作，按序 enqueue，失败交给订阅消费者。没有观察到此范围新增公开字段或首次给字段赋非 null。媒体的可选 `name` 由既有磁盘/投影契约和实际测试校验。B2、B3、S2 分别涉及归档可见性边界、公开交付和重复回放。
6. **整洁。** 15 条 commit subject 符合英文 `type(scope): description`。注释扫描通过。`projection.rs:668`、`session/http/replay.rs:71` 的旧阶段代号不表达现行契约，可随 S1/S2 修改时用实际的终态发布行为表述。B5 仍有死代码。
7. **一致性与测试面。** 隔离运行了生产二进制、库测试、二进制入口测试、四项被标记忽略的大样本，以及 PY/R0/R1 的真实公开接口实验。现有用例有门闩证明第 5 个冷打开、fork 和第 9 个同 SID Aside 到达，真实 registry 用例保留队列超过 64 后的 ACK、Ask/feedback 和观察者断开语义。B3、B4 说明内部正向用例无法代表已接线的公开容量行为。组合归档测试证据见 S3。

## 范围内保留依据与跨组复核

| 行为 | 审查结论 |
| --- | --- |
| Inbox 最近 1,024 个已确认 RID | `session/owner/live.rs:401` 对照 Python `agent/inbox.py:64`、`:89`。相同的每会话近期冲突窗口。活跃/排队 RID 另由 state 持有，并非 1,024 条队列容量。 |
| 文件/内存 append、store worker 与 SQLite | 文件 jobs 去掉固定执行工位，空闲线程重用。外部 OS 拒绝保留错误；已接受的 cleanup 在实际线程创建失败时交由幸存 worker 收口。主 SQLite 的串行连接与 Python `db/database.py:193`、`:436` 的连接/RLock/事务归属匹配，5 秒稳态、200 ms 打开尝试和诊断 250 ms 有代码依据。Memory 写者的 `max_workers=1` 也有 Python 明文。独立读接线见 B4，Ops usage 独立 reader 的可见性和其 SQLite 真实错误由 Ops seam 验证。 |
| 普通历史读取、trace、归档压缩 | 普通 JSONL 取消人为行/聚合字节/描述符拒绝；trace 的 checkpoint 分支仍由 `storage/scan.rs:205` 保留 Python `store/history.py:12`、`:185` 的 32 MiB 单行规则。读取 chunk 和 fork 批写是逐步处理，后续数据仍继续。归档压缩从 `session/owner/operations.rs:3132` 使用默认 `ArchiveBudget`，`storage/archive.rs:370`、`:410` 与 Python `store/file.py:1242` 都按每轮成功压缩 256 个文件或累计 256 MiB 原始字节，开始下一文件前判断，单个候选最少 8 KiB。提前产生的压缩结果需在同 SID 再验证后安装；独立 move 和列表切面见 B2。存储 JSON 的额外嵌套拒绝见 B6。公开输入也要单独核查 B 组使用的 serde 默认解码边界。 |
| Spill、ReAct、Ask 与 Aside | Python `spill.py:46` 的单文件 64 MiB 与 `background/spill_retention.py:50` 的后台 256 MiB 是两种作用域。C 的工具完整事件在 spill 之前，模型历史使用实际预览，`agent/tool_executor.py:186`、`:309` 提供基线。合成 ACK、Ask 与单主回合保留所有权同步。Aside 完成后即保留答案，Rust socket receipt 独立结算，Python `agent/aside.py:333` 亦保留已得到的答案。 |
| Wake、Provider、审计 | C 的 Wake handoff 改用无界队列，Ask epoch、终态 receipt 与取消顺序保留。D 须沿 `services/wake/mod.rs:40`、`services/wake/dispatch.rs:30` 追到真实 dispatch，当前 SHA 的固定工位/有限入口仍会在 C 之外生效。Provider 的 `provider/decode.rs:74`、`provider/budget.rs:57` 仍可在 C 之前限制工具参数和流；D 验收独立核对 Python 的 HTTP 连接池 2,000、null 和显式限制。Ops 审计 4,096 条计数有 `audit/writer.py:15`、`:69` 依据，满载与恢复边界依 Python 的 accepted/finished 生命周期核对。 |

## 独立验证结果

测试在本轮提交的 `git archive` 临时副本运行。真实网关和测试用 `env -i`、独立 `HOME`、`WING_HOME`、会话目录、`TMPDIR`，在 `unshare -Urnpf --mount-proc --kill-child` 中只开启本地回环且使用临时端口。Cargo 全部离线，编译 jobs 2，测试线程 2。权限复验和 bin 测试额外去掉 `DAC_OVERRIDE` 和 `DAC_READ_SEARCH`。PY 启动使用本机缓存中匹配该 SHA 锁文件版本和 ABI 的包，未联外网。

- `git diff --check a97bd697..4d9534c2`、`git --no-optional-locks status --porcelain`、`python3 -B scripts/ci/comment_budget.py` 通过。注释扫描 1,362 个文件、0 违规。
- `cargo fmt --all --check` 通过。R0 和 R1 的 `cargo build --offline --locked -j2 --bin wing-gateway` 均通过。R1 有 B5 所列告警。
- `cargo test --offline --locked -j2 -p wing-gateway --lib -- --test-threads=2` 的首次组合运行为 999 通过、2 失败、4 忽略。`native_metadata_permission_fault_allows_reclaim` 初次在映射 root 的 DAC 权限下失败，去掉对应 capability 后单跑通过。`resolve_and_history_open_are_stable_during_archive_moves` 组合超时、单跑通过，详见 S3。四项 `--ignored --test-threads=2` 单独执行全部通过，覆盖 256 MiB 以上 active replay、2 GiB 以上快照、3 GiB 旧 replay 计费与 17 个并发候选。
- `cargo test --offline --locked -j2 -p wing-gateway --bin wing-gateway -- --test-threads=2` 通过 4 项。严格 Clippy 失败，详见 B5。
- 三基线 HTTP 分支和 WS 回放结果见 B3。R1 的真实目录 `fsync` 同字母异大小写隔离实验见 B1。真实 R1/PY Memory 交错见 B4，1,100 层普通文件历史见 B6。生产进程均在本轮 namespace 内收口。触发某一 fsync 的首次备选方案以普通 send 发起、未获得目标见证，已改用公开 tag 路径并取得实际门控见证。

**待决与置信度。** C 修正 B1、B2、B6、S1、S3，再验证实际归档切面和同 SID 反向竞态。B/D 在合并后的同一个 SHA 修复 B3、B4、B5、B7、S2 及上文点明的相关边界缺口。独立审查未测得整域行覆盖率，90% 验收项仍待证实。深层历史修复后的栈安全、长链/共享阻塞池的定点注入、真实列表切面与跨组新接线仍待复验。公开接口的反例和严格 Clippy 结论置信度高，S2 的特定晚发交错置信度中高。
