> 来源 `T/D/verify/review.md`，原件第 1–100 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D 组独立正确性审查

**结论：需返修。** 主叠加在真实 HTTP／WS 上跨过了 Wake、远程工具、Provider 和 Fleet 的旧阈值。仍有两个可独立复现的 Todo 故障、未接入的 C-entry、背离 Python 的 Audit 写连接和资源门槛，以及失败的全包门禁。覆盖率 93.80% 可复算，是 D 原树的 Linux 生产行覆盖统计。

- 主实审 `5eca2f590511662bdf6613a476cdd0d49b238323`，树 `c0cdd2c26b8e343e32baf9227ea2f7d98d3848e6`。D `c97a381b164b085a689eeb27b7c870d478adb842` 之上依次实合 B `e212f16510ff7af4463c3bf171876cd430964012`、C-history `74564586d716e49aca8d6611b11260298dbf6608`、C-storage `1bc118baa91a13d0034e7793e5461b17014bfc5a`、C-agent `be2b86c67993073f08b379a5fcdefb0de05a1463`。C-entry `e0735f27a25c2df658ca4fcc1944ecbd6c9af403` 的主线合并有六处冲突并 abort，见 `logs/merge.log` 和 `logs/merges/C-entry.log:2`。
- entry 隔离支树 `3e1af015e8ea3cc4c48121aa5449341c84e2a548`，树 `869c5e8f1927fff727e691b6b4c9acf5bdaaa3d9`。从 D+B 叠 C-storage、C-agent、C-entry，C-history 缺席。设施 `63a515d60290b0aab5e823c54eac4a0e38124b38`，PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。
- 以下源码位置默认相对 `crates/wing-gateway/src/`，PY 位置相对 `libs/core/wing/`。`logs/` 相对本报告，`verification/` 指冻结设施。独立重放使用私有目录、新解包且 `uv sync --frozen --offline` 的 Python 环境。Rust 重放使用复制并核哈希的主叠加和 entry 二进制，构建和全包数据来源为冻结日志。测试进程用私有 PID／网络、HOME、WING_HOME、会话目录和回环端口。我的临时树均已清理。

## B · 阻塞

### B1 · 主叠加订阅容量使正常客户端断线，entry 仍需实合

- **位置和证据。** `session/owner/stream.rs:31–36,121–135,243–292,308–352` 在 socket 队列之前叠加每订阅 128 条、16 MiB、有限大事件和每 Hub 256 个订阅，还以两个 clone 工位限制准备。成功入队前算账，满则移除订阅并返回 `Lagged`，`platform/ws/connection.rs:812–829` 结束连接。两次冻结的 64 项 Todo 都出现订阅 `Lagged`，新私有重放同一主叠加二进制也退出 1。PY `gateway/server.py:574,647–671` 在事件总线接收后按**每连接序列化待发字节**执行 128 MiB 回收，`gateway/frames.py` 单独管分片和硬帧界。公开探针是健康的读端，数据远低于这个出站字节界。主树还有 `session/owner/live.rs:41–54,328–365,1206–1246` 的 64 项／16 MiB 入箱、全局 128 MiB 入箱与 2 工位／16 等待者的事件准备拒绝，`session/owner/projection.rs:262–269` 从 4 MiB 快照截点暴露不完整状态。PY `agent/inbox.py:96–146,250–276` 使用无界 deque，反馈和请求 ID 校验独立。
- **处置。** 在包含 history 的干净树实合 entry 去限，保留 generation、切点、取消、订阅失联显式错误和同连接 FIFO。entry 提交的 `session/owner/stream.rs:138–214,247–275` 已证明无界内部流可接 B 的出站策略，且保留原子入队／绑定／回执。合并时还须处理 entry 隔离支树继承的 `session/owner/mod.rs:199–205,1350–1354` 和 `live.rs:1039–1059,1096–1110`，其中全局 128 MiB snapshot reservation 可在单个连接出站计费之前拒绝订阅或让刷新退订，不能把该全局预算带回。保留共享快照、历史 pin 和同代绑定。验收用 `cases … tools:same_target_todos`，再越过旧的订阅数、入箱和跨连接快照总量，验证完整事件、有序回执及 Python 每连接字节超限的原行为。
- **置信度高。** 冻结的两次实网失败、私有重放以及资源拒绝链一致。entry 快照预算是源码证据，未独立压到容量。

### B2 · C-agent 在进入 D 的顺序门前已打乱同资源调用

- **位置和证据。** `agent/tools.rs:497–556` 按下标创建 future，然后各自等待 journal 和 `compute`。下标 1 的准备可以先于下标 0 结束。`tools/builtin/mod.rs:190–223,453–461` 到进入 builtin 才在 `mutation_order.rs:21–46` 按抵达顺序为同 SID Todo、同请求文件组排号。`join_all` 保持返回数组顺序，实际 Todo 读旧值→计算转换→替换可倒序。PY `agent/tool_executor.py:181–214,342–380` 按模型列表创建任务，默认无用户 Hook 时无需挂起即可调用 `tools/builtin/todo.py:132–164`，其中前一状态和新状态的计算／更新没有 await。冻结 `logs/entry-early/tools-same_target_todos.log` 已收到并检查 64 个成功的持久结果，只有 20/32 个正确转换。复制同一 entry 二进制重放得到 18/32，也通过了此前 64 条成功结果的断言。这与主线 WS 先断是两个故障。五轮 8 个同路径 Write、五轮 8 个混合别名 Write/Edit 的成功样本，以及 D 直接按序调用 builtin 的单测，均保留为正向证据。
- **处置。** 在异步准备前给相互冲突的模型调用登记顺位，跨 C/D 传递批次和模型下标或等价的预登记票。取消、非法参数和准备失败都要结算占位。Todo 同 SID 以保序原子更新发布；文件保留路径归并与提交前重查，已确定不冲突的目标可以独立提交，先前 FIFO 写入或发送 Diff 的等待不能拦住它。验收用 64 项原 probe 要求 32 个准确下标，并用受控屏障倒置两个准备任务完成次序，复验别名 Write/Edit、取消、17 个独立工具同批及独立 FIFO。
- **置信度高。** 两个 entry 运行出现不同的错误下标集合，源码的竞态和实测形状吻合。文件和 Todo 共用晚入场设计，文件失序风险来自调用链，现有文件样本通过。

### B3 · Audit 的 5 秒批次截止可以无 SQLite 锁冲突就丢事实

- **位置和证据。** `platform/gateway.rs:259–264` 把主写口和 Usage 读口交给 `services/ops/mod.rs:45–68`，Audit、Catalog、rollup、Wake/cache 共用主写 owner。`services/ops/audit.rs:554–565,599–649,701–711` 在主库排队之前起 5 秒整批截止，以 250 ms 等锁切片及 25 ms 让行重试，拆批也沿用同一截止，未知提交借用 Usage 读口求证。主库可被一个长于 5 秒的其他任务占住，Audit 到真实 SQLite 工作前便过期。组件 `audit::tests::shared_deadline_checks_queued_transactions_and_subsequent_attempts` 明确断言该路径。PY `audit/writer.py:32–49,66–102,122–152` 的 4096 含在途、128 条／50 ms、5 秒前缀 flush 需保留。生产 `_run` 使用 `Database(shared.path)` 的独立写连接，`db/database.py:57–65,250–261,436–456` 的 5 秒是 SQLite 等锁，事务失败后分别处理事实和 rollup。对端真实锁、回滚和回执丢失有独立组件覆盖，见 `services/ops/tests.rs:552,2082,2110`。公开 `background:gateway_ws` 独立重放确认重启后六条事实，`background:gateway_http` 的真实 trigger 回滚走的是 Memory；分别确认这两项，专用 Audit 口仍待接线。
- **处置。** 让 Audit 持有同一 WAL 文件上的专用、受监督写连接，关停先断准入后按接受序 flush／join。删除共享 owner 所需切片及覆盖排队／拆批的截止，保留 SQLite 的实际 BUSY、事务回滚、可见故障和前缀回执。未知提交以可独立进展的 WAL 读见证定论，保留确认前禁止重放。增加主 owner 已入场但未持 SQLite 写锁、以及外部真实 WAL 锁和触发器故障三类屏障，分别核对独立进展、真实故障、无重复和重启对账。
- **置信度高。** 写路径及存在独立连接的 Python 路径直接可证，实网健康路径通过，专用接入后的故障隔离应复验。

### B4 · Provider 的响应头与配置／业务 JSON 仍有 Rust-only 拒绝

- **位置和证据。** `provider/transport.rs:196–209` 的 Reqwest HTTP/1 使用 Hyper 默认响应头数。冻结探针送 101 个响应头，PY 一次成功，R1 尝试两次后 `error_during_execution`。`config/catalog.rs:385,567–574` 在传到 `provider/transport.rs:164–171` 之前以 `i64` 通用配置类型拒绝 `max_connections=2**63`，PY `config/models.py:250–263` 接受且公开重载后请求确实走 `/wide/`，Rust 重载 `ok:false` 后仍走 `/old/`。两项在私有主叠加副本都重现。`provider/decode.rs:451–473` 还对工具参数用语义级的 `Value` 深度与定宽整数校验，PY `provider/base.py:166` 的 JSON 路径接受例如 512 层和 `2**64`，见 `D/provider/decisions.md` 的 D-provider-11/13 与依赖探针。深度／整数的公开重放未在本轮执行。冻结 `provider:response-headers`、`provider:wide-connection-limit` 的退出 0 代表差异复现。
- **处置。** 将 HTTP/1 切到能同尺度执行锁定 h11 未完成头字节语义、接收合法多头的客户端入口，保留真实协议、IO、重试、取消和连接租约。配置和 JSON 路径做精确值校验及传递，给公用表示增加需要的能力，保留 CPython 的真实整数转换限制、非法参数和配对错误。验收用原 101 头和 `2**63` 热重载，将差异 oracle 改为 PY/R1 都成功并确认真实上游路径。另用深层业务字段、精确大整数和非法 JSON 的正反对照。
- **置信度高。** 公开头数／重载已重放，深层业务 JSON 依源码和提供者局部证据。

### B5 · Bash 配置正则的编译大小仍是产品行为门槛

- **位置和证据。** `tools/builtin/bash.rs:195–211` 对已通过语法子集判断的模式显式 `.size_limit(256 * 1024)`，编译失败会要求确认。PY `tools/internal/shell_safety.py:43` 对受信配置执行 `re.search`，没有此大小策略。`D/tools/decisions.md` D-tools-24 和 `D/tools/logs/order-regex-engine.log` 保留 `^printf yes(?:[xy]{500000})?$` 对 `printf yes` 的正例，以及当前 256 KiB 和库缺省 10 MiB 都被编译上限拦下的证据。
- **处置。** 在与锁定依赖的接线中移除此资源上限及相同的库默认拒绝，保留现有语法判别和权限路径。使用原无副作用命令正例和非匹配、无效模式、需要确认的反例，核对真实工具入口。
- **置信度高。** 源码与已记录的锁定环境探针一致。

### B6 · 全包测试与 Clippy 门禁未通过

- **位置和证据。** `logs/overlay/tests.log:1195–1235` 记录 1067 通过、3 失败、4 ignored，二进制四个测试另通过。`agent/aside/tests.rs:897–910` 仍要求 256 KiB+1 规则过载，实际合法加载成功。`session/owner/operations/tests.rs:1565–1604` 原 200 万条构造在 `rewind` 上要求 `HistoryTooLarge`，实际取回 `Some("retained")`，entry 重复该失败，见 `logs/entry-isolated/owner-tests.log:178–189`。`agent/compact/tests.rs:54,617,3707–3721` 的首文本消费后先等 `discarded_attempt == Some(1)`，Provider `transport.rs:465–484` 要消费方继续拉取才放行 SSE 事件，错误／重试在后面才能读到；冻结子进程两个屏障均超时，见 `logs/overlay/tests.log:408–423`。D 原树的另一失败 `ReadImage` 存储满已由真实 C-storage 叠加纠正。`logs/overlay/clippy.log:3–65` 报 `provider/token_count.rs:99`、`session/http/budget.rs:8–11,21–27,53–66` 的残余 dead code 共八项。冻结 build、fmt 和后补跑 diff／comment budget 通过。
- **处置。** 规则和 rewind 两项保留原字节／行规模与异常路径，分别改为完整成功、重放和冷恢复断言。Compaction 重置屏障于可达到的公共流边界，首文本、真实错误、重试和取消的序次都保留；若修正屏障后仍失败，追实际进度发布因果。清理旧容量判断的无调用定义和残余测试接线，保留仍用于 inline/offload 选择的估算。以 `CARGO_BUILD_JOBS=2` 重跑 `cargo test --locked -p wing-gateway --no-fail-fast` 与 `cargo clippy --locked -p wing-gateway --all-targets -- -D warnings`，合并树复验 fmt、diff 和注释预算。
- **置信度高。** 失败码、具体断言及客户端与生产流的等待条件均可查。Compaction 结论定位在当前测试交错，取消产品路径仍需带原断言验证。

## S · 应修补或补证

- **S1 · Python 线程池作用域待接线。** `tools/host/routes.rs:48–60,185–201` 和 `tools/host/workspace.rs:431–455` 把 AnyIO 的 40 token 用成 workspace 私池。PY `gateway/workspace/routes.py:132–144` 的 sync handler 与 Starlette FileResponse 共享 AnyIO `current_default_thread_limiter()`，其范围含其他实际经过 `run_in_threadpool` 的同事件循环调用。`D/tools/decisions.md` D-tools-17/22 另列 CPython 3.12 `asyncio.to_thread` 默认共享执行器，和 AnyIO 池是两件事。按锁定依赖核实实际成员、获取与释放时机，用不同领域的阻塞屏障测共享作用域，重复验证每次 FileResponse 读释放。保持 Tokio blocking 调度，避免用任意私池、统一全局预算、改大阈值或拒绝来收口。Read 的四个扫描工位有 PY `tools/builtin/read.py:56–68,112–121` 直接依据，单独保留。置信度高（现有作用域差异），中（全部跨域成员待实测）。
- **S2 · 设施应把覆盖率、验收状态与退出回收做到同样可重放。** `verification/coverage:34–56` 的 `status` 只打印，末尾可仅凭百分比退出 0。这里 D 插桩 harness 982/3，单跑原设置测试通过；插桩 live 有 Wake144、严格远程 burst、ReadImage 失败，历史运行还有脚本 EOF。`verification/entry-isolation:23–29` 打印 owner 101 后可凭最后 probes 退出 0，且默认列表欠 `tools:batch17` 和 `tools:same_target_todos`，证据另存 `logs/entry-early/`。`verification/r0:6–11` 和 README 缺 R0 `provider:body17` 的统一调用，存在完整单跑证据。终端在 `coverage` 明列 6+4+4 个子场景；六域冻结原脚本完整归档，但 README 的主叠加矩阵选跑重点，未证明六域所有早期用例都在主叠加重打。保留各轮原日志、行规模和完整退出码，增加一条包含缺项的复跑索引和严格 gate，分别返回 probe／测试状态。`verification/isolated:4–11` 的 `--kill-child` 能收进程，正常探针也检查应用退出，但每次 `isolate.*` 目录留在 runtime，外层应以本次独占目录的 EXIT trap 负责文件回收。置信度高。本轮从冻结快照跑过 `bash -n`、`prepare` 和下述 probes，早期 shell 错误不出现在这些重放中。
- **S3 · Logging 两条路径的保证不同。** `platform/logging.rs:154–191,263–327,362–395` 一条 tracing 生产 FIFO 同时供 stderr 和 daily，4096 含 WARN 留位 64，低位才汇报，70 KiB 无截断。`platform/logging.rs:37–122,403–415` 启停横幅／sink 错误及创建 daily writer 失败时的 stderr fallback 是另一个无界直发信箱。常态与 PY `common/logger.py:351–391,437–455,483–523` 的队列策略一致，PY CLI 自身已有直发横幅 `gateway/cli.py:115–129`。真实 sink 失败证据来自 `platform/logging.rs:566,598,628,682–754` 的组件测试，公开 WS Audit 测试只证明正常 drain。应保留横幅／错误可见，检查 fallback 启动、stderr 写失败和最终 flush 的报告路径；普通 tracing 进入 fallback 时核对有无与 PY 一致的记录处理策略。置信度高（正常队列、分流），中（fallback 对照）。

## N · 核验通过的分项与应保留同步

| 分项 | 原规模、结果和证据 |
| --- | --- |
| Wake 控制和投递 | 主叠加重放 144/144 目标经 WS 和历史确认，SQLite 全 `done/1`。72 个 HTTP `100 Continue` 都压住 body 时独立请求 200，放开后 73 个注册 ACK 和持久记录，HTTP 停机自行结束。集中 24 对同时等响应、重复登记并再完成源回合，仅见每对一条历史和一次计数，私有 PY 重放结果相同。归档 PY／R0／D 原树结果分别见 `logs/{py-live,r0-live,d-live}/`，R0 的 144 最终也完成，控制 64 个 `100`、8 个 `503`，独立请求 `503`；D 原树 64 done、42 active、38 failed。主叠加跨过 C 存储边界后 144 全绿，见 `logs/overlay-wake/`。Wake 的 `dispatch.rs:273–353,472` 和 `operations.rs:113–159` 要保持 trigger 认领、同目标先后、归档和取消交接，防止一次性触发在两次读取 `active` 后重复入箱。PY `wake/service.py:478–503` 与同步 SQLite 公布给出依据。|
| 工具并发、文件和图片 | R0 远程 256 可进入、41 quota 失败；D 原树 297 可进入、231 成功、66 次 WS 输入队列拒绝。主叠加严格 oracle 与私有重放均为 297 已进入、297 成功、297 持久、零容量错误。首 16 个回调阻塞时第 17 个已入业务，原 17 条顺序落盘，PY 私有副本和 entry 冻结日志通过。`logs/overlay-tools/` 的同路径五轮及混合五轮都依序提交 8 次，独立文件在 FIFO 挂住时仍前进，FIFO 完成／取消结果分别实收 131078／65536 字节。远程真实断连、上传暂存回收通过。确认版 16 张互异 PNG 的工具参数、媒体引用、WS 服务回执与 HTTP 原字节一致，缺文件公开失败且无媒体。D 原树 ReadImage 容量失败和首轮主叠加夹具失败仍可读；`logs/overlay-tools-confirm/`、entry 和私有重放通过。`tools/builtin/files.rs:83–127` 的路径级队列、重查及提交后发布，保护别名、取消与修订所有权。|
| Provider 规模与 EOF | 主叠加原 65 MiB SSE 注释和 5 MiB 业务事件通过；修正历史 JSON 取值后的 68 个增量合计 17,825,792 字节，以 WS 和持久 assistant 原文核对，私有重放相同，正文摘要 `918413e8cfc30d34eb26a52ffcbe9fce5bde4bf2f5568d9a1592a936b508b864`。R0 明确因 agent 进度预算失败，首轮主叠加 `AssertionError: [None]` 保留，见 `logs/{r0-provider17,overlay-provider17,overlay-provider17-confirm}/`。独立重放证实缺省 2000 条真实已到上游、2001 等池、另一个 client 完成、取消后队尾完成。4096 个 Provider 逻辑调用在途时，池为 1 的 upstream 仍在持有，第 4097 个异 Provider 真实完成；准备脚本的 40 只围住客户端创建，不围住在途调用。`provider:null` 实证 100、显式 1、有序重试、401／429、Anthropic EOF 与取消见 `logs/overlay-provider/`。保留连接租约到实际 body 边界、每 client FIFO 与被取消头等待者交棒；`provider/transport.rs:59–85,164–178,281–315,430–432` 和 PY `config/models.py:250–263`。|
| Fleet 与终端 | Fleet R0 480 项进入、36 项 503。主叠加独立重放原 516 个上游屏障全保持时第 517 个独立 HTTP 完成，逐正文匹配，真实网关退出，全部 SSH 桩 PID 和控制目录回收。PY 采用确认日志 `logs/baseline-confirm/fleet516.log`；早期 `logs/py-live/fleet516.log` 保留 Content-Length 夹具失败。Fleet `config/fleet/http.rs:72–135` 保留每个 Target 的池行为，PY `gateway/fleet/supervisor.py:34,240` 是 100 连接、20 keepalive。终端日志 `logs/d-coverage-verified-live/terminal-{primary,review,transport}.log` 覆盖 8/9 PTY、33 升级、目录阻塞、输出顺序、替换、真实 PTY 错、keepalive、close 和 shutdown。`tools/terminal/service.rs:336–374` 的 8 槽及启动→发布串行有 PY `gateway/terminal/service.py:193–217` 依据；历史 8 MiB／5000 行见 PY `gateway/terminal/history.py:6–15`。|
| 背景、日志和配置 | 冻结 HTTP 真网关确认 setup 与正常 metrics 并行及真实 `EIO`、八个停滞上传、17 个 Memory 记录与真实 rollback、Usage 两个未读大响应时第三个完整成功、重启后的 trace 修复去重。WS 的六条 Audit 事实独立重放成功。Trace 每种格式保留 4 个**活跃 reader**，开读句柄和静态辨识可先行，`services/memory/trace/worker.rs:220–275` 对照 PY `memory/trace.py:288–350`。保留 Audit FIFO/flush、日志同 FIFO、telemetry 的 512 series（PY `telemetry/registry.py`）。配置 `config/reload/mod.rs:633–653` 保留保存与发布串行并追踪断客后的已接事务，对照 PY `runtime.py:1060–1133` 的指纹检查、备份和原子替换。缓存 `provider/ledger.rs:125–145,166–196` 的每 SID 写序保护读旧 head→判断→提交与清除交错。`logs/overlay-background/`、`logs/overlay-config/` 及六域决策表。|

覆盖率核验以生产 ELF 的 D 四个目录可执行行作分母，生产／测试对象合并数据按 `(相对源码文件, 行号)` 取最大记录，再只数生产行内的正命中。`logs/d-coverage-verified/production.lcov` 与再加生产 rlib 对象的 `production-object-union.lcov` 逐字节相同。对两份分母用 `verification/production-coverage.py:6–17,31–45` 分别独立复算，与 `logs/d-coverage-final.log:96–102` 逐行一致。总计 27,960/29,808，93.80%。按域是 background 93.73%、config 93.45%、provider 95.18%、terminal 92.22%、tools 95.18%、wake 92.00%。更早 live 汇总 27,956/29,808 的 93.79% 也保留。指标来自插桩执行，可计入失败前已走过的生产行；主叠加整体覆盖率及完整门禁仍待最终实合树复验。置信度高。

## 隔离重放

在自己的产品副本对应 SHA 下执行。冻结入口用自己的绝对路径、私有 runner 根和两并发构建。静态报告中的已知失败命令预期退出非零，保留输出。若用冻结二进制进行探针，先复制到私有目录并比对 SHA-256，主叠加是 `7da46eb293522f491f7c2ceb0787ba552256c024ce2f0a8eb398319084ccfeb7`，entry 是 `ae32a1c021b71b9945e691c208fbcc343d585a178c0c77d3a81ae60293f7161d`。私有 Rust 重放采用此法。`entry-isolation` 构造树时每次使用新根，生成的 merge commit 标识可能因时间而变，比较树对象和父提交。

```text
review_dir=$(mktemp -d 〔本地路径〕)
trap 'rm -rf -- "$review_dir"' EXIT
export VERIFY_TASK_ROOT=T
export VERIFY_RUNTIME="$review_dir/runtime" VERIFY_LOGS="$review_dir/logs"
export CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR="$review_dir/target"
unset VERIFY_PYTHON_ROOT
mkdir -p "$review_dir/suite" "$VERIFY_RUNTIME" "$VERIFY_LOGS"
frozen="$VERIFY_TASK_ROOT/D/verify/verification"
git -C "$frozen" archive 63a515d60290b0aab5e823c54eac4a0e38124b38 | tar -x -C "$review_dir/suite"
V="$review_dir/suite"
"$V/prepare"
"$V/cases" independent-py py "$V/python-gateway" tools:batch17 wake:concentrated
"$V/checks" overlay
binary="$CARGO_TARGET_DIR/debug/wing-gateway"
"$V/cases" independent-overlay r1 "$binary" wake:fanout144 wake:controls wake:concentrated \
  tools:remote_global_burst tools:batch17 tools:same_target_todos tools:read-image \
  provider:body17 config:fleet516
"$V/cases" independent-provider r1 "$binary" provider:default provider:admission \
  provider:response-headers provider:wide-connection-limit background:gateway_ws
# entry-isolation 以源码目录的 target/debug 取二进制，调用前取消外部 target 覆盖。
(unset CARGO_TARGET_DIR; "$V/entry-isolation")
"$V/cases" entry-order r1 "$VERIFY_RUNTIME/entry-source/target/debug/wing-gateway" \
  tools:batch17 tools:same_target_todos
L="$VERIFY_TASK_ROOT/D/verify/logs"
for denominator in production.lcov production-object-union.lcov; do
  python3 -B "$V/production-coverage.py" "$L/d-coverage-verified/$denominator" \
    "$L/d-coverage-verified/combined.lcov" | diff -u "$L/d-coverage-final.log" -
done
```

待决均为实现接线和验收结果，包括 C-entry 与 C-history 的实合、C/D 顺序票、Audit 专用 WAL 端口、Provider 表示和传输依赖、Bash 正则编译路径及共享执行器作用域。本轮没有新的资源策略获授权或需要审查者裁决。产品树和冻结设施保持原 SHA。
