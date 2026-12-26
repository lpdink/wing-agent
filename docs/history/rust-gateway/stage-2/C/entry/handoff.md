> 来源 `T/C/entry/handoff.md`，原件第 1–91 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# C-entry 交接

交付 `e0735f27a25c2df658ca4fcc1944ecbd6c9af403`，基线 `a97bd697550c1f79ef5fb9ee933c834252755772`。首次提交和独立审查对象为 `b42e072a40f2d77ee906b2da2832172df358e119`。entry 树干净。合流前仍有公开 WebSocket 和其他责任域的阻断，以下是可重放的验证和准确接线位置。[决策表](decisions.md) · [台账](ledger.md)

## 复验与原始输出

```text
P=T/C/entry
CARGO=〔本地路径〕
"$P/isolated/run" "$CARGO" build --locked --bin wing-gateway
"$P/isolated/run" "$CARGO" test --locked -p wing-gateway -- --test-threads=2
"$P/isolated/run" "$CARGO" clippy --locked -p wing-gateway --all-targets -- -D warnings
"$P/isolated/run" "$CARGO" fmt --all -- --check
git diff --check a97bd697550c1f79ef5fb9ee933c834252755772 HEAD
python3 scripts/ci/comment_budget.py
```

- 执行器用 `bwrap --unshare-net --unshare-pid`、私有回环、HOME、WING_HOME、Cargo 缓存和 `〔本地路径〕`，掩盖宿主 `.wing`，清除编排身份。Cargo jobs 2，关闭增量和 dev/test debug。真实 HTTP/WS 测试走独立进程命名空间中的回环随机端口。全包取 2 个 libtest 线程以降低共享实验机上的调度噪声。隔离脚本固定 entry 工作树路径，`run-r0` 固定到 `isolated/r0` 的 R0 导出，仅添正向测试和夹具打点；产品源文件为原 R0。
- R0 原测试 137 项通过，含原有满载拒绝语义。额外同场景 R0 均退出 101，确认真实第 65 条输入 HTTP 503、普通请求持有 256 后 `Overloaded`、65 个控制触发 `Overloaded`、Gate 和 settings 拒绝、关闭第 17/18 个 owner 未到公共屏障、Aside 的观察者断开 HTTP 503。R0 原套件（`C/entry/logs/r0-owner.log`） · 真实 Inbox（`C/entry/logs/r0-wire-inbox.log`） · 普通请求（`C/entry/logs/r0-job-rejection.log`） · 控制（`C/entry/logs/r0-independent_interrupt_jobs_enter.log`） · 设置（`C/entry/logs/r0-settings_waiters_release.log`） · 关闭（`C/entry/logs/r0-shutdown_starts_all.log`） · Aside（`C/entry/logs/r0-aside-observer.log`）
- 首次提交普通全包 950 库测试和 4 入口测试通过。追加修复的生产代码运行插桩全包，952 库测试、4 入口测试通过，追加提交前一处测试断言改用借用切片后又跑 7 项 Aside 用例，全过。追加生产 build、Clippy、fmt、范围 diff 和注释检查均通过。Clippy 同时报告三项 R0 已有 Cargo manifest 未用依赖警告 `image`、`tracing-appender`、`walkdir`。开发中全并行 owner 首轮有旧容量断言及终端通知失败，第二轮已有 native 用例在 `compact_tool_update` 等待超时，集中和最终全包均通过。独立 reviewer 去除命名空间 DAC 特权后 145 owner 测试通过。首提交全包（`C/entry/logs/r1-package-final.log`） · 最终插桩库测试（`C/entry/isolated/cov/unit-lib.log`） · 最终 Aside（`C/entry/logs/delivery-aside-final.log`） · 最终 build（`C/entry/logs/delivery-build.log`） · 最终 Clippy（`C/entry/logs/delivery-clippy-final.log`）
- 覆盖率用 Rust/LLVM 23.1.5 插桩的两份测试 harness，分母为正常生产 gateway bin 加 rlib 含 LLVM 覆盖段的对象的映射行并集，分子为同文件同源行正计数。`58305 / 63164 = 92.3073%`，`llvm-cov` 记录一条函数计数数据不匹配告警，分数按源行映射。采集后只改测试的借用断言，生产文件字节与插桩时一致。初算脚本判路径时遗漏 LLVM 的相对路径，已用原始 LCOV 归一相对路径复算，未丢任何生产文件。全局合流后须重跑生产覆盖率。复现命令 `"$P/isolated/run" /usr/bin/bash "$P/isolated/cov/run"`。归档中的已有原始数据可通过 `collect.py --report-only` 复算。分子、分母及文件表（`C/entry/isolated/cov/report.json`） · 复算输出（`C/entry/logs/review-s2-coverage-report.log`）

## 独立审查处置

| 项 | 处置及证据 | 待合流验证 |
|---|---|---|
| B1 每连接待发 128 MiB 与跨 SID 顺序 | 确认阻断。C 的内部 Hub 已保留真实订阅单流 FIFO 和取消。现有 B `Client::forward` 在独立 feed 消费后首次计费，无法计入先前发布、仍在复制或投影的待发事件。本域接口处置见下节 | 两 SID 共用一个连接。受控暂停前一条大事件准备或 writer 时，后来小事件不得越过。按帧真实字节达到 128 MiB 仍接收，加一触发仅该连接的公开回收，另一连接继续。实际连接标识跨重绑保持一致，初始重放先于该 binding 后续事实 |
| B2 Aside 成功被观察者交付失败覆盖 | 已修复。`AsideEvents::publish` 记录 socket 注册及异步 fence 的错误，并从 HTTP 上下文保留已经产生的答案。正常 receipt 等待、当前 generation、请求 cancel 和真正模型中断路径继续生效。R0 真 HTTP 503，R1 双连接的真实断开交错 HTTP 200，健康 WS 完整终帧同 RID。组件注入 `Unavailable` 和 `TimedOut` 的回执，两个终帧内容完整；真实模型和中断原用例通过 | B 合流后在真实 writer 停读和双连接换代上重跑，包括 receipt 超时在 transport 输出的可见信号 |
| B3 公开链叠加旧容量 | 确认合流阻断，entry 现有协议接口可独立编译。history 的冷开、Inbox 构造投影、回放和 Refresh，B 的 HTTP/WS 路径，Agent/Aside、D Wake、C-storage 按归属接线。当前 R1 本地 SQL、投影、传输等旧拒绝仍可达 | 真实大 replay 加紧随后继输入、冷开跨 4 槽、并行 Aside、Wake → 目标 → SQLite/历史确认、归档和停止。不得用 entry 本地绿灯代替公开合流验收 |
| S1 正常 EOF 被视为连接失败 | 确认跨域。C `Live::close → Hub::finish` 已让内部先交付终帧和 dropped IDs，再见 EOF，并拒绝在关闭后新注册。B `forward_subscription` 当前把未取消的 session `None` 走 `SUBSCRIPTION_FAILED`，验收时 writer 落后可丢掉已进入 outbox 的最后诊断 | B 在 feed 端根据正常 EOF、代替/取消及真实 Err 选择退出路径。真 WS 让 writer 在终帧前受控落后，确认终帧内容、关闭原因和不影响其他绑定 |
| S2 复现与覆盖率 | R0 job 的首次超时已用同一受控任务测试的立即提前完成分支复现到明确 `Overloaded`，追加实测 R0 65 控制拒绝和 Gate/settings/关闭。最终插桩独立生产行映射 92.3073% | 合流后的公开积压、完整分片与冷开，随后重验发行候选产物 |

[独立审查](review.md) · 派发收据（`C/entry/review-receipt.json`） · 长等结果（`C/entry/review-wait-01.json`）

## 合流文件与接口

- B WebSocket。`boundary/event.rs::{ConnectionRegistry, EventSubscription, DeliveryFence}`、`session/api.rs::subscribe_socket`、`session/http/routes.rs::subscribe` 现通过 `bind_session_with_initial` 后激活 owner 的 socket filter。`owner/stream.rs::{Hub::publish, activate_socket, publish_aside}` 是匹配完成、事件仍未离开 owner 的边界。`platform/ws/{registry,connection,queue,wire}.rs` 的 `Client::forward`、`forward_subscription`、Outbox 与帧编码是单连接计费、排空、回收和顺序的边界。集成需有一个连接级有序接收入口，在筛选命中的发布边界接收同一连接的所有 SID 数据。该入口兑现精确分片字节的唯一一次待发记账直至写完，涵盖初始、普通、refresh 与 fenced terminal；应保留初始加载和随后 live 的因果切点、绑定实例隔离、8 MiB 分片点与 16 MiB 单帧规则。B 现有直接 client/global `EventSink` 不接受 `Audience::Session`，逐 SID pull stream 对应的 `Client::forward` 也缺少先前已发布事实，无法在 entry 一侧借现有 API 修复 B1。排序、昂贵编码的 offload 和预算托管需要由同一接线交付。`owner/stream.rs::inline_clone` 与 `owner/live.rs::prepare_snapshot` 仅用 `session/http/budget.rs::event_resident_bytes_bounded` 分流是否复制或准备在阻塞线程。如 B 删除旧 budget 模块，则须迁移此有界成本探测到合适位置，探测耗尽统一选 offload。
- C-history。`owner/mod.rs::post_message` 中 `Core::project_on(&core.inbox_views, ...)`，`subscribe_session` 中 `reserve_snapshot`、`HistoryPin` 与 materialize/clone，`owner/live.rs::{State::snapshot_bytes, Bus::refresh, Refresh, reserve_snapshot}` 与 `owner/projection.rs::Snapshot::capture_replay` 的额度归 history。合并时审查已删除的 `snapshot_overflow` 读取以及 refresh 的字段冲突。对 `owner/operations.rs::notify_archive` 采用新的 `Hub::publish(value, filter)` 签名，`wait_for_settings_slot` 保留 watch 同步并删除同 Gate 的等待者许可。`Publication::measure` 现在只测克隆开销，不是容量测量。`owner/operations.rs::aside` 的 8 并发和 Agent 全局 64/问题字节属于相邻执行范围，其去除与真实产品输入须核实在合流 SHA。
- D Wake 与 C-storage。`owner/live.rs::{run_wake, handoff, wake_commit_receipt}` 与 `boundary/services.rs::{WakeEvents::accept_ask, accept_done}` 保留确认顺序及失效回调。`services/wake/mod.rs::enqueue_signal`、`services/wake` 的消费与 `storage/database/worker.rs` 仍可能拒绝独立 entry 接受的事件。这些额度由对应域移除，交接仍须验证先持久后 ACK、旧 Ask/Done 的撤销和目标收口，归档 cutoff 以及真实 SQLite/OS 失败。Python 同 SID 的 emit 是同步，后续投递任务是异步；Rust entry 交接串行因原生 `last_sequence/latest_done` 入队和 generation 认领要求，真正业务投递由 Wake 承担。合流须保留这个序列与实际调度分工。

所有已交付的 entry 源码可从两个提交独立应用。风险集中在 B1、B3 与 S1 的跨域接线和合流验收，实际负载可在阻塞的未计费连接上占用整段 owner backlog。短生命周期内部队列释放由取消和关闭驱动，处理并发交由 Tokio 默认执行器和 OS。审查结论仍是不通过，处置后未复审。

## 整组唯一退修交付

交付 `242f1dc34898f3a2f5d609484be3399bf6f71379`，父提交 `06c564bb009141dad30050cfe552b6d0cca729e3`。本人原 SID 保持 `〔会话标识〕`，沿用前次独立单审。本轮从干净 `e0735f27a25c2df658ca4fcc1944ecbd6c9af403` 执行指定快进。本次仅改 `session/owner`，`native.rs`、`mod.rs`、`operations.rs` 的少量改动是共享统计切面的类型接缝，未改 storage。历史 SHA `866bd0a3269b8f93c5dd8f84ce02dd8cd648f38f` 是快进基线祖先。整组正确性审查 B1（`C/correctness/review.md:5`） · 整组架构审查 S1（`C/arch/review.md:58`） · history 最新交接（`C/history/handoff.md:67`）

### B1 批次确认与 Wake

- `ObservedLog::append_locked` 仍在持久写成功并由现有确认链返回后发布确认。Steer 的回执与 reservation ID 相联，在恢复或晚到失败时只更新当时匹配的 reservation。`State::commit_confirmed_inputs` 从有序 preparing 列表提取确认为真的 ID，多个确认片段并集去重。`Batch::finish`、`Drop` 只收当前 receipt。仍在批次中的 ID 查重由 pending 与该 receipt 覆盖，结算后仍只保留 Python 的 1024 最近提交。部分写拒绝重排并 fence，已知回滚按既有路径处理，未知写保留恢复与未确认回执。批次 bookkeeping 为按实际输入条数的线性工作，无计数额度。原来的 `Vec::contains` 交叉扫描被替换。
- 独立临时目录内启动生产配置、生产 OpenAI Provider 和监听随机端口的本地 SSE 对端，通过真正 gateway HTTP/WS 发布 `AskUserQuestion`。先持实际 Ask；对每条输入校对 HTTP ACK、`delivered`、`queued` 和原 SID/RID，期间重复最早 RID 必须 400。放答复后，逐项校对 WS `origin_request_ids` 和合并正文，原历史中恰有一条合并用户记录、每个接受事实各一次，顺序与输入一致。第二次真实 Provider 请求必须含该完整正文，随后原回合和新回合结果及 `done` 均成功。验证 1024 条时首项仍在窗口，1025 条时首项才在已结算后可重用，末项仍拒绝。
- `06c564bb` 同一试验 1024 条成功，1025 条已全部 ACK、原文合并完整且已写盘，WS 给 `session history requires recovery`，第二次 Provider 未进入。最终两档均通过。`durable_steer_drop_releases_evicted_rids_only_after_its_receipt` 核已确认后的 Drop 和批次内旧 RID，含取消已在准备的 Wake 仍按真实确认成功。`partial_and_unknown_steer_settlement_fence_unconfirmed_inputs_without_retry` 验部分证明和未知状态不能重投或伪造成功。全包含真实写回滚重投、未知写确认、历史切点、关停与 Wake 原回归。真实基线（`C/entry/logs/b1-revision-baseline.log`） · 真实修复（`C/entry/logs/b1-revision-provider.log`）

### S1 事件与订阅进展

- `Bus::publish_event` 不再在同步 EventSink 中扫描 `assistant_turn` 全部内容块或深复制 `context_stats`。事件通过共享引用纳入现有 State→Hub 切面，工具 ID 的分组和重复消除只在 `Snapshot::draft` 的独立投影执行线程做。保留已提交草稿过滤、已发布工具参数优先和对应终态。大型共享事件的订阅和 Wake 深复制复用 history `projection::settle` 的按任务 OS 线程。没有全局用户态工位，也不再使用 `spawn_blocking` 处理该类复制。小事件成本探测只选是否 offload，耗尽时仍正常发送。
- 同一门控测试在基线用保留原行为的 test-only hook，明确暂停唯一 Tokio 默认阻塞 worker。基线 `context_stats` 分配不同，订阅等待复制线程启动达到 2 秒观察窗。最终测到统计 payload 是同一分配。保持默认阻塞 worker 和实际 1 MiB 订阅复制暂停，先完成同 SID 的物理确认追加及新订阅 replay。释放默认池后仍持住复制，另一真实 Agent 的 Ask、答复和 `done` 已完成。先后验证健康订阅、慢订阅 FIFO 及完整尾条，再第二次暂停复制，`Hub::fail` 即时给原 `HistoryChanged` 错误并结束，随后释放测试线程。显式失败取消用订阅的子 token，正常 `finish` 仍排空。
- B 最小交接延续上一节。`boundary/event.rs::EventSink` 仍同步，`ConnectionRegistry::fence_delivery` 仍在代际选择切点中返回传输 receipt，B 的 `session/http/routes.rs::subscribe`、`platform/ws/{connection,registry,queue}.rs` 同连接跨 SID 顺序、128 MiB 总待发字节和正常 EOF 待合流。`stream.rs::inline_clone` 仍经 B `session/http/budget.rs::event_resident_bytes_bounded` 做小成本探测；若 B 删除模块，只需保留或迁移纯探测接口，探测达到检查点时使用独立线程。Agent/Provider 自身的默认池尚由各责任域管理。正在执行的复制在取消后自然完成，取消与失败通知可及时返回。旧的分支、fork、Append offload 独立性由 history 手持切面专项证明。S1 基线（`C/entry/logs/s1-entry-copy-baseline.log`） · S1 返修（`C/entry/logs/s1-entry-copy.log`）

### 命令及最终原件

```text
P=T/C/entry
CARGO=〔本地路径〕
"$P/isolated/run" "$CARGO" test --locked -p wing-gateway integrated_steer_uses_durable_receipts -- --nocapture
"$P/isolated/run" "$CARGO" test --locked -p wing-gateway subscription_copy_does_not_hold -- --nocapture
"$P/isolated/run" "$CARGO" test --locked -p wing-gateway -- --test-threads=2
"$P/isolated/run" "$CARGO" build --locked --bin wing-gateway
"$P/isolated/run" "$CARGO" fmt --all -- --check
"$P/isolated/run" "$CARGO" clippy --locked -p wing-gateway --all-targets -- -D warnings
"$P/isolated/run" "$CARGO" clippy --locked -p wing-gateway --all-targets -- -D warnings -A dead_code
"$P/isolated/run" /usr/bin/bash "$P/isolated/revision-coverage/run"
git diff --check 06c564bb009141dad30050cfe552b6d0cca729e3 HEAD
python3 scripts/ci/comment_budget.py
```

- B1 原负对照在工作树保持 `06c564bb` 产品代码时，仅增加同一测试后运行，退出 101。S1 在 `isolated/revision-base/` 用 `git archive 06c564bb`，仅加 test-only 复制门闩及相同实际输入，运行 `isolated/run-revision-base … subscription_copy_does_not_hold -- --nocapture`，退出 101。两者都命中目标故障。S1 初次正向装置未为 peer 显式启用 Ask，已纠正夹具装配。各命令仍采用本次 entry 的独立命名空间，测试结束无残留进程。
- 普通和最终插桩各 1008 库测试及 4 入口测试通过，已有 4 个 Agent 重负载用例标记 ignored。生产映射 **57372/62014，92.5146%**。LLVM 仍报告 1 个函数计数不匹配，评分按独立生产 ELF/rlib 与测试的同文件同源行映射。锁定构建、fmt、范围 diff、注释预算通过。严格 Clippy 仅复现基线 B5 的 4 项 dead code，B 区 3 项 `MAX_PROJECTION_SOURCE_BYTES`、`MAX_RESIDENT_EVENT_BYTES`、`event_resident_bytes`，D 区 `TokenCount::storage_bytes`。补跑时仅对 `dead_code` 放行，其他 warning 仍按错误，全目标通过。源码和配置未改 lint。全包（`C/entry/logs/b1-s1-package.log`） · 构建（`C/entry/logs/b1-s1-build.log`） · 严格 Clippy（`C/entry/logs/b1-s1-clippy-strict.log`） · 补跑 Clippy（`C/entry/logs/b1-s1-clippy-b5-excluded.log`） · 最终覆盖率（`C/entry/isolated/revision-coverage/report.json`）

## Phase3 · 集成 B1 退修

交付 `d614cd81f22a50078d127a76540f1d6036296096`，父提交 `e259ae67816dbe5a2f39b8a61be2821a6af67bd5`。修复合法 Ping/Pong 和 owner 输入确认事件的一次组发布。原 steer 回归按字节保留，两批、8/90 秒及全部断言不变。原盘无采样 81.276 秒通过，LLVM 原盘无采样 90.020 秒仍失败。相关 owner 161/161，build、fmt、diff、注释通过。严格 Clippy 留 B 原有九项诊断，单独放行 `dead_code` 全目标通过。

待决为真实写确认的存储实现。每条输入必须保留 Python 的互动时间写入和 Rust 的证明语义。诊断把两个暂存文件的同步并行但保留所有确认屏障，在独立原盘完成两档和第二次 Provider/跟进终态。交 C-storage 验证并发与故障边界和 LLVM 原盘门槛。B 的 `TCP_NODELAY` 对照仅消除少量相邻小帧拖尾，握手收件人、每连接字节预算和跨 SID 正常关闭接线继续按 B 归属。整包与正式覆盖由原 verifier 复验。没有新增审查。[完整证据与命令](phase3/report.md) · 复算（`phase3/final-audit.json`）

## 全局正确性 S6 最终交接

原 C-entry `〔会话标识〕`，提交 `9f1841587b42a8ba45a0fe5462bd7d081ce097df`，父 `44562e4b166291e3ea8d2415332e04e8a989cde8`。普通 send 在预检完成后同步选择 `delivered`，沿用原连接顺位。metadata 保存明确失败时 HTTP 503 透出 errno 5，title 和 interaction 保留，失败输入未进入 inbox、历史或 Provider。保存成功才继续入箱与后继持久确认。真实磁盘门控下，取消、同 RID 竞争和失败后重发均核对，持久接受只发生一次，后续重复返回 400。[正式处置](global-disposition.md) · 四端原始矩阵（`global-s6/matrix.json`）

正式 PY/R0/冻结/修后由同一设施 `2bff50c26d2ef051c59d7e9530be777d23627301` 运行。PY 同步入 WS FIFO 后才进入 `fsync`，客户端在释放 EIO 后收到。修后在本次 Rust `fsync` 进入前已实收。保留普通故障的 500/503 映射差异，以及 Ask 和内部 Wake 的原故障语义；两条定向实证和 Wake 持久记账列于报告。[完整证据](global-s6/report.md)

锁定 build、161 个 owner 测试、原 Btrfs/NVMe 1024/1025 steer 86.98 秒、确认/归档/恢复取消、fmt、diff、注释和严格 Clippy 均通过。原规模门槛 90 秒，本轮余量约 3 秒。整体合流的全包和插桩由原独立验证者完成。产品树和设施树干净，私有进程清零。原规模输出（`global-s6/build/steer.log`） · 进程清点（`global-s6/build/process-audit.log`）
