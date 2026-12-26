> 来源 `T/C/join/decisions.md`，原件第 1–74 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# C-J 资源与正确性决策

Rust 位置相对 `crates/wing-gateway/src/`，PY 相对 `libs/core/wing/`。R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。四份分域决策表记录各独立维度和先后阻断。C-J 逐族核销接缝和返修。日志入口及完整命令见 [交接](handoff.md)。

| ID | Rust 位置与执行链 | 对象、单位和持有期 | R0 满载行为 | PY 执行依据或具体交错 | 处置 | R0 / 交付实证与风险 |
|---|---|---|---|---|---|---|
| C-J01 | `session/owner/mod.rs` `job`、`job_owned`、`Gate::lock`，`bridges.rs` 工具更新，`operations.rs` settings 等待，`stop_sessions` | R0 每 Core 256 普通、64 控制，持有至 future 结算。每 SID 16 个等待至 Gate 或代际切换。关闭每批 16 owner | 容量 503，或后续 owner 等前段关闭 | `session/manager.py:1094–1129,1703–1798`，`session/session.py:360,439–490,1115–1165`。关停在检查 stop 和登记任务之间交错可漏 drain，同 SID settings 与旧 Agent 都从上一代准备会覆盖新代 | 删除工位和批次。保留 job 登记与关闭同步、同 SID Gate、watch 与取消 | Entry 的 `r0-job-rejection.log`、`r0-independent_interrupt_jobs_enter.log`、`r0-gate_serializes_past.log`、`r0-settings_waiters_release.log`、`r0-shutdown_starts_all.log`。最终全包 321 jobs、65 个控制、20 等待、18 关闭均完成 |
| C-J02 | `mod.rs::post_message` → `live.rs::{InputClaim,State::enqueue_prepared,settle_pending}` → `history.rs::ObservedLog::append_locked` | 每 SID 64 条/16 MiB、Core 128 MiB 估算输入，持到确认或丢弃。待入队 RID 跟随当次 claim，近期已提交 1024 个 | 条数／输入字节／共享租约耗尽拒绝 ACK | `agent/inbox.py:64–158,234–276` 无界 deque，既有 1024 最近 ID。普通输入挂起写元数据时，定向答复可并行抢占 RID，故保留 claim；尚未 fsync 不能发布 committed 或确认 Wake | 删除四路计量和拒绝，保留 RID、提交确认、队列与中断串行。未开始写的 Wake 可取消，已交持久写继续结算 | Entry `r0-wire-inbox.log` 第 65 条 503。`logs/r0-pending.log` 六项合计超过 16 MiB 被拒。交付 66 个真 HTTP 输入完整结算，18 MiB 积压保有全部原文、刷新、后继事件和关闭 dropped IDs。真 EIO 没有错误 ACK |
| C-J03 | `session/owner/mod.rs::load_locked` → `History::load` → Agent 水合 → live owner。`agent/history.rs`、`storage/scan.rs` | R0 Core 冷开 4。owner 拓扑每 SID 64 MiB、数据 256 MiB、共享 768 MiB。Agent 水合 64、常驻 256、活动历史 128 MiB/131072 行、物理索引两百万、回放 256 MiB及内存账本 | 503、`HistoryTooLarge` 或降级为二次读取 | `gateway/routes/session.py:145–219`、`session/manager.py` 恢复路径、`context/chain.py:170–222,230–254`、`store/file.py:315–334`。单 SID 未验证 metadata、history、generation 之前不得进入 live | 保留安全冷开与同 SID Gate，删各层容量政策。OS 真实出错沿 port 返回，CPU 与扫描仍在阻塞端 | History 第五冷开 R0 503，交付 TCP 第五项先完成、四项各正常／取消／故障结算并可归档与恢复。Agent `r0-review-large.log` 对照四个样本，交付插桩四项通过，覆盖过去的字节和常驻门 |
| C-J04 | `history/topology.rs::{HistoryCut,confirmed_tail}` → `native.rs::read_confirmed_tail` → `agent/history.rs::Journal::sync_tail` | R0 owner 最近 17 行（含锚），Agent 最多 16 尾行/256 KiB，Fallback 8192 行/16 MiB | 合法已确认的长前缀误报 `Reopen` 或 `HistoryChanged` | `context/chain.py:230–254` 全量确认安装。父链不同、物理 ordinal 缺行、隐藏根、活动 tip 变化时确实必须重开。State 冻结 `(history, cut, tip)`，全程持索引锁会挡同 SID 捕获并把等待传给 Tokio | 删除 ring。阻塞任务逐节点短借用、处理冻结视图，按序复验 terminal 类型、SID、祖先，并保留真正重开。开始扫描后取消不消费/推进，当下再次读取仍完整 | `logs/r0-tail.log` 同 18 行未返回全尾，`logs/rework-history_owner_confirms_long_terminal.log` 中同/异 SID 在长尾工位仍被挡时完成，取消、再次确认、非终态 Reopen 和冷读逐项通过 |
| C-J05 | `owner/live.rs::{State,Bus::refresh,refresh_current}` → `stream.rs::Hub/Publication` → `projection.rs::Snapshot` | R0 4 MiB 草稿、256 timing、准备 2 worker/16 等候、clone 2、投影 2、冷/读/回放快照多重估算 16/64/128/160/192 MiB，持有期至端口准备／订阅消费 | 片段缺失、订阅被淘汰、503 或只因四次直播变化而 409 | `runtime.py:882–932` 的同步三帧顺序，`session/session.py:805–871` 的完整切点。State 锁确定 cut，同一 Hub 发布三帧可防直接正常事件插入中间。历史索引保持确认行/拒绝根版本，重放 UUID 去重 | 合并移除估算、许可、溢出位和 revision 重验。成本探测只选择执行线程，耗尽走 offload。首次消费端取消，另一端可继续同一切点并只观察一次持久事实 | History `r0-refresh-aggregate.log`、`r0-rewind-four-revisions.log`、`r0-branches.log`。交付后继四个 delta、50,001 branch targets、18 MiB 积压和共享物化进行时取消通过。R0 B 公开大响应仍有上限，C 下层可达 |
| C-J06 | `owner/operations.rs::{rewind,fork}` → `operations/rewind.rs::PreparedRewind`、`operations/fork.rs` → `storage/session/fork.rs` | R0 两百万物理行上限、每次 fork 4/全 Core 16 许可，存储 stage 16，另有拓扑、媒体、复制字节阈值 | 拒绝回退/复制/独立 fork | `context/manager.py:1203–1238`、`context/chain.py:230–254`、`session/manager.py:720–807`、`session/fork.py:24–62`。两个 reader 若中间允许 append，将复制混代前缀；发布前需持 child 名称、generation、原生确认票据 | 去掉限制，保留 writer 冻结、正常已开始写确认、同名 scope 和 staged 不可见。两百万测试转正，错误由独立真实 EIO 用例覆盖 | R0 旧两百万测试通过其明确失败断言。交付从相同物理行数追加一条新 root、前后原字节一致、冷开和下一条父 UUID 正确。第五独立 fork R0 503，交付先完成，双 reader 门、源后批、取消、长前缀和 EAGAIN 清理均通过 |
| C-J07 | `owner/stream.rs::{Hub,activate_socket,publish_aside,finish,fail}` → `boundary/event.rs::EventSubscription` → `session/http/routes.rs` → `platform/ws` | R0 每 Hub 256 订阅，每订阅 128 条/16 MiB 常规缓存加单条 96 MiB。PY 每物理连接 128 MiB 精确已分片待发字节，含在写项 | 订阅拒绝/队列满驱逐，R0 连接预算在独立 feed 后计 | `runtime.py:729–733,1231–1261`、`event_bus.py:178–208,232–246`、`gateway/server.py:603–628,644–715,748–777`，目标确定后同步排序和一次计费 | C 删除本地队列限制，保留同订阅单序、实例、失败和关闭排空。跨 SID 同连接的发布顺序、重绑去重、精确预算和 EOF 依赖 B 发布接口，按 [交接](handoff.md) | C 257 个订阅、97 MiB 单事件、慢订阅不阻碍健康订阅、dropped IDs 后 EOF。跨连接预算尚未联合实测，当前 R0 外围存在可达阻断 |
| C-J08 | `owner/operations.rs::aside` → `agent/aside.rs` → `owner/live.rs::AsideEvents` 与 `ConnectionRegistry::fence_delivery` | R0 同 SID 8、Agent 进程 64、问题 16 MiB，以及成功 HTTP 等最多 2 秒的观察者写回执 | 独立请求 503，模型已成功的 HTTP 被慢端 409、503 或 504 覆盖 | `agent/aside.py:122–178,188–245,333–360` 和 `gateway/routes/session.py:892–942`。同 SID RID 只在业务未完成时排他，Writer 按连接结算 | 移除工位、大小和成功路径等待。保留实际模型取消、RID 排他、socket 代际、异步传输观察回执，由生命周期 tracker 排空 | History 第九、Agent 第 65 无等待入场，同 SID 同 RID 拒绝。`logs/aside-slow-old.log` 真 HTTP 409，终帧已有，最终 `logs/aside-slow-delivery.log` 两端真 TCP 健康端、HTTP 200 先于慢端，后续中断无覆盖。观察者 Err 与断连有独立用例 |
| C-J09 | `live.rs::WakeHandoff` → `services::WakeEvents`，`dream.rs` install/retire，`owner/archive.rs` 与 `storage/database/worker.rs` | R0 每 SID handoff 32，Dream 复用 256/64 工位检测在途，SQLite FIFO 64／部分 1 秒排队寿命 | Ask 拒绝或 Done 被堵，SQL 接入拒绝/排队寿命超时 | `wake/service.py:451–501`，`session/manager.py:250–253,1033–1048,1094–1129,1193–1252`。先确定 Ask epoch、持久化 Done，再交接后续处理。Dream 安装错过首个 agent attach 会漏挂。SQLite 同连接 transaction/rollback 必须串行 | C 删 handoff/文件/SQLite 准入，保留确认、epoch、书面回执、Dream 安装时序及真实数据库错误。D Wake/Memory/Audit 装配待联调 | Entry 41 Ask FIFO、关闭拒绝与 Dream confirmed prefix，最终全包通过；真实取消和两类 fsync EIO 取证。D Wake 和 Audit 真实外链仅在全域合流验收 |
| C-J10 | `storage/session/archive_index.rs::archive_rows_at_cut` → `Store::at`，`storage/session/movement.rs::at_move`，`archive_index` 负责持久 RMW | 原清单、摘要各固定尝试四次，按共享 archive revision 校验。返修共享读取的 move 持有至各 SID 准备/确认/撤销/确认回执，切面独占持至行和代际捕获；索引读和修复走单独同步 | 连续合法移动四次可让 GET 409，旧外层摘要会重复耗尽 | `gateway/routes/session.py:1070–1078`、`store/file.py:1413–1450` 的同步目录索引切面。恢复与重归档并行时旧行不得贴新代。修复持旧索引字节写会覆盖新 index | 移除两层次数。取一致档案切面，初次索引读在切面外，发现换 inode 读受保护的当前代。索引持久化按原字节与移动版本比对，修复失败可见；普通 live IO 不持 cut。保留每 SID writer、物理票据和真实移动故障 | R0 路径同报固定耗尽，受审版真实四次移动后 409。返修真 HTTP 返回五条含原时间，后续 restore 正常，摘要同代和取消门测通过。缺索引时 title 重建会增加同 store 归档切面的持有时间，文件 IO 仍在已有 blocking worker |
| C-J11 | `agent/{stream,tools,compact,prompt,history,configuration}.rs` → `storage/{executor,session,scan,spill,database}` | 剩余 Agent/Storage 旧额度详见分域 C-A01–15、C-S01–14；包含工具并发 16、模型调用个数、全局压缩与编辑预算、8/2/64 文件工位、8 每 SID 等待、读描述符 64、spill writer 32 | 旧入口拒绝、串扰、提前降级、跳过或截断 | `agent/tool_executor.py:175–228,274–401`、`context/manager.py:542–568,663–726,972–1015`、`store/file.py:404–484,730–746`、`store/history.py:12,185–226`、`spill.py:44–46,68–140`。保留 SQLite 连接所有权、历史写确认、trace 单行、spill 单文件 64 MiB 和归档压缩策略已有 PY 依据 | 合流保留四路已验证处置。无新增准入。Tokio 1.54.1 默认 512 个 blocking worker 是默认执行器行为，文件专用 worker 真 OS 错误可见。Serde 文件递归约为 CPython 1000，内存路径无该拒绝 | Agent/Storage 原始 R0 独立探针、交付全包和插桩大型样本。17 Ask/工具真实全部确认、断连取消后冷开、67,111,308 字节索引 10 行全部恢复、实际 EIO。极端 OS 资源失败仍返回真实错误 |

四份分域决策原件：[entry](../entry/decisions.md) · [history](../history/decisions.md) · [agent](../agent/decisions.md) · [storage](../storage/decisions.md)。

## 整组双审 B2 更新

以 `06c564bb009141dad30050cfe552b6d0cca729e3` 为本轮负对照，`c7337f127fa7960720e4b84e9babe7d6c127e4a1` 为本轮交付。以下取代旧 C-J10 的共享归档切面持锁方案。旧 B2 固定四次失效拒绝的删除继续有效。

| ID | Rust 位置与执行链 | 对象、单位和持有期 | 基线阻断 | PY 执行依据或必要交错 | 处置 | 验证和风险 |
|---|---|---|---|---|---|---|
| C-J10.1 | `storage/session/archive_index.rs:591–743` 的目录取样、`Store::at`、`ArchiveFiles::open/project` | 只在同 SID lane 捕获该目录身份、代次、可见性凭据及稳定的文件句柄。元数据和标题使用句柄在 lane 外处理 | 归档目录共享排他锁跨 A metadata/标题及各 lane 等待，独立 B 进入不了移动 | PY `store/file.py:1391–1450` 列一次目录并与索引双向对账，快照后新增下一次可见。若 A 已换代，把旧索引行和新句柄配对会误报归档代次 | 删除全局 cut，通过物理身份、每 SID 移动序号和真实回执判断。已捕获旧文件时可以完成旧行，同 inode 换代发生于捕获前则本次略过。保留同 SID 读写和 archive pending 隐藏 | 基线两种公开门控 B 均阻塞。交付两种都放闸前完成 B 及 ACK。标题门中 A 恢复并重归档，旧、新标题和时间各归其代。已命名会话无关坏历史不影响列出，缺标题文件故障仍可诊断。原件（`b2/delivery-public-metadata.log`） · 标题（`b2/delivery-public-title.log`） |
| C-J10.2 | `storage/session/movement.rs:234,378,759,887,912,974,1040`，`storage/session.rs::Store::at` | 只有各 SID 自己的 lane 和真实回执状态，准备、撤销、确认时在同 SID state 把已有修订号记为最后归档变化 | A 尚未取得自己的 lane 时持共享读锁。列表排为写者之后，独立 B 的 move 和 ACK 也等待 | PY `session/manager.py:1193–1245`、`store/file.py:1173,1201` 有同对象目录与日志顺序。读取后恢复再归档可能保持同物理 inode，所以必须比较 owner generation/移动序号，保留 rollback 与 ACK | 删除 `at_move` 全局 guard。保留身份验证、事务、已确认写，以及取消前后的实际持久化边界 | 基线可控 B 过期；交付 B 在 A/list 持续等待时提交、索引核对和 ACK，队列中的 A 取消并无假 receipt，旧代点查失败。原盘 300 对移动、600 次 resolve/open 在原 30 秒内通过。旧（`b2/base-reverse.log`） · 交付（`b2/delivery-storage-final.log`） |
| C-J10.3 | `storage/session/archive_index.rs::repair_archive_index`、`index_guard` 及 `update_archive_index` | 列表读取和解码、修复编码、暂存和文件 fsync 均在共享索引锁之外。修复只在校验已有目录版本和索引文件身份、安装预写文件时与索引写者互斥 | 即使释放 catalog 锁，旧修复仍持索引写锁重读和重写整张表，独立 B 可能移动后仍等索引 ACK | PY `store/file.py:1391–1450` 的同步对账和原子替换。两个同时依据旧版安装会丢条目，故留短发布串行。旧目录快照没有资格覆盖 B 的新索引 | 锁内比较文件身份、版本及原子安装，目录 fsync 在释放锁后走原错误告警。保留正常 move 到共享 index 的原有读改写串行。列表可交付已捕获的结果，过期修复不出新写 | 暂存 fsync 的基线和交付真网关对照确认 B 从挂起变为闸内完成 ACK。四次正常移动换索引 inode 后五条时间完整，67,111,308 字节索引、十条归档冷恢复通过。真实共享索引写者及 OS I/O 耗时仍存在。[基线和交付](handoff.md) · 修复（`b2/delivery-public-repair.log`） · 索引（`b2/delivery-index-race.log`） |

## 整组 S1 最终接线

快进基线 `670a9f9f8b662340f6846a2f0da2338e7fbcc317`，本轮交付 `799ac0264302c6fe1f68ace4c996f8040a8467d5`。R0 与 PY 仍为总对照。两个退出阶段均保持实际 OS 失败语义。

| ID | Rust 位置与执行链 | 对象、单位和持有期 | 基线满载行为 | PY 执行依据或具体交错 | 处置 | 实证和风险 |
|---|---|---|---|---|---|---|
| C-J12 | `session/owner/operations.rs::prepare_update` → `metadata.rs::canonical_workspace` → `projection::settle` | 每次工作区更新的 canonicalize/stat；原使用 Tokio 1.54.1 默认 512 阻塞工位，持到系统调用返回 | 无关 work 占满时，合法工作区更新及路径错误都要等共享池，尚未到文件系统 | PY `session/session.py:737–761,1182` 同步展开、解析、验证、保存。更新路径错误应避免安装未确认设置。这个业务链没有额外固定工位 | 使用 C Owner 现有独立工作线程，保持目录检查、实际 IO 错误、取消与持久化顺序。同步 IO 仍在 Tokio 之外 | `s1-final/base-workspace.log` 在单工位与真实默认 512 工位均观察到延迟。`pool-probes.log` 同闸未开时符号链接解析、有效设置保存、无效文件/缺路径及取消都结算，真实冷开仍读到规范地址。真实 OS 或 FS 延迟仍存在 |
| C-J13 | `storage/mod.rs::Owners::shutdown` → `storage/database.rs::open` → `storage/database/worker.rs::{Joiner,Owners,Worker::close}` | 真正 SQLite 主 writer、usage reader、Memory writer 的 join，以及 Memory 独立只读工位的关闭。原 join 额外占 Tokio 阻塞线程，直到 owner 退出 | 主业已完成，未释放全局 Tokio blocking 工位就无法结算完整 Storage shutdown | PY `gateway/app.py:120–133`、`db/database.py:509–512` 直接关闭独立持有的连接。实际交错为 writer 必须等待 reader 先关闭，SQLite 所有者的真实失败、已开始提交及关闭诊断均必须完成 | 启动连接前预置 OS join 线程，分派且真正 join 三类句柄，reader、writer/WAL 顺序与 Memory 只读工位等待继续执行。共享关停回执保持同一次结果。启动放弃也交付已经创建的句柄，真实 `EAGAIN` 保留 | `s1-final/base-sqlite.log` 分离 workspace 后，单工位和 512 默认工位仍明确堵在真 join。交付全 Storage 在闸内完成，两次关停和四个已关端口均验证。`database.log` 真实 `EAGAIN`、在飞提交、未开始 job 拒绝及 panic join 通过。每套 DB 所有者有一条专用于 join 的线程，无业务工位上限 |

组审回归映射与原始日志见 [终验](handoff.md)。N1 的 64 MiB 正确值维持，B6 待全域所有权接线。独立验证的 88 MiB 历史已到 C 冷开业务，公开 GET/replay 的 503 归 B。D 的 Memory/Audit/Wake 与 B/D 静态门禁继续按文件属地处理。

## 阶段二 · D 正 B10、架 B5/B7 与 C 正 S3、架 B5

| 原项 | 机制与处置 | 实测与待决 |
|---|---|---|
| D 正 B10／架 B5/B7 · Aside | R0 `config/resources.rs` 按规则文件 256 KiB 拒绝，PY `context/resources.py:187` 读完整 UTF-8。`561420da` 的真实配置装配已接受同一个 262,145 字节文件，旧错误断言失效。用独立的配置刷新 runtime 验证完整规则和来源字节数，原冻结前缀及其余失败／取消检查保留。 | 基线原装失败，交付生产配置与 Provider 回环通过。[对照](phase2/verification.md) |
| D 正 B10／架 B5/B7 · Compaction Retry | 旧八帧缓冲假设无法跨新的 SSE event 续拉。保留九条同输入及真正的截断，闸设在收到 Retry 后 `HistoryOwner::refresh` 确认 draft reset 内。`agent/stream.rs` 发通知后确认真实 `RetryDelivery`，`provider/transport.rs` 等 ACK 才记录 Retry、退避和发下一请求。用 Provider 同步 observer 验证真实因果和取消结算，保留其他真实失败、写入故障、冷开、代际及中断覆盖。 | 基线在首文本后自锁。交付成功两次同一请求并持久化替代输出，取消先在闸内结算，放闸后无通知、第二请求或 assistant 行。[线序](phase2/verification.md) |
| C 正 S3／架 B5，D 架 B7 · 孤立项 | R0 `agent/compact/mod.rs:194` 按候选生命周期给 token 字面计量。资源计量已撤，删唯一孤立的 `TokenCount::storage_bytes`。移除旧 Retry 装夹 `PauseRetryFrames`，严格门禁无其他 Agent 孤立声明。 | 真实宽 token codec、双协议同步/SSE usage 和压缩 pending 回读均过。B `session/http/budget.rs` 的精确位置与最小接线见 [严格门禁交接](phase2/verification.md)。 |
| D 正 B10／架 B5/B7 · 整包历史记录 | D 上游未合 C 时的 ReadImage 旧存储拒绝在 `561420da` 同原测试已不出现。 | 同一 16 张测试在基线和交付均通过。全包、五个大型用例和覆盖率留汇合后实测。基线（`phase2/base-read-image.log`） · 交付（`phase2/product-test-read_image_uses_generation_bound_s2_file_store.log`） |

## 阶段三 · C 正 B1／C-S09，Live::save 的 metadata 数据与 proof 同步

| 原项 | 机制及对照 | 裁决、验证及风险 |
|---|---|---|
| C 正 B1（1024/1025 steer） | `Live::save → Storage::file.save_metadata → Capability::run → Store::at → metadata::save/install`。同 SID gate 持至每次实际写确认，再发 ACK。R0 两份不同 inode 的暂存数据/proof 各自 sync，串行占确认时长。PY `session/session.py:1455–1501` 仍对每次输入持久化互动时间，`common/fs.py:60–100` 原文件 fsync + replace。 | 不聚合 ACK，不改总 90 秒。仅在同一 transaction 内重叠两个文件的 fsync，收齐再发布。交付普通原盘 53.436 秒、LLVM 原盘 56.284 秒，两批通过。实盘两份采样均 10,415 次 fsync，2,059 对从 0 重叠到 10.755 秒重叠，之后三个有序目录屏障在两版全部核对。墙时仍与真实盘调度有关。[原件](phase3/verification.md) |
| C-S09（metadata 旧／新证明与读切面） | 旧数据与 proof 临时文件原各自通过 stage 和 sync，proof 发布后一旦发生目录同步或替换不确定仍走旧／新 image 结算。名单与 `ReadCut` 必须以实际 inode、版本、内容、目录及 history 键为据。 | 两份 sync 完成后重验旧 metadata、目录及两份临时身份，竞争 proof 不覆盖，原屏障及未知写错误保留。`Store::at` 持 lane，已接收写遇取消仍结算，排队写可取消。验证阶段后替换、底层 EINVAL／NotADirectory／EEXIST、真实归档恢复、坏 proof 保留和 cold cutback。严格 Clippy 只余 B 原九项，整包／五样本／完整覆盖待汇合。核查到上游、B、D 与 Xdeep 边界。[时序和错误边界](phase3/mechanism.md) · [静态门禁](phase3/verification.md) |

## 阶段五 · C r6 与 B r5 双亲接线

| 原项 | 裁决及证据 |
|---|---|
| C 正 B1、B-join-G03/G04 | 唯一 `wire.rs` 冲突保留 C 泛型帧、同一 8 秒期限、实际同载荷 Pong 及错误分支测试，保留 B `Some((departing.key, None)), false` 和两边业务断言。`Live::save` 后有序发布 `delivered` 与 `queued`。双亲 SHA 原盘 1024/1025 在 52.140 秒完成。 |
| B-join-G04、C 正 B3/S2 | tip 内确认持久工具事实和顺序，锁外等待 B 的按连接实际分帧准入。保持 128 MiB 阈值、取消、FIFO 与实际错误。outbox 两项和真实首次超限回收通过。B 原 33×4 MiB 压力结果限 B 父，最终工具计费留汇合验证。 |
| Xdeep B5、C 架 B6、C-S09，远端宽值 | 保留 C 栈安全参数、深存储、B 的快照资格校验与后继事实。修 C 父一处过时 metadata 测试调用，原断言、六个 metadata 用例和三项深存储用例均通过。生成宽值 Provider 验证通过，宿主直发仍由原 Agent 接线。 |

生产路径、历史 PY/R0 对照、合并父链和失败原件见 [自动接缝](phase5/merge-notes.md) · [真盘与门禁](phase5/verification.md)。

## 全局正 S1 · 存储原生 worker 的退场

| 原项 | 执行链与依据 | 处置、实证和风险 |
|---|---|---|
| 正 S1／架构 N | `Jobs::run/cleanup → Blocking::start/drain`。R0 8/2/64 与 Tokio 池，PY 普通冷开同步主线程，`to_thread` 消费端另域。冻结可无限保留历史峰值 worker，每实际 job 一条物理线程。 | 拿掉普通 idle sender；状态锁保护最后 worker 的接管资格与异常 cleanup FIFO。物理工作、取消、panic、等待者 drop 和关停继续跟踪。PID／网络隔离实测冻结存留六 TID、交付退场六 TID，下一实际内核 errno 11 经 503 可见。盘上原归档和真实恢复通过。线程创建次数随活动工作增长，保留真实 OS 限制。 |

[处置](global-disposition.md) · [源码与交错](global-s1/mechanism.md) · [动态实证](global-s1/verification.md)
