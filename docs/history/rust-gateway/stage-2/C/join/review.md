> 来源 `T/C/join/review.md`，原件第 1–64 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# C/join 独立正确性审查

**结论为退修。C 本域实证阻断两项，B/C 投递接缝和严格 Clippy 另有合流阻断。** 审查 `5865f1d3e6185f3f5da5e178785a2b6e97c416e9..73617387ee0a1c5a5d2c7d65bbd9471bead1a441`。R0 为 `a97bd697550c1f79ef5fb9ee933c834252755772`，PY 为 `3969411147d84ad89946a90a1cc1a3e16a94dc95`，只用 `git show` 和 `git grep` 读取 PY。以下 Rust 路径相对 `crates/wing-gateway/src/`，PY 路径相对 `libs/core/wing/`。

先读任务书、AGENTS、总决策表、四个 C 子步骤的 handoff、review 和 decisions，以及 B/join 的审查和退修交接。对 `34757c8424aea5ddd909e2dcb93772149f770aaf` 分别执行 `git diff 5865f1d3 34757c84` 和 `git diff e0735f27 34757c84`，读取 `git show --remerge-diff 34757c84`、末次修正和实际 R0..交付差异。第二父是 `e0735f27a25c2df658ca4fcc1944ecbd6c9af403`。本轮 20 个文件均在 `session/owner/`，累计 R0 对照 73 个文件均在 `session/owner/`、`agent/`、`storage/`。对 B 的 `platform`、`boundary`、`session/http/`、`session/api.rs` 和 D 的 `config`、`provider`、`tools`、`services` 逐路径验证与 R0 无差异。B 源码对照另看送审 `51290979` 和退修后 `eabee254`。

## 阻断

### [B] 1 · C · 观察者的未写完回执仍能把已完成 Aside 改成 HTTP 409

- 路径为 `agent/aside.rs:300–353` → `session/owner/live.rs:1169–1197` → `session/owner/stream.rs:269–332` → `session/owner/operations.rs:2482–2517`。entry 已把注册和实际写回执错误转换为告警，但 `Core::aside` 仍等待 C 建立的 2 秒 WS 回执，且对 `operation.cancel` 使用优先分支。同期 `session/owner/mod.rs:1193–1226` 把已生成、只等写回执的 Aside 纳入 interrupt。
- 独立真网关复现。同 SID 先确认一条 6 MiB 用户消息。第一条 WS 只收 `done`、`aside_done`，第二条用原生 TCP 小接收缓冲完成 101 后停读，并取得该 SID replay HTTP 200。健康端于请求发出后 0.243 秒收到准确 RID 和完整 `aside_done`，此刻 Aside HTTP 仍 pending。立即调用正常 HTTP interrupt，获 200，原 Aside 返回 `409 {"error":"error","detail":"aside interrupted"}`。网关随后正常退出。这两个 socket 均使用当前交付的 R0 外围。B 退修候选的原始慢端 2.003 秒 504 属旧 owner 行为，本次 409 是当前 C 可达分支。
- PY `agent/aside.py:333–360` 在已取得生成结果后发 terminal 并同步返回结果，`gateway/routes/session.py:892–942` 以 HTTP 为权威副本，`gateway/server.py:644–715` 另行处理写端。建议在生成结果确认之后按业务完成结算 Aside 和 RID，由连接 writer 兑现 terminal、顺序、实例和真错。移除 C 在成功 HTTP 路径上的独立 2 秒 socket 屏障。保留生成尚未完成时的真实 interrupt。复验用同一慢端和健康端，在放开慢端前检查完整 HTTP 200，再验证断开和 WS 写故障。

### [B] 2 · C · 四次正常归档提交仍令归档列表耗尽固定尝试次数

- `session/http/routes.rs:486–493` → `session/owner/operations.rs:527–532` → `storage/session/archive_index.rs:506–659`。后者以全归档 revision 复核，固定四次。`storage/session.rs:77–88` 及 `storage/session/movement.rs:759,835,887` 的 move 推进 revision。`archive_index.rs:676–713` 的 archived summaries 另有一层四次。C/storage 已把普通 live/fork 发布迁到 `history_visibility`，旧审查的无关 live 创建反例已排除，合法 archive/restore 仍能稳定触发同一拒绝。
- 独立真网关复现。建五个有标题的合成 SID，先归档 `baseline`。用 C/storage 原 `index-gate.c` 编出私有 preload，只在真进程成功读取 `.archive/index.json` 后挂起。每次挂起期间通过 HTTP 归档一个不同的 `move-N`，核对 `archived=true, changed=true`，再放开列表读取。四次后原 GET 返回 `409 archive changed during listing`。同一路径无竞争时返回完整五行。此用例用到正常归档推进，未人为注入归档故障，未独立复现另一个 summaries 消费者的四次边界。
- PY `gateway/routes/session.py:1070–1078` 在同一轮同步调用列表，`store/file.py:1413–1450` 从索引和目录对账后返回。保留按同 SID 的真实代际验证、归档写与共享索引 read-modify-write 的原子性。让列表从一个可提交的归档切面完成读出，并把修复落盘与读取旧版切面的成功解耦，去掉按失效次数拒绝正常列表的行为。用上述四步交错验证能返回其中一个真实一致切面，保留真正目录被替换、取消、移动故障的回归。

### [B] 3 · B/C · 连接级顺序、唯一投递和 128 MiB 计费仍卡在拉取接口

- C 在 `session/owner/mod.rs:1294–1339` 同状态锁登记各 SID 独立 feed 并取 cut。`session/owner/stream.rs:151–186,208–224` 已把内部排队改为无界，并从筛选命中时确定接收者。`boundary/event.rs:38–41,52–88` 的 `EventSubscription` 只交逐 SID `ResultStream<Event>`，`ConnectionRegistry` 没有接收该出版点的 session 投递接口。R0 `platform/ws/registry.rs:326–345` 的直接 sink 拒绝 `Audience::Session`。其 `connection.rs:781–827` 独立 poll 各 feed，`registry.rs:694–702` 和 `queue.rs:351–406` 到取出、估算并入 Outbox 才计费，且仍叠加 R0 全局、分 lane 和条数容量。
- B 退修后 `eabee254` 的 `platform/ws/connection.rs:803–828` 仍从各 feed 拉取，`registry.rs:732–739` 在 `forward` 内先编码，再在实例状态锁下入队，`queue.rs:155–189` 从唯一 Outbox 入队按真实帧字节计到 writer 结算。故可将 A 的 refresh 停在 `session/owner/mod.rs:1363–1383` 的待物化阶段。其后同一个物理 socket 的 B 小事件已有独立 feed 可先行，已发布但滞留的 A 事件仍未计字节。若后续逐条取出且 writer 每项及时结算，超过 128 MiB 的已发布积压可完全错过回收。此交错由源码确认，当前未用 C+B 合体网关压过该边界。
- 另查了 B/join B01。`replay:false` 的新旧成员可在初始编码期间同时收同一普通事件，`SocketFilter.active` 只决定 Aside receipt，普通事件在 `live.rs:978–985` 只查 kinds，`mod.rs:1388–1403` 只过滤已在快照表示的持久 UUID。B 实际门控原件见一条 Provider text 在前缀前后各一次。旧 kinds 只收 done 时同一轮 text 仅由新订阅收到。核对 C 交付源码，两分支仍可达。
- PY `event_bus.py:178–208,232–246` 同 client/SID 只挂一条路由，`runtime.py:729–733,1231–1261` 在无挂起区换路由和发首批，`gateway/server.py:603–628,644–715` 在发布回调分片并向每连接顺序入队，128 MiB 计入在写项。合流接口应在接收者已知的出版边界按实例定序，使初始、refresh、普通和终态共用一次真实字节计费。重绑只消除旧代已进入同一实例 FIFO 的出版，保留旧 filter 未接收的出版。保留初始 ACK、真实 OS 失败和 PY 原 8 MiB 分片软点、16 MiB 单帧硬点及 128 MiB 满载行为。验收需有同连接两 SID、一个独立健康连接、受控物化和写端、恰满及越一字节、重绑同 kinds 和不同 kinds，复用 B 的 `probe/overlap.py --expect-once`。B 重绑原件（`B/join/logs/rework-owner-overlap-final.log`）

### [B] 4 · B/D 合流门禁 · 严格 Clippy 仍失败

- `provider/token_count.rs:92` 的 `storage_bytes` 是 Agent 原估算账本孤儿。`session/http/budget.rs:11–12,109` 的 `MAX_PROJECTION_SOURCE_BYTES`、`MAX_RESIDENT_EVENT_BYTES`、`event_resident_bytes` 已失去生产调用点。链接检查阶段无需并发即可触发。PY `context/manager.py:972–1015` 与 `session/session.py:826–857` 无对应的估算准入。由 B/D 合流删除孤儿，保留仍由 `owner/stream.rs:25–31` 和 `owner/live.rs:1138–1145` 使用的有限成本探测语义。后者探测耗尽即选阻塞线程，无拒绝或截断。若 B 收掉 budget 模块，须把该探测接到新的归属位置。
- 审阅精确交付的严查日志，`-D warnings` 退出 101，以上四个错误。单次放行 `dead_code` 的诊断退出 0。审查未重编 Clippy。严格原件（`C/join/logs/clippy-strict.log`） 诊断原件（`C/join/logs/clippy-diagnostic.log`）

## 建议

### [S] 1 · B/C · 正常结束须到达 writer，保留和真实 feed 故障的区别

- C `session/owner/live.rs:2300–2360` 发布待丢弃 IDs、收 worker 后 `Hub::finish`，`stream.rs:169–193,227–253` 的正常 EOF 可以先排空，`fail(HistoryChanged, detail)` 则返回明确 Err，取消调用有独立 token。当前 R0 `session/http/routes.rs:231–237` 先把正常 `None` 重写成 `Unavailable`。即使直接传流，R0 `platform/ws/connection.rs:821–827` 与 B 退修 SHA `:824–829` 都把 `None` 和 Err 送进 `fail_subscription`。B 的 HTTP 适配器保留正常 `None`，卡点移到 WS feed。若 writer 停在上一帧，session scope 正常收完、feed 先把 terminal 入 Outbox 再见 EOF，活动 binding 会触发整条连接 1011，writer 的正常 shutdown drain 来不及结算。普通进程关停有独立 transport stop，显式逐出/归档通常被订阅牵住。`config/reload/mod.rs:1074–1086` 的旧 runtime drain 是需验的连接仍存活交错。
- PY `session/manager.py:1238–1245` 先检查订阅钉住，`gateway/server.py:690–715,748–777` 的连接 writer 与实际断连各自结算。建议合流时让正常 EOF 仅终结精确绑定，已进入连接的 terminal 由 writer 结算，保持其他 SID 和真实 Err 的可见路径。用真实 writer 门两侧核对终帧、dropped IDs、其他绑定和关闭原因。本审独立跑了内部 close drain，尚未实测此连接 EOF 交错。

### [S] 2 · C · 确认长尾的索引临界区随尾长扩展

- `session/owner/native.rs:624–647` 先冻结 `(history, cut, tip)`，长尾转 blocking。`history/topology.rs:295–327` 在同一个 `std::sync::Mutex` 中遍历整个后缀并增长 Arc 向量。若 A 正在扫描该冻结长尾，B 的 read 或 subscribe 在 `operations.rs:382–395` 或 `owner/mod.rs:1306–1325` 上先持 `State` 再经 `Snapshot::capture_fields` 取 `history.cut()`，B 会在 Tokio worker 上同步等待 A。后续同 SID 发布还会等待 B 的 `State`。取消 A 只能从扫描检查点收口，B 没有可取消的同步等待。这是新增的随输入增长的持锁区，18 条通过的用例没有验证这一交错。
- PY `chain.py:230–254` 同一所有者无挂起地安装事实，`session/session.py:826–857` 从同一切面读。Rust 必须固定已确认行序、tip、可见版本，真正换支、空洞、对不上物理 anchor 仍须 `Reopen`。既有 `HistoryCut` 可用于短锁取得不可变节点和父标识，在阻塞任务上完成遍历，避免携带索引锁执行整段线性工作。用门控冻结长尾遍历，确认同 SID 捕获和异 SID 业务可入场，取消扫描后无需重开正常会话。此条为静态持锁推演，未测延迟。

### [S] 3 · C · 补齐共享物化期间的取消交错

- `session/owner/mod.rs:1363–1383` 的共享 `OnceCell::get_or_try_init` 使用首个消费端的 token，`projection.rs:630–647` 取消可退出等待，尚未完成的共享初始化可由仍活着的订阅者接手。`tests/repair.rs:1519–1584` 已验证两个订阅者各自去重，以及弃掉一方后另一方读新 refresh，但弃掉时该方还未开始初始化下一次 refresh。`native/tests.rs:57–62` 则验证长尾调用前已取消。两条均无进行中的取消断言。
- PY `session/session.py:826–871` 先在同一同步切点构造完整 refresh，然后 `gateway/server.py:624–628,748–777` 逐连接入队及取消单端。建议门控首个消费者刚进入物化时取消它，检查第二个消费者从同一确认切点得到完整帧、事实去重、紧随的 live 顺序。保留每端独立取消，保持真实准备错误可见。本审复跑了现有两个共享 refresh 用例。

## 已核验

- **[N] 1 · 双亲冲突、current 的三帧与确认可见性。** remerge 的六个冲突文件保留 entry 的 inbox、Wake、关闭、订阅代际及回归，也保留 history 父的冻结 cut 和延迟投影。`owner/live.rs:1011–1039` 在 `State` 切点冻结一次快照，`stream.rs:208–224` 的成员锁一次登记 `context_stats → sync_session → branch_targets`，挡住其他 producer 插入三帧之间。`projection.rs:245–283,569–591` 使用同一 cut，`topology.rs:419–438` 保存确认行号和拒绝根版本。PY `runtime.py:898–932` 同步发同顺序，`session/session.py:826–857` 快照与流状态共切点。独立复跑四条后继 delta、共享历史事实去重、18 MiB pending refresh 和原订阅者冷快照，均一次有序抵达组件边界。18 MiB 本项是 pending，R0 `r0-pending.log` 先命中 inbox；三份 50 MiB 的旧 aggregate 拒绝由 history 的独立样本承担。保留三帧组发布和按 SID 状态同步，线上的限制见 B3/S1。
- **[N] 2 · owner terminal 尾、两百万行和 fork。** 删除 17 行 ring 后，`topology.rs:277–333` 验证物理 ordinal、终态白名单、连续父 UUID、可见 anchor，再按正序返回，`agent/history.rs:199–255` 复验事实与 SID 后推进 Journal。PY `chain.py:170–222,230–254` 完整加载并确认后安装，`context/manager.py:1203–1238` 的实际 rewind 查父并落 detached root。独立 18 条 confirmed terminal 及 cold replay 通过，非终态后继仍 `Reopen`，R0 移植同正向用例红。真实 JSONL 用 2,000,000 物理行，旧前缀逐字节不动，只追加一条带新 usage root 的回退行。release/resume 后活跃历史仅保留该根，后继真实回合的首行 parent 指向新根，且整个前缀再次逐字节对齐。两百万是文件物理行数，rewind 前活跃链由 `base` 和 `target` 两个节点构成。R0 日志运行的是旧负断言，显示它预期拒绝并通过。`operations.rs:1890–1928` 的同 SID writer 锁固定两次快照 reader，之后可让源 append 前进，child stage 保持原前缀。PY `session/manager.py:720–760`、`session/fork.py:24–62` 同步完成前缀取样和重映射。独立复跑包含 `native_session_lifecycle_uses_storage_presence_summary_and_fork_stage` 内的双 reader 门、纯等待取消及源的后继写。按这一机制保留 writer、generation 和发布票据。
- **[N] 3 · 长积压、Ack/Wake/Dream、归档和 EIO。** `owner/mod.rs:287–320,1138–1184,1633–1655` 与 `live.rs:290–336,1224–1253,1645–1694,1732–1769,1787–1842` 保留登记与关停、RID claim、公开 Ack/入队、Ask epoch 与真实关闭结算、已确认后 Done 及 receipt。`owner/dream.rs:69–86,109–164` 用同一 admission 保护 attach 前的安装与退役。PY `session/manager.py:250–253,437–440,1094–1129,1716–1793`、`agent/inbox.py:64–93,142–158,251–275` 和 `wake/service.py:451–501` 对应构造／无挂起区、同会话输入顺序和异步后续信号。独立复跑真实 66 条普通 HTTP 积压、请求/control 旧门槛、关停 18 owner 同到屏障、41 Ask FIFO、Done receipt、取消 queued Wake、Dream confirmed prefix 和断开观察者，其中已完成后再中断的反例单列 B1。
- **[N] 4 · 归档无迟写及真实故障。** `owner/history.rs:441–614,639–650` 在同 SID writer 内先确认 durable append，再移动 tip、清草稿、结算准备输入，`owner/live.rs:2323–2371` 与 `owner/operations.rs:1506–1548,1554–1630` 持生命周期和归档栅栏，`storage/session/movement.rs:759–901` 底层检查 generation。PY `chain.py:230–254`、`store/file.py:432–475` 和 `session/manager.py:1193–1252` 证明落盘成功后可见、EIO 回卷与逐出移动的无挂起段。PY `agent/react_loop.py:233–271,337–357` 明确区分 steer 明确回滚重入队与写结果不确定。独立 `integrated_owner_uses_tracked_storage_and_native_feedback` 实跑原生 fsync 注入子进程，真实 `same_session_writes_drain_in_order_before_archive` 和 OS 拒绝新 fork 工位后的清理通过。交付 `wire-input-eio`、`wire-terminal-eio` 分别记录 EIO 可见、失败输入没有成功提交／失败 done 无磁盘行、同 SID 后继成功。十个真实协议归档的 67,111,308 B 索引保留归档时间，边界 B2 另行处理。故障原件（`C/join/logs/wire-terminal-eio.log`） 归档原件（`C/join/logs/wire-archive.log`）
- **[N] 5 · 资源归属与剩余外围。** C 冲突中已撤去入口、待收件、历史和投影工位／字节账、owner 订阅条数、Wake handoff 32 及关停 16 一批。`History::load` 每 8 行的循环、fork 写批次、成本探测及 Tokio 默认 blocking 执行器是继续处理整份输入的执行路径。保留同 SID 稳定切面、PY 近期 RID 1024、`store/history.py:12,185–226` 对应的 trace 32 MiB 单行策略、`spill.py:44–46,68–102` 的单 spill 64 MiB、`store/file.py:83–86,1216–1259` 的归档压缩边界。`storage/json.rs:5–31` 仍以 1000 近似 CPython 文件 JSON 递归行为，内存路径已绕过，精确临界点未独立对照。R0 B `session/http/budget.rs:8–12,53–62` 的 64 MiB replay/逻辑事件、HTTP 编码及全局队列仍能隔断公开大投影。R0 D `services/wake/mod.rs:311–352,937–1005` 仍在 C handoff 后按工位和字节受理，`services/mod.rs:83,221` 仍把 Memory 路径配到单 writer，C 的 `storage/mod.rs:42–43` 已提供独立只读端口。Audit 注入、Provider 与配置限制也仍是 R0。PY `wake/service.py:451–501`、`memory/sqlite.py:553–590,667–737`、`audit/writer.py:66–81,122–133` 分别支持信号调度、独立 WAL 读和独立 Audit writer。合流需走真实 Wake → 目标确认／取消、实际持写锁的 Memory HTTP 读和大 replay 后继；C 层阳性和整个服务输入的满载语义分别验收。

## 独立验证与原件

- 独立通过 `git diff --check 5865f1d3..73617387`、R0 范围同检查、`cargo fmt --all -- --check`、注释预算和干净工作树检查。未改产品或 Git 历史。没有调用跨会话编排工具。
- 从 `logs/full.log` 指向的已构建交付 libtest 拷贝到本审临时目录。两批独立 `--test-threads=2` 合计 20 项通过，含两个 fixture 自执行子进程。另复制交付生产 ELF，独立实跑 B1、B2 两个期望红的真网关交错，均获取具体 HTTP 状态，随后退出 −15。隔离用 `env -i`、临时 HOME/WING_HOME/TMPDIR、私有 user/PID/mount/net 与 proc、回环随机端口、去除 DAC 等 capabilities、合成数据，环境设置 Cargo jobs 2。最早两次 bwrap 因只读挂载点与回环权限退出，均在应用启动前；改用 unshare 完成。所有临时副本已清理。复跑使用交付编译工件，未做第二次构建。生产 ELF 实测 SHA256 `dbc9b766e1adb46565ddce2c70617b27422a6c53e8ee426037b7f8f0ce70b574` 与交付记录一致。
- 执行者 `logs/full.log` 记 999 lib 通过、4 大样本忽略、4 bin 通过及 doc 通过，插桩另外运行 4 大样本皆通过。独立从原始 `production-zero.lcov` 与 `unit.lcov` 复算，生产行覆盖 57,274/61,862（92.5835%），owner 9,156/9,997（91.5875%），agent 5,473/5,907（92.6528%），storage 6,914/7,587（91.1296%）。复算沿实际生产行映射，未新采 profile。早期 terminal 日志为红、一次筛选零项，采用 `tail-final.log` 和独立实际执行的一项作为最终阳性。两百万行旧 R0 负断言与新版正断言分别记录。全包原件（`C/join/logs/full.log`） 覆盖报告（`C/join/coverage/report.json`） 最终长尾（`C/join/logs/tail-final.log`）

待决为 C 修复成功 Aside 的传输依赖与归档固定尝试数，以及 B/C 按发布边界接好连接级投递、唯一计费和 EOF。严格 Clippy、B/D 正常路径和完整生产联调仍待合流证实。报告绑定交付 SHA `73617387ee0a1c5a5d2c7d65bbd9471bead1a441`。
