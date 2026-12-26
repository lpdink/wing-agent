> 来源 `T/C/storage/review.md`，原件第 1–96 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# C storage 独立正确性审查

审查 HEAD 为 `6582e4cdccc6cc307a86070ea9e7cdafcddcfeb3`，唯一变更提交为 `fix(storage): align storage capacity with the Python gateway`。实际比较范围为 `a97bd697550c1f79ef5fb9ee933c834252755772..6582e4cdccc6cc307a86070ea9e7cdafcddcfeb3`，涉及 `crates/wing-gateway/src/storage/` 下 25 个文件。Python 基线为 `3969411147d84ad89946a90a1cc1a3e16a94dc95`，以下 PY 路径和行号均来自该 SHA 的 `git show` 或 `git grep`。

## 阻塞项

### [B] 创建无关 live 会话可使归档列表返回 HTTP 409

- 位置与成因。`crates/wing-gateway/src/storage/session/archive_index.rs:501–539,611–654` 用全局 `moves.revision` 判定读取与修复结果，固定尝试四次。`crates/wing-gateway/src/storage/session/publication.rs:148–176,226–243` 每次首次 live 元数据或 fork 发布都推进同一个 revision，`crates/wing-gateway/src/storage/session.rs:77–88` 又将任意在途 rename 纳入同一判断。正常入口是 `crates/wing-gateway/src/session/http/routes.rs:486` → `crates/wing-gateway/src/session/owner/operations.rs:571–579`。归档点查也在 `archive_index.rs:891–915` 用同一全局检查，可被单次无关 live 发布作废。R0 已有全局失效和四次拒绝，R1 将耗尽错误从 `Overloaded` 改成了 `Conflict`。
- 独立复现。隔离真网关预置一个归档行 `fixed`，验证首次 GET 成功。仅在测试进程对实际 `index.json` 成功 `read` 加 FIFO 栅栏。每次 GET 读取后暂停，完成一个新 SID 的 `POST /api/session/create`，断言返回 200 且各自 live `metadata.json` 已写入，再放行。四次后 GET 返回 `409 {"error":"error","detail":"archive changed during listing"}`。解除栅栏后，同一路径返回初始单行，索引字节完全相同。复现只推进 live 发布，归档目录、索引和归档会话始终稳定。
- PY 对照与修复。`libs/core/wing/gateway/routes/session.py:1070` 同步取归档清单，`libs/core/wing/store/file.py:1413–1450` 读取索引并以归档目录对账。应以相关归档区及对应 SID 的实际变化验证读切面，隔离 live 发布与归档版本。共享 `index.json` 的读改写和修复落盘仍须共同串行，过期读切面也仍须复核。以该四步交错验证归档 GET，并验证真正同 SID 的 restore/rearchive 无混合代际。

### [B] 文件工位创建失败使已取消的 fork 在本进程永久占名

- 位置与成因。`crates/wing-gateway/src/storage/executor.rs:39–81,148–153` 在空闲工位为空时尝试创建线程。真实 `EAGAIN` 会使清理闭包随失败提交一起释放。`crates/wing-gateway/src/storage/session/fork.rs:69–94,109–145,157–184` 的取消与丢弃 actor 仅尝试一次清理，拿掉 `state.stage` 和磁盘预留都发生在闭包内。actor 随后结束，`fork.rs:188–218` 继续拒绝同名申请。R1 将这条清理由 Tokio 工位改为自身工位，正常取消测试未经过该失败路径。
- 独立复现。通过本提交真实存储库的 `Storage::begin_fork(File, "reserved")` 创建未发布的 stage，用定向 `fsync` FIFO 栅栏占住唯一已注册文件工位。仅将该测试进程软 `RLIMIT_NPROC` 降至 0，调用 `ForkStage::discard` 得到携带真实 `EAGAIN` 的错误。恢复软限制并放行 fsync 后，其余历史写正常提交，同名 `begin_fork` 仍返回 `Conflict`，`.fork-staging/names/reserved` 仍在。`storage.shutdown` 返回成功，预留仍在。隔离冷重开才清理预留并允许同名 fork。
- 修复与验收。将已登记的 stage 清理义务保留在可追踪所有者中。工位创建失败时保持闭包及其所有权，可交给已有工位收尾。停机应等已接手的清理完成，持久化清理确实失败时应让调用方及关闭路径保留可厘清的错误。测试要同时证明同名可回收、异名 I/O 仍可前进、未发布内容不可见。每 SID 顺序和 generation 核对必须保留，防止旧 stage 的清理误删新 stage。

### [B] 跨域联调仍有 Memory 的外层 32 请求拒绝和读写共用单连接

- 位置与归属。D `crates/wing-gateway/src/services/memory/routes.rs:36–38,358–367,401–407` 是正常 HTTP 入口，`services/memory/mod.rs:41–43,285–297,321–359,393–425,451–462` 的 32 个 permit 覆盖业务从初始化到 SQL 返回，即使请求只读也占一个。C `crates/wing-gateway/src/storage/database/worker.rs:168–179,365–408` 让这些读写共用单一懒开的 `Kind::Memory` 连接和 FIFO。此提交移除了底层 64 项队列，正常入口的拒绝与 WAL 读排在写后仍可触发。
- 独立复现。隔离真网关先创建一条 Memory，外部连接仅对该合成库持 `BEGIN IMMEDIATE`。发第二次创建，观察本 PID 命名为 `memory.db` 的线程进入 `hrtimer_nanosleep`。保持写锁时，同库独立只读连接读到已提交的原记忆，网关的 detail GET 尚未完成。再并发发 34 个 detail GET，其中最早返回的响应是 `503 "Memory storage is overloaded. Retry shortly."`。解锁后在途创建 201，首个查询 200，34 个查询中另有 30 个 200 与 4 个 503。detail GET 无请求体，结果独立于路由 body permit。
- PY 对照与修复。`libs/core/wing/gateway/routes/memory.py:89,133` 与 `libs/core/wing/memory/sqlite.py:553–590,667–702,709–737` 表明，单写者拥有自己的连接和事务，正常只读请求各开只读连接、各自 `BEGIN` 并可在 WAL 中读取。写者唯一、初始化先完成及 5 秒真实 SQLite 等锁需要保留。D 移除外层 permit，C/D 合作给 Memory 读路径单独的连接所有权并保留只读快照、取消、关闭及 SQLite 错误映射。以写锁保持时正常 GET 返回、超过 32 次请求全部结算，以及已启动写的提交语义验证。`services/memory/routes.rs:137,227–268` 还有独立的 8 请求体 permit，交 D 审核。现有 10 秒和 30 秒服务超时见 `services/memory/mod.rs:41–43,370–388`，此处未修改业务超时。

## 其他发现及跨层归属

### [S] 内存历史仍拒绝深层记录

- 位置与证据。`crates/wing-gateway/src/storage/session.rs:995–1022`、`session/append.rs:212–250`、`session/version.rs:165–188` 在分辨文件和内存后端前调用 `storage/json.rs:5–31` 的 1000 层闸门。独立用真实 `Storage.memory.open_log().append` 交一条含 1000 层数组的合法 `Document`，返回 `HistoryTooLarge`。`libs/core/wing/store/memory.py:25–36` 的实际写路径直接 `extend`，游标逐条返回，对这一对象没有 JSON 编码深度策略。文件入口另有 Python 实际 JSON 编解码行为，通用 JSONL 和 trace 的单行语义也有区别。
- 修复与验证。内存写及其读、恢复、fork 走可处理深层结构的实现，文件路径按 PY 的实际可编码边界与失败发生点核对，保留输入格式及完整性检查。补充内存普通及 tracked append、整批读回与 fork 用例。公开请求能否构造此深度由各自协议入口另行验证。

### [S] 正常 HTTP 入口还有 C owner 与 B HTTP 层的更早拒绝

- 位置与证据。`crates/wing-gateway/src/session/owner/mod.rs:215` 与 `owner/operations.rs:1961–1998` 正常 fork 路径全局 16 个 permits、每次 4 个，第五个独立源可在进入 storage 前被拒绝。`owner/operations/fork.rs:12–13,149` 另有源记录数及拓扑字节闸。`owner/history.rs:491` 通过 `owner/history/topology.rs:19–21,180–200` 的上限和共享账本后才进 storage 追加。`owner/operations.rs:571–579`、`session/http/budget.rs:8`、`session/http/wire.rs:310–351` 分别在归档投影和 HTTP 编码持有快照额度或工位。64 MiB 索引协议用例加的是 JSON 尾部空白，发送十条短归档行，无法证明 16 MiB 的实际响应可回传。
- PY 对照与交接。`libs/core/wing/gateway/routes/session.py:174–189` 与 `libs/core/wing/session/manager.py:726–807` 的正常 fork 同步抽取源前缀、整批追加并发布，未见同类额度。同 SID 的 writer/generation 与 UUID 映射仍保护被截取的事实。由 C owner 审查 fork、history、投影的实际限额并保留必要同步，B 审查 `session/http` 编码入口。应分别以至少五个异源 fork 同时进入业务、公开可构造的长历史和真实大响应体验证。此条为静态交接，storage 大批测试均通过，公开入口的上述限额没有独立压过。

### [S] spill 已落盘后取消等待可遗留无人接收的 `.txt`

- 位置与复现。`crates/wing-gateway/src/storage/spill.rs:266–278,375–383,425–429` 以 `ack.send` 成功判断结果已交付。独立用 R1 公开存储库写一个 spill，只 poll 一次 `finish` 到 Pending，等待 `.txt` 出现并通过 `storage.shutdown` 等 actor 退出。期间保留 receiver 且不再次 poll。随后取消该 future，文件仍在，内容完整，但调用者从未拿到路径。该交错在 R0 的发送逻辑也存在，本提交的 active/cancel 验证未覆盖它。
- 依据与修复。`libs/core/wing/spill.py:104–140,157–160` 的 close 与交付路径连续同步执行，取消路径调用 discard。建议由尚未交付的结果持有清理义务，收到回执时才把所有权交给调用方。回归同时覆盖发布前取消、已写但未接收、调用者已接收结果三段。`spill.rs:270–296` 仍有最多 8 次随机替名。已确认 `AlreadyExists` 不得覆盖他人文件，尚无证据支持恰好 8 次后提前失败。应按 `libs/core/wing/spill.py:68–85` 实际 `NamedTemporaryFile` 的唯一命名失败语义核对，保留真正文件系统错误。已有一处目标碰撞测试独立通过。

### [S] Audit 独立连接的基线仍须在 C/D 联调核对

- `crates/wing-gateway/src/platform/gateway.rs:262–266,288–311` 把同一个 `storage.db` 注入 Ops、缓存及 Wake，`crates/wing-gateway/src/services/ops/mod.rs:59–65` 将该连接的任务端口交给 Audit，`services/ops/audit.rs:676–682` 在此连接执行业务批。Audit 已进入同一 FIFO 的任务时，后来的 Wake 读或写必须等它退出该任务。`libs/core/wing/audit/writer.py:122–133` 的默认 Audit 线程另开同库连接，SQLite 本身仍串行争抢写锁，默认连接上的 WAL 查询可继续。Audit 自身队列包含在途计数与满载丢弃有 PY 路径，见 `libs/core/wing/audit/writer.py:15–18,66–81`。其适用范围是 Audit，未覆盖 Wake、目录或底层数据库统一队列。
- 归属与验证。C/D 应复核默认 Audit 与主业务连接的隔离，保留各个连接的事务原子性与真正 SQLite 单库写锁。`storage/database/contention.rs:119–162` 独立通过，证明 usage 读不被真实外部写锁下的主写堵住。它没有断言 Audit 在等锁时同一网关的 Wake 查询进度。建议在联调中用在途 Audit 等锁检查 Wake 读，同时对照 PY 的 Audit 满载行为。本项为实际装配路径核对，未独立复现 Audit 侧时序。

### [S] 归档目录替换和 churn 的既有文件系统负例仍须收口

- `crates/wing-gateway/src/storage/session/archive_index.rs:104–147` 用 inode 检查索引是否换过，再以目录出生时间、ctime 和 `scan_started.max(indexed)` 判定是否能套用旧索引行。`crates/wing-gateway/src/storage/session/publication.rs:363–371,391–427` 逐项读取目录身份，却没有把旧索引行与原目录身份绑定。文件系统时间相等或无 birth time 时，启动扫描前已存在的空替代目录在扫描后换名，时间比较可能允许旧行套到新 inode。现有 `storage/tests/group.rs:147–184` 正是这个交错。交付的 `r0-catalog-tmpfs.log` 确实失败，`r1-catalog-nvme.log` 通过，`coverage/catalog.log` 单独通过。独立 R1 在原盘及隔离 tmpfs 各通过一次。归档替换的 R0 上游负例没有独立重跑，R1 仍保留该判定代码，偶发通过不足以排除相等时间反例。建议把目录身份一并绑定到读切面，以固定相同时间的替换测试做验证。
- `crates/wing-gateway/src/storage/tests.rs:1608–1652` 以 30 秒同时验证 300 次 archive/restore 和 600 次 resolve/open。原盘独立全 storage 跑出同一个 `Elapsed(())`，隔离 tmpfs 原测试独立通过，耗时 0.27 秒。交付方原盘单跑 R0/R1 都有同型超时，`r1-full-test-pool.log` 也是这一项失败。现有证据无法将此归为新增数据竞态，也无法得出原盘全绿。建议用受控提交与读者交错另测正确性，保留原盘 churn 结果记录。无需扩大产品阈值。

### [S] 测试证明范围应按实际断言记录

- `crates/wing-gateway/src/storage/tests/parity.rs:35–115` 的 70 工位用例证明 R1 跨过旧工位及准入数量并有独立存储进展，配合 R0 源码可识别原 8/2/64。R0 在测试设置的 Tokio 单阻塞线程内超时，日志单独不能区分三个阈值。`parity.rs:241–293` 的 R0 在内存追加阶段失败，未到文件编码分支。`parity.rs:295–323` 的 R0 在 `batch.eof` 失败，首先碰到 64 KiB 步长，未直接打到旧读字节总账本。R1 测试断言多个部分缓存合计超过该总账本后每个游标完整读回。
- `crates/wing-gateway/src/storage/tests/parity.rs:119–171` 在排空 12 个同 SID append 后才调用 archive，证明 FIFO 与归档后的旧句柄拒绝，归档与待写竞争仍由 `session.rs:351–377,558–612`、`session/movement.rs:763–901` 的锁序及既有 move 测试支持。建议将便于确定次序的 archive future 与已入队的 append 共同挂起，再释放前置 fsync，检查持盘字节、generation 和 ACK。

## 逐机制核准

### [N] 普通文件工位、登记和关闭

`crates/wing-gateway/src/storage/executor.rs:23–98,118–167` 已移除 R0 8 前台、2 后台、64 受理额度以及字节账。普通任务优先复用已发布为空闲的工位，否则创建独立线程。空闲表/关闭状态与创建/发布的锁防止 shutdown 接走 sender 时仍有新工位登记，actor 登记锁防止 `close+wait` 穿过已通过取消检查的注册。已启动闭包随 token 存活，取消等待者不会放掉它持有的同 SID 顺序。测试中复用得到相同线程 ID，注入 panic 后收到 `Internal` 并成功更换线程，隔离真实 `EAGAIN` 有 I/O source，释放进程软限后还能启动，放弃等待的在途任务在关闭时仍被等待。独立 storage 测试中的 70 个受控阻塞 SID、另一个 SID 和 Tokio 阻塞池隔离通过。fork 的已受理清理义务见阻塞项。

### [N] 描述符、读取批次和真正的 trace 单行策略

`crates/wing-gateway/src/storage/scan.rs:39–120,197–216,289–308,498–570,646–694` 移除了 64 个快照描述符、共享读字节和额外 64 KiB / 128 行的调用内上限。64 KiB 内部块与目录枚举小批总会继续产出，调用者提供的 `max_bytes/max_lines` 继续生效。32 MiB 单行限制仍只应用于增量 reader，对照 `libs/core/wing/store/history.py:12,185–226`。普通 `iter_all` 可读超长合格记录，见 `libs/core/wing/store/file.py:315–334,389–402`。独立用真实库同时保留 72 个 reader，随后在本测试进程填满 fd 直到原生 `EMFILE`。存储层返回 `Unavailable` 和原生 `EMFILE` source，释放后新读者能读到原记录。增量游标持 guard 跨阻塞工作，接收前保留 batch，防止放弃等待者使游标越过未交付记录。定向的 lineage、tail、长记录与聚合读取测试通过。

### [N] 历史提交、同 SID 顺序及归档写栅栏

`crates/wing-gateway/src/storage/disk.rs:433–460,486–512`、`session/append.rs:212–250,298–359,597–625`、`session/version.rs:165–188` 去掉批次的编码/排队/常驻字节账及 proof 的 1 MiB、4096 条拒绝。磁盘仍先编码完整 payload，再用提交证据确认原 inode、候选 prefix 及整批持久化，回卷失败保留不确定边界。PY `libs/core/wing/store/file.py:404–484` 在动盘前序列化全批并在写错后恢复确认偏移，内存后端直接追加。`storage/session.rs:98–108,327–377,558–612,927–940` 的共享名字顺序、状态所有权和 generation 校验阻止一个旧 log handle 越过归档/恢复，`libs/core/wing/session/manager.py:1203–1206,1238–1245` 有同步逐出与 rename 的等价交错。独立 storage 测试的 8300 UUID / 大于 1 MiB proof 冷恢复、超过 256 MiB 的文件整批确认、非截断读回、12 写 FIFO、失败回卷及归档旧 handle 返回 `SessionArchived` 均通过。内存 nesting 与 owner 的上游闸见前文。

### [N] SQLite 的底层队列、连接和真正的等锁

`crates/wing-gateway/src/storage/database/worker.rs:61–81,114–144,168–222,243–303,305–354` 已去掉 64 项受理和 1 秒排队失效。每条连接的 owner 仍串行持有该连接及事务态，若 interleave，同一连接里的 `BEGIN` 和 `COMMIT` 之间会混入下一项事务或读到未提交状态。writer 进入事务后需要结算，usage 被取消时 interrupt 与 progress handler 必须先撤销再复用连接。`database/transaction.rs:10–38`、`database/connection.rs:27–46,59–81,154–176,293–313`、`database/reclaim.rs:12–19,37–75` 保留所需的事务核对、实际等锁和回收门控。PY `libs/core/wing/db/database.py:50–71,218–261,327–356,435–506,606–620` 支持 2 秒启动冲突窗口、200ms 启动等锁、稳态 5000ms、诊断及回收 250ms，以及 25% / 64 MiB 回收条件。PY `libs/core/wing/memory/sqlite.py:49–50,694–702,739–765` 支持 Memory 实际锁等待与创建所有权。独立 R1 的 72 队列项 FIFO、实际外部 SQLite 锁超过 R0 队列期限后继续执行、5000ms 真实等锁源及独立 usage 读、事务 panic/rollback、shutdown 与冷启动测试通过。Memory 同库不同连接的读写归属见阻塞项。

### [N] fork、spill 和归档压缩的已核准同步与尺度

- `crates/wing-gateway/src/storage/session/fork.rs:60–145,188–218,305–383` 移除 16 staged fork 配额。保留同 SID/折叠别名的唯一预留及隐藏 staging，先选中完整前缀并同步后发布。同一名字两个 actor 同时通过“目录不存在”会污染或覆盖子会话。对照 PY `libs/core/wing/session/manager.py:726–807` 的无挂起区间，保留发布与所有权，移除独立源配额。独立 R1 的多 stage、别名、正常取消/丢弃、碰撞及冷恢复均通过，真实清理工位失败见阻塞项。
- `crates/wing-gateway/src/storage/spill.rs:245–304,319–435` 移除 32 个并存 writer 数量及单 writer 邮箱容量。仍由 `&mut SpillWriter`、消费式 finish/discard 和 actor 顺序保护同一文件。64 MiB 截止写入且守 UTF-8 边界，周期清理 7 天、256 MiB 为 PY 原有的每文件与保留策略，见 `libs/core/wing/spill.py:44–46,68–102` 和 `libs/core/wing/background/spill_retention.py:45–56,241–252`。Rust 在私有 `.pending` 上写，发布后 `.txt` 进入巡检，活动私有文件不能被 sweep 当公开结果删除。34 writer 的内容、预取消、discard、shutdown、UTF-8 及巡检用例通过。完成回执交付和替名次数的待决见前文。
- `crates/wing-gateway/src/storage/archive.rs:20,341–417` 和 `crates/wing-gateway/src/boundary/storage.rs:94–110` 保留压缩的 8 KiB 下界、256 文件及 256 MiB 原始字节每轮门槛。PY `libs/core/wing/store/base.py:67`、`libs/core/wing/store/file.py:80–87,1216–1259` 在两者任一达到时结束本轮，可包含跨过字节门槛的最后一份。压缩和验证在 lane 外，装入时重新核对同一生成，恢复与装入不能同时改变同一来源。独立 R1 的损坏、两态、自愈和取消测试通过。

### [N] 索引串行的边界、磁盘凭据和离线 cutback

`crates/wing-gateway/src/storage/session/archive_index.rs:55–96,160–200,413–487,617–648` 移除索引读写 64 MiB 和 8 等候项。共享 `index.json` 的读改写及修复落盘共用 guard，并在提交前验证当前索引字节及 move 事实。若 archive A、B 同时读旧索引、各写自身新行，后一次 rename 会丢掉前一个条目。普通读从原子替换前后的某个 fd 读，去掉读取端 guard 后仍需要针对真实变化验证。旧 `try_lock` 为 lane 内的快速投影，失抢会同步目录后交 lane 外的待提交投影，未形成等待数量限制。`crates/wing-gateway/src/storage/session/movement.rs:189–237,1122–1150` 移除 1 MiB move receipt 上限，4 KiB 作为换 inode checkpoint 的分界，超过后仍完整写入。`session/metadata.rs:153–197,313–376` 移除 256 KiB 元数据旧视图门槛，仍用文件/历史身份、staged image 与发布失效校验。`session/publication.rs:97–118`、`session/metadata.rs:124–140`、`storage/cutback.rs:267–312,329–345` 已解除文档读大小拒绝，版本、身份、内容和真正 I/O 错误检查仍在。独立 R1 跨十个投影、长 receipt ACK、长元数据旧视图与 cutback 长 JSON 测试通过。归档无关活动造成全局拒绝及目录替换验证见前文。

## 验证记录

- 本树提交和静态检查。`git rev-parse HEAD` 为所审 SHA。`git diff --check a97bd697550c1f79ef5fb9ee933c834252755772 6582e4cdccc6cc307a86070ea9e7cdafcddcfeb3`、`cargo fmt --all -- --check`、`python scripts/ci/comment_budget.py` 均通过。注释扫描 1361 个文件，0 违规。`cargo clippy --locked -j 2 -p wing-gateway --all-targets -- -D warnings` 退出 0，Cargo 另外报告 `image`、`tracing-appender`、`walkdir` 三个清单依赖警告。
- 独立构建与定向用例。`cargo build --locked -j 2 --bin wing-gateway` 通过。`cargo test --locked -j 2 -p wing-gateway --lib 'storage::' -- --test-threads=4` 为 122 通过、1 失败。失败为原盘归档 churn 超时。使用同一次构建产物在独立 tmpfs 执行 churn 及 catalog fallback 的 `--exact` 用例均通过。独立临时 harness 从该次 R1 构建链接公开存储库，并直接纳入原 `executor.rs` 做工位 panic、真实线程创建失败、复用及关闭测试。故障栅栏、软资源限制和合成数据均局限于独立测试进程。描述符 harness 软限 192 用来触发真实 `EMFILE`。
- HTTP/WS 独立复验。用本次构建的二进制复跑交付的 `C/storage/protocol.py … r1`，10 个 SID 的 WS 连接、ACK/request ID、相对事件顺序、committed 单次、fake Provider 回复与调用数、67111308 字节索引时间、冷启动、恢复后的完整 history 行均通过。另独立得到两项正常入口负例，Memory 503 和归档 GET 409，详见阻塞项。协议复验最初因隔离 HOME 缺 `websockets` 未开始，随后将相同依赖复制到审查临时目录再运行成功。
- 交付证据复核。`C/storage/r0-storage.log` 为 113 通过，`r0-positive-probes.log` 的六个额外正向探针均在 R0 失败，因果覆盖范围见前文。`r1-full-test-pool.log` 为 951 通过、1 失败。`coverage/full.log` 是另一次执行，跳过 churn 后 951 个库用例与 4 个二进制用例通过，`coverage/catalog.log` 单跑 catalog 用例通过。按 `coverage/final-summary.json` 重算并核对 `coverage/counts.txt`，storage 生产 21 文件行覆盖 `7170 / 7915 = 90.587%`，整网关所报 `66089 / 71641 = 92.25%`。这是基于交付覆盖数据的复算。`executor.rs` 为 `107 / 123` 行。`protocol-r0-verified.log` 证实十个普通回合完成，扩大有效 JSON 索引后十条时间变空、冷恢复 503。`protocol-r1-verified.log` 证实同结构的 R1 成功，并由本次隔离复跑确认 R1。R0 的产物和记录只读审阅。

- 退出核对。独立 PID 和网络命名空间内的进程均退出，临时测试沙箱已清理。审查树 HEAD 仍为指定 SHA，`git status --porcelain=v1` 为空。

## 总体结论与待决

`6582e4cdccc6cc307a86070ea9e7cdafcddcfeb3` 消除了大多数底层自设配额。结论为退修。C storage 须收口 fork 在真实工位创建失败后的清理所有权，以及无关 live 发布导致的归档读拒绝。C 与 D 须收口 Memory 读连接归属及正常入口容量，C owner 与 B 核对外层 fork、历史和归档投影额度。其余待决包括 Audit 独立连接、内存历史深度、spill 回执取消与替名边界、固定时钟条件下的归档目录替换及原盘 churn。同 SID 归档时序、SQLite 单写者事务、索引读改写与 Python 已有策略边界均应保留。
