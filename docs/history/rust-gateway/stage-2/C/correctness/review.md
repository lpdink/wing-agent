> 来源 `T/C/correctness/review.md`，原件第 1–55 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# C 组独立正确性审查

受审 `a97bd697550c1f79ef5fb9ee933c834252755772..4d9534c2b315c00529343730eea2c127db4f4007`。Python 唯一基线 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。核对三条实合并的双父差异、主线 History 变更、Agent/Storage/Entry 的返修与 `73617387`、`4d9534c2` 的最终接线。以下 Rust 行号按受审 SHA，Python 行号按唯一基线。结论：**需返修**。

## B1 · C · 1025 条已持久化的 steer 输入被误判为写入未确认

- 位置：`crates/wing-gateway/src/session/owner/live.rs:41,359,393,401,757,870`，`session/owner/history.rs:585,609`，`agent/mod.rs:759,769,797,806,825`。
- 证据：当前轮工具在飞期间入队 1025 个不同 RID。`take_batch` 一次取全。持久化成功后，`ObservedLog::append_locked` 调 `commit_confirmed_inputs`，结清所有 pending 和 Wake 输入，并向 `recent` 插入所有 RID。`remember` 按 PY 保留 1024 个历史 RID，随即淘汰首项。`Batch::finish` 却把 `recent` 当本批提交凭证，计出 1024/1025，在 `SteerDisposition::Committed` 下错误地置 `fenced` 并返回 `WriteUncertain`。`Batch::drop` 也依赖同一查重表。Agent 会报告 `steer Committed reservation could not be confirmed (input committed): steer input has no observed commit`，原轮后续 Provider 调用收不到合并输入。R0 `session/owner/live.rs:41` 的 64 条入口上限掩盖了该交错。PY `agent/inbox.py:64–93,153–158` 中队列可全量 drain，1024 仅管最近 RID 查重。`agent/react_loop.py:193–268,410–419` 持久化整批后由实际写入结果决定提交，随后才更新查重表并继续 ReAct。
- 建议：由会话所有者按在飞批次身份记录已确认的实际输入，供 `finish` 和 `Drop` 消费。保留 PY 的 1024 个历史 RID 查重窗口，保留部分确认或写入未知时的 fence，直到批次结算前保留其活跃身份。
- 验收：阻塞第一轮工具，将 1024 和 1025 条输入分别越过公开 ACK 关口后释放工具。核对每个接受 RID 恰好持久化一次、原轮第二次 Provider 收到完整且顺序一致的合并输入、`turn_result`/`done` 成功且没有误触恢复。复验真实部分写、取消、重复 RID、1024 查重窗口旋转及 Wake 确认。当前验证结论：静态执行链确认。置信度：高。

## B2 · C · 归档列表长时间持跨 SID 排他锁，传播慢盘与排队

- 位置：`crates/wing-gateway/src/storage/session/archive_index.rs:519,532–646`，`storage/session/movement.rs:342–359,398,935,939,997`，`storage/session.rs:352–381`。公开入口 `session/http/routes.rs:468,486`，`session/owner/operations.rs:527–532,587–624`。
- 证据：`4d9534c2` 给归档读切面加 `catalog_cut.write()`，横跨目录遍历、全量 SID 顺序读、待结算证明、缺行时的 summary/标题 I/O。A 的读盘或 lane 等待会阻断无关 B 的 prepare、settle、ack 及 abort。逆向同样受影响：`at_move` 先拿读 guard，再等同 SID lane，排队的 catalog writer 会把后来的 C 移动也挡住。读视图需要目录归属和 generation 一致，跨所有 SID 持有实盘及等待不是证明该一致性的必要条件。PY `gateway/routes/session.py:1029–1078`、`session/manager.py:1193–1245,1328–1343` 在事件循环无挂起区间调用，`store/file.py:1391–1450` 以目录快照和双向对账确定列表，并允许快照后新增目录在下一次列出。Python 同步 I/O 的事件循环停顿存在，本轮约束要求 Rust I/O 隔离。已有 Rust `archive_catalog_cut_cancels_a_waiting_move_and_preserves_summary_generation` 直接占用同一把锁，证明等待可取消及 generation 检查，未验证真实慢读期间无关移动能完成。
- 复现：独立 `wing-gateway` 进程，合成归档 `slow-a` 与 live `live-b`。健康就绪后去掉合成索引以迫使重建，`LD_PRELOAD` 只用 FIFO 卡住 `slow-a/metadata.json` 的第一次读取。`GET /api/session/archive` 进入慢读时 `/api/health` 仍为 200，但并发 `POST /api/session/archive` 的 `live-b` 在释放前仍于 live，局部观察超时 2 秒。释放后 A 的 GET 与 B 的 POST 都为 200，B `changed:true`，最终列表两个 ID 均在，进程 SIGTERM settled 正常。
- 建议：保留同 SID 移动所有权与确认，缩小共享同步到可冻结的目录归属发布；逐 SID 实盘读取与修补在切面同步之外。为读取捕获的条目提供独立的代际证据，明确快照后变化的合法呈现。保留索引读改写防丢更新及真实 I/O 错误。
- 验收：在真实公开入口重复上述门控，A 阻塞时 B 必须到达业务并完成归档或恢复，释放后核对列表切面、时间戳、旧 generation、取消和失败修复。验证反向交错，某个移动在同 SID 的 lane 等待时，无关移动可完成。当前验证结论：公开 HTTP 实测复现。置信度：高。

## B3 · B 接线 · Owner 接受完整数据后，公开 HTTP/WS 层仍有非 PY 上限

- 位置：`crates/wing-gateway/src/session/http/mod.rs:68–71`，`session/http/routes.rs:188–222,536`，`session/http/wire.rs:294–355`，`session/http/budget.rs:8–12,58–60`，`platform/ws/mod.rs:156–159`，`platform/ws/wire.rs:21,84`，`platform/ws/registry.rs:414–449,649`，`platform/ws/delivery.rs:21,33`。C 交界为 `session/owner/stream.rs:17,25–31,269–332` 和 `session/owner/mod.rs:1287–1414`。
- 证据：发送 HTTP body 仍限 16 MiB，读取、历史、通用编码与变更仍争各自 4 个 permit，历史另有同 SID 2 个，跨限直接拒绝。订阅首包及刷新在 C 已形成完整切面后仍被固定整文档预算拒绝或转成 `Lagged`，WS 序列化亦有进程级工位和字段/深度上限。B 的 fence 表满会让 C 退回普通事件投递并记录警告，4d 的 HTTP Aside 正文按成功保留，实际 WS 成功由接线验证。PY `gateway/routes/session.py:249–282` 使用普通 FastAPI body；`gateway/server.py:82,603–695` 和 `gateway/frames.py` 对出站按每连接 128 MiB 待发字节管控，并依 8 MiB 出站分片软阈值、16 MiB 单帧硬限保留可重组完整事件。这些限制的对象和失败方式与 Rust 入口、投影或全局编码工位有别。
- 建议：由 B 修正 HTTP/WS 入口、完整事件分片、每连接字节记账和失败可见性；C 保留无配额 Owner 和连续事件的组装顺序。B/C 同步解除 Owner 对 `session/http/budget.rs` 的依赖，C 的轻重分流只能影响执行路径。
- 验收：公开 HTTP 发送跨旧 16 MiB 并验证持久化，重放/刷新跨旧整文档阈值且按顺序完整重组。并发请求越过旧工位仍进入业务，慢连接按 PY 128 MiB 结算，快连接持续收到正确事件。区分初始订阅失败、已建立订阅失败和真实断连。当前验证结论：受审快照静态执行链确认，B/D 集成 SHA 未在本次审查范围。置信度：高。

## S1 · C 与 B 接线 · Agent 与 owner 的阻塞工作仍汇入共享固定工位

- 位置为 `crates/wing-gateway/src/agent/history.rs:129–145`，`session/owner/projection.rs:630–647`，`session/owner/history.rs:483–497`，`session/owner/history/topology.rs:85–110`，`session/owner/stream.rs:79–98`，以及生产入口 `crates/wing-gateway/src/main.rs:58–61`。`Cargo.lock:4312` 锁定 Tokio 1.54.1。该依赖的 `runtime/builder.rs:324` 默认 `max_blocking_threads: 512`，`runtime/blocking/pool.rs:471` 达到工位上限后等待。磁盘作业已走独立 `storage/executor.rs:50–109`。
- 证据为 Stage A 的慢 Agent/投影调用可占用同一 Tokio 池，B 的历史事件拷贝、准备及公开编码须等共享工位方能开始，即使 SID 和数据完全独立。Agent 工具入口 `agent/tools.rs:497–547` 的 `join_all` 放开工具任务，但每个任务在调用工具前仍先等待上述池。PY `agent/tool_executor.py:176–214` 在当前循环准备参数、各工具单独 `create_task`，没有跨 SID 的 512 工位契约。PY `gateway/routes/session.py:587,743` 确实把特定列表或缓存操作委托 `to_thread`，其执行方式不能证明 Rust 可把 Agent、WS 与各种投影绑在同一池。
- 建议按实际业务链复核共享工位依赖，独立的慢工作继续在 Tokio 异步工作线程外执行。保留单个事件流与同 SID 历史的顺序，保留真实系统拒绝和关闭结算。验收可以在隔离 runtime 有门控地占满共享池，确认不同 SID 的工具实际执行、历史准备、ACK、订阅事件与确认全部完成。当前结论为依赖源码和生产入口静态确认，未做 512 工位实测。对依赖及执行路径置信度高，对实际规模影响置信度中。

## S2 · C · 重放和分支遍历仍按全历史持有索引锁

- 位置为 `crates/wing-gateway/src/session/owner/history/topology.rs:188–207,456–475`，`session/owner/projection.rs:343–381,533–558,630–647`，`session/owner/mod.rs:1306–1331` 和 `session/owner/history.rs:585–603`。
- 证据为订阅先捕获 `{rows, rejected, tip}` 后释放外层 gate，投影 `History::chain_at` 却在同步索引互斥下遍历整个链。长重放在阻塞线程持锁时，另一个同 SID 请求持有 `State` 等索引，已确认 append 也要进入此索引，进而能连带阻塞同 SID 状态操作并占用 Tokio 工作线程。`projection::run` 能让调用者先收到取消，正在运行的 `Index::chain` 循环仍继续持锁。`4d9534c2` 的 `confirmed_tail` 已证明固定 cut 后可逐行短持锁，保留历史一致性。
- 建议把历史确认的写临界区和整链投影分开，投影按固定切面取已确认资料并在遍历期间检查取消。验收在真实长重放走到一半时门控，确认同 SID 新追加、轻量状态及不同 SID 请求均取得进展，旧重放没有吸收新行，取消不拖住同 SID。当前结论为静态交错确认。置信度高。

## S3 · B/D 接线 · C 删除调用后，严格 Clippy 仍失败

- `crates/wing-gateway/src/session/http/budget.rs:11,12,109` 的两个常量和旧估算函数，以及 `crates/wing-gateway/src/provider/token_count.rs:92` 的 `storage_bytes` 已无生产调用。跨域移除对应死代码，保留确实被调用的序列化、token 计数和识别逻辑。验收用锁定依赖的 `cargo clippy --locked --offline --jobs 2 -p wing-gateway --all-targets -- -D warnings`。当前受审 SHA 产生四处 `dead_code`，退出 101。置信度高。

无独立 N 项。保留依据包括同 SID 主轮与归档代际所有权、已接收输入和 Ask 的身份、历史写入确认及待修复 fence、原子加入订阅与取 replay cut、顺序入队、SQLite 写所有者和事务。

## 保留语义及验证清单

- 入站、确认与关闭。`session/owner/mod.rs:286–305,1082–1185,1633–1678` 的注册与关门同步使已经接受的任务进入同一次 shutdown drain，同 SID gate/claim 和 `live.rs:1543–1641` 的 Agent 所有权制止重复主轮。省掉同 SID gate 会允许关口之后新写入，省掉 RID claim 会让两个请求都通过前置检查。PY `agent/inbox.py:64–146` 把查重、reserve 和 append 放在无挂起段。现有测试 `wire_inbox_accepts_past_64_and_commits_all_inputs_in_ack_order` 通过，验证公开 ACK、重复 RID、Ask 回复、终态及 66 条合并输入完整落到历史。它未越过 B1 的 1024 查重阈值。慢盘独立文件写、超过旧控制配额、真实失败及清理用例通过。
- 订阅、重放与 Aside。Owner 以同一 `State` 临界区建立订阅与捕获 cut，先交付初始化再消费实时队列。刷新三帧在 `stream.rs:212–224` 同组顺序入队，已确认 UUID 在 `mod.rs:1331–1403` 按每订阅去重。确实存在的刷新切面错误由 `Hub::fail` 送出，并由 HTTP stream pump 终止；容量边界仍见 B3。Aside 权威答案独立于 WS 收据，与 PY `gateway/routes/session.py:892–941` 一致。慢订阅、共享刷新取消与重试、真实 WS 两个平行订阅及 Aside observer 离线相关用例通过。
- Wake。`session/owner/live.rs:1240–1267,1686–1712,1804–1876,2050–2065` 的 Ask epoch 与串行 handoff 保护撤销及顺序，只有 `turn_result` 和 `done` 都确认才发 Wake，5 秒只告警并继续等。`session/wake_write.rs:16–40` 保留写作权与双方确认。关掉手持依赖后继续 drain、跨旧 Wake 队列容量有序交接、关闭收件者失败可见、归档客户端取消后清理等用例通过。
- Agent、磁盘和 SQLite。Agent 的工具并发与 PY `agent/tool_executor.py:176–214` 对照；tool spill 的 64 MiB 文件上限与 7 日/256 MiB 清理分别对应 PY `spill.py:46` 和 `background/spill_retention.py:50`，32 MiB 是增量索引读取单行上限，对应 PY `store/history.py:12,208–220`。普通历史读取用例已验证超长记录可确认并重开，索引路径保留限制。同一 SQLite 写连接需在事务作用域串行，Memory 读使用独立连接与快照，对应 PY `memory/sqlite.py:553–577,694–736`。慢写期间 Memory 两个读快照、SQLite 外部写锁下 Wake 注册和清理、写失败结算相关用例通过。
- `cargo build --locked --offline --jobs 2 -p wing-gateway --bin wing-gateway` 成功，`cargo fmt --all -- --check` 和受审范围 `git diff --check` 通过。初次构建用的发行版 Cargo 忽略 `CARGO_TARGET_DIR`，在独占工作树的已忽略 `target/debug` 生成二进制及 `.d`，这两个产物已移入临时目录，随后的构建和测试使用 `git archive` 导出的临时源码快照。原工作树 `git status --porcelain=v1` 为空。
- `cargo test --locked --offline --jobs 2 -p wing-gateway -- --test-threads=2` 首轮库套件 1000 通过、1 失败、4 忽略。唯一失败 `native_metadata_permission_fault_allows_reclaim` 在 userns 映射 root 保留 `CAP_DAC_OVERRIDE` 时未得到预期权限错误。相同隔离下使用 `setpriv --bounding-set=-dac_override,-dac_read_search` 单独补跑，1 通过。`cargo test --locked --offline --jobs 2 -p wing-gateway --lib -- --ignored --test-threads=1` 四项全部通过，包含超过 256 MiB 历史、超过 2 GiB 活动快照、旧 3 GiB 拓扑计量和多候选压缩用例。合计该库 1005 个用例在这些运行中均有通过结果，首轮 cargo 命令本身仍是 101。bin 单测运行中仅被筛选，未计入此数。
- B2 用真正启动的网关二进制和合成会话独立复现。实测在独立 PID、network namespace 且仅 loopback、临时 `HOME`/`WING_HOME`/sessions 及清空编排环境下完成，构建 jobs=2。原始临时日志为 `〔本地路径〕`、`extra.log` 和 `archive-probe/archive-result.log`。收口检查没有存活的本轮测试命名空间进程或网关。

总置信度高。C 的阻塞项为 B1 已确认记录的结算错误和 B2 跨 SID 慢盘扩大。B3 必须随 B 集成重跑，严格 Clippy 待 B/D 接线收口。1025 条真实 steer 验收交退修者；本轮未测 R0/PY 真网关成对结果或生产代码 90% 覆盖率，未把源码对照或用例通过当成这两项的实测。最终受审 SHA 为 `4d9534c2b315c00529343730eea2c127db4f4007`。
