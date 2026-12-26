> 来源 `T/D/wake/review.md`，原件第 1–88 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D-wake 独立正确性审查

**结论：需返修。** Wake 本域有两项可复现的行为问题。跨域集成另有一项已复现的投递阻塞，B 的共享 HTTP 容量仍待集成复验。冻结的 34 目标探针通过，同源异目标和 144 目标的实测结果仍构成交付阻塞。

| 对象 | 核验结果 |
| --- | --- |
| R1 `HEAD` | `c0ec0e879145fd52ac795b13a2a2294b81cd1747` |
| R0 | `a97bd697550c1f79ef5fb9ee933c834252755772`，为 R1 直接父提交，差异仅 Wake 六个文件 |
| PY | `3969411147d84ad89946a90a1cc1a3e16a94dc95` |
| 验证设施 | `51bd9dc018586b7bf84827528fc6b0b7ecf8582a`，独立库干净，运行其归档快照 |
| 审查模型 | 环境记录为 `codex/〔执行身份〕` |

文中 Wake 路径相对于 `crates/wing-gateway/src/services/wake/`，PY 路径相对于冻结提交的 `libs/core/wing/`。独立构建、假 Provider、网关和 SQLite 均在临时副本运行。HTTP/WS 复验使用独立网络和 PID 名字空间，启用 loopback，分别设置 `HOME`、`WING_HOME` 和会话目录，清除编排身份。

## 发现

### [B] D-wake-01 同源异目标的 Ask 被前一条 Done 的历史回执挡住

- 位置。`dispatch.rs:87–107,116–124,297–349`。`active` 的键是来源 SID，清除键需要整条信号完成所有目标分发和记账。`session/owner/live.rs:1940–1979` 中的 Done 回执可以等到目标真正写入历史。
- 实证。通过 HTTP 登记 `S → A` 的 Done 与 `S → B` 的 Ask。假 Provider 屏障固定 A 已有的一轮，等 S 第一轮 Done 以及 A 收到 Wake 的 `delivered`，此时 A 历史尚未写入该 Wake。启动 S 第二轮并在源 WS 确认 Ask。PY 在 A 仍受屏障控制时已在 B 的 WS 发布 `user_message_accepted`。R0 和 R1 的 B 在三秒观测窗内连 `delivered` 都没有，屏障释放后才收到 Ask。三版最终 A、B 的历史各一条 Wake，SQLite 分别为 `done/1` 和 `active/1`。PY `wake/service.py:451–498,503–537` 每次独立建任务，`runtime.py:244–258` 到 `session/manager.py:1703–1727,1772–1789` 的入箱路径不等待先前目标的处理回执。PY · R0 · R1
- 影响。合法的 Ask 可以被无关目标的长回合一直挡住。Done 的历史回执在 `settle_delivery` 内等待，10 秒的 admission 计时已结束。若等待中的 Ask 是解除另一路依赖所需的业务输入，两路都可能无法推进。
- 建议。保留来源序号、Done 静息与最新确认、同一触发器的 claim、同一目标的交付顺序和归档栅栏。将跨历史回执的等待范围收窄到存在交集的投递。增加同源异目标的屏障回归，要求 B 在 A 放行前收到 Ask，并检查两个 ID 的最终历史和记账。
- 置信度。高。三版真网关对照与生产调用链一致。

### [B] D-wake-02 全量列表将旧记录读错误映射成成功空列表

- 位置。`routes.rs:252–258`、`store.rs:61–83,185–196,312–323,908–912`。全量查询每行经 `Trigger::read`，一行的类型或解码错误也被 `read_error` 归为 `Unavailable`，随后路由返回 `200 {"wakes":[]}`。R0 在第一页之后的读错误会走 `db_error`。
- 实证。独立 SQLite 中插入 36 条已取消 timer，最旧行的 `prompt` 为 BLOB `X'FF'`，其余 35 行为正常文本。`GET /api/wake/list?all=true` 在 PY 返回 HTTP 500，R0 返回 503，R1 返回 200 空列表。默认查询排除这些取消行，三版均返回 200 空列表。R1 网关日志记录了坏行，但两个 HTTP 结果无法区分。PY `gateway/routes/wake.py:80–98` 投影完整查询，坏数据会明确失败。PY · R0 · R1
- 影响。读取失败可被调用方当作历史确实为空，35 条可读历史一并消失。`wing.db` 启动时不可用的正常降级场景与此错误需要不同的映射。
- 建议。保留单次 SQLite 一致快照。区分确知 DB 不可用与已执行查询中的行错误，沿现有非成功响应暴露后者。用旧页界之后的坏行、真正空列表和启动 DB 不可用分别回归。
- 置信度。高。三版真网关请求和数据库输入相同。

### [B] D-wake-03 跨 C 集成：放开 Wake 扇出会触发下游无业务依据的队列拒绝

- 位置。Wake `dispatch.rs:289–347,494–504,543–617`，`store.rs:185–219` 经 `services/mod.rs:240` 使用 `usage_reads`。`storage/database/worker.rs:32–33,64–85,123–129,331–337` 的每端口 64 项接纳和一秒排队期限仍在。投递走 `session/owner/mod.rs:1152–1259,1690–1713`，目标元数据和历史操作经过 `storage/executor.rs:9–15,149–154,185–213` 的共享接纳和工位。
- 实证。经 HTTP 创建 144 个不同的热目标，登记同一来源 Done，每个目标一条订阅，从源 WS 确认该 Done。PY 和 R0 的 SQLite 各有 144 条 `done/1`。R1 本次为 64 条 `done/1`、49 条 `active/0`、31 条 `failed/0`。49 条 `load before delivery` 明确带 `Overloaded: SQLite queue is full` 并进入内存 stalled 集合。31 条投递失败明确带 `Overloaded: storage queue is full`。这些拒绝已在关闭前记录。该次随后经 HTTP 请求关闭，进程退出 1 并报 `settled=false`。关闭期还出现源于存储队列的目标终态持久化失败记录。PY 同规模第一轮 Provider 屏障超时，退出后的 SQLite 已显示完整 144 条记账。另一次用最后一位目标的 WS 回执作为完成条件，确认 144 条全数记账并正常关闭。R0 也通过完整收口。PY · R0 · R1 网关 · R1 SQLite
- 影响。用户看到已确认的源 Done，部分目标得不到消息。`active/0` 的 stalled 只驻留进程，列表仍显示武装。重启也无法重新发出这一次已经结束的源事件。`FileDb` 加屏障的 70 目标组件用例和真网关 34 目标用例均不会验出此规模的生产拒绝。
- 建议。由 C 去掉共享队列拒绝、纯资源工位和排队过期，保留 SQLite 连接单所有者、事务边界、会话归属、关闭与真实 I/O 错误。合并后原样复验 144 个 HTTP 登记的真实扇出，按 ID 核对 `delivered`、目标历史、计数与关闭，并复验 72 个同时释放的控制请求。Wake 保持独立目标并发和原有真实失败处理。
- 置信度。高，针对已出现的两个拒绝原因和持久结果。关闭的全部失败原因没有单独归因。

### [S] D-wake-04 组件回归受五秒文件写入窗口影响

- 位置。`tests.rs:30,96–116,422–437,1085–1114,1382–1389,4215–4243`。
- 实证。两次默认运行 `cargo test --locked -p wing-gateway --lib services::wake::tests` 均有 72/74 通过。两次失败项均为 `concentrated_asks_cross_handoff_count_bytes_and_depth_in_order` 和 `rejected_signal_ledger_settles_independent_sources_while_a_conflicting_scope_waits`。两项各自单跑通过，同一个编译出的测试二进制另一次默认并行运行 74/74 通过。270 项在 `FileDb` 中实际争用同一把连接锁并写入真实 SQLite。失败点分别是等 pending 清空和等无关行到达 `done` 的期限。首轮 · 再次用 Cargo 验证 · 同二进制通过
- 影响。并发回归会随文件系统与同机负载而变红，难以从 `Elapsed` 定位业务边界。
- 建议。用明确的入端口、SQLite 结算和排空事件实现正向断言，并保留 270 项、正文、顺序、记账和独立路径验证。测试截止用于检测挂死，报告应指明哪个阶段未完成。
- 置信度。高，针对测试不稳定。现有日志不足以将其归为新的产品丢信号。

### [S] D-wake-05 列表结算等待的固定时限缺少 PY 执行依据

- 位置。`routes.rs:275–309,528–536`。行命中过滤后，列表只为所有相关 `WakeWrite` 结算等 10 秒，超时经 `db_error` 成为 503。
- 实证。PY `wake/service.py:525–537` 在投递返回后同步扣账，`wake/store.py:301–309` 同步查询。其 SQLite 五秒 `busy_timeout` 作用于真实库锁，见 `db/database.py:250–261,435–480`。当前 Rust 的 10 秒是在读取端等待已有的目标历史提交及 Wake 账本写，可在相关对象持续正确推进时单独到期。冻结用例跨 32 个等待者并检验过滤及成功后读数，见 `tests.rs:4130–4192`，尚未实测该时限。
- 影响。高负载下，相关收据随后可以成功，合法列表却已得到不确认的 503。保留列表的一致性等待有具体正确性依据，固定的读侧等待上限需要单独举证。
- 建议。按调用取消、服务关闭及真实提交结果结束列表等待。保留端口自身的业务时限和 SQLite 真实锁错误。用跨过既有计时的受控写确认过滤、取消与一致性。
- 置信度。高，针对执行路径和 PY 缺少这条固定策略。实际超时对照未测。

### [N] D-wake-06 跨 B/C 接缝仍有未覆盖的容量与顺序验证

- 位置。`platform/http.rs:60–69,529–539,565–624` 把 Wake create、cancel、list 作为共享 data 请求，从请求读到响应体释放持有许可。`session/owner/mod.rs:703` 的每 SID 32 项 handoff 和 `session/owner/live.rs:1419–1447,1861–1903` 的 Ask 拒绝和 Done 排空仍存在。B 实际组合点在 `platform/gateway.rs:383–407`。
- 实证。72 个请求的冻结控制探针越过旧 Wake 64，但低于共享 HTTP data 480 和连接 512。它从不同会话注册，也没有让单一来源积压 33 个 C handoff。PY `gateway/server.py` 的 Uvicorn 接线没有相应 admission 容量，`wake/service.py:451–476` 的事件监听直接安排任务。PY `gateway/frames.py` 的分片及单帧边界和 `gateway/server.py:669` 的单连接待发字节边界有独立协议证据。
- 影响。三版 30 个场景及四类冻结探针通过，只能证明已覆盖的规模和关闭交错。C 仍能在源 WS 发布 Ask 前以满载拒绝，B 共享限额仍能拒绝 Wake HTTP。此项记录接缝事实，跨 C 已实测的产品阻塞见 D-wake-03。
- 建议。分别由 B/C 移除各自无 PY 依据的接纳策略并保留单连接顺序、C 的 Ask epoch、Done intent 移交与关停排空。合并后在旧共享 HTTP 高频和单 SID 交接边界各做屏障复验。
- 置信度。高，针对路径与常量。未在本树跨这两项上限实测。

## 保留的正确性同步及核对结果

| 不变量 | 必须处理的交错及证据 |
| --- | --- |
| 来源序号、确认和激活线 | `mod.rs:186–221,553–607,966–989`。若序号分配和交接可分开重排，发布者 A 得到较早序号后暂停，B 可先送达。若减去 C 的 `wake_pending` 后还未登记待处理 Done，上游正好检查时会读成已经静息。反过来若该 intent 未及时交接，源会误判仍忙。R1 的同一临界区完成序号、发送和回调，`dispatch.rs:136–149` 读取同一状态，C 的 `live.rs:1982–2048,2247–2256,2306–2315` 提供已确认身份和待处理事实。新登记的 `activated_after` 屏蔽先前已入列的信号。PY `wake/service.py:451–476,478–537` 的单环与 `runtime.py:235–242` 的待输入判据提供对应原子性。 |
| 单触发器的占有及续记账 | `operations.rs:113–164` 原子占用相交键，`dispatch.rs:472–540` 把同一 trigger 从读取 active 过渡到 `in_flight`，随后将 claim 持有到回执和账本结算。若 A 查到剩余一次后在入箱暂停，B 可以再次读到同一 active 值并多送一条。取消可撤销未入箱的请求，已确认写由 `settle_delivery` 记一次，`store.rs:786–827` 保留事务及不确定回执的读回。`session/wake_write.rs:16–40` 提供仅在写入开始后等待的列表协议。PY `wake/service.py:503–537,611–637` 和 `session/manager.py:1724–1727` 以同期入箱和同步记账保护对应事实。 |
| 归档与关闭 | `archive.rs:205–308,449–580` 用每 SID 排他与准备标记保护两端。移走目录前若新登记已通过检查但还未提交，就必须撤销该检查或包进冻结截止线，否则恢复后会留下迟来的登记。若已入箱的历史写仍在途，冻结拒绝的是该 SID 的不确定状态。验证回执重复消费仍只按 `(sid, operation, through)` 结算一次。PY `runtime.py:660–678` 的同步移动及联动取消有相同目标。B `platform/gateway.rs:355–357,824–837` 先停止分发并排空 C，会话确认后 Wake 再关闭损失入口并收取控制、归档和记账结果，最后关闭数据库；`mod.rs:757–784,1152–1177`。`signals.send` 关闭失败时先释放 local 再丢携带 `SignalSequence` 的错误对象，避免其 Drop 重入锁。冻结组件已覆盖已确认及未确认关闭、跨重启归档、失写与丢回执。 |
| 业务值域与内部扫描 | PY `common/utils.py:13,117` 的 SID 128 UTF-8 字节、`wake/service.py:59,528–537,699–707` 的 500 字符错误与 `times` 语义，以及 PY `wake/envelope.py` 的 Done 摘要投影均有依据。计时器 `store.rs:712–728` 的 32 行仅作内部扫描，`dispatch.rs:678–721` 会继续取后页，先排除同目标在途 timer，保持该目标的 `(next_fire_at_ms,id)` 排序。若两条同时到期的 timer 同写一个目标，先后顺序会影响该会话输入次序，PY `wake/store.py:376–394` 与 `scheduler.py:105–117` 明确给出此顺序。测试在前页同目标被阻塞时观察到独立目标完成。 |

## 独立验证记录

| 命令或试验 | 结果 |
| --- | --- |
| `git rev-parse HEAD`、`git diff --name-status a97bd697550c1f79ef5fb9ee933c834252755772..HEAD`、验证设施 `git rev-parse HEAD` | SHA 与作用域相符。 |
| 从冻结快照运行 `CARGO_BUILD_JOBS=2 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0 cargo build --locked --bin wing-gateway` | R0、R1 均退出 0，R1 同时构建 Probe 所需 `wing`。R0 · R1 |
| `cargo test --locked -p wing-gateway --lib services::wake::tests` | R0 71/71。R1 默认 Cargo 两次各 72/74，两个用例单独运行通过，同一测试二进制默认并行另一次 74/74。详见 D-wake-04。R0 · R1 Ask 单测 · R1 loss 单测 |
| `cargo fmt --all --check`、`git diff --check a97bd697550c1f79ef5fb9ee933c834252755772..HEAD`、`python scripts/ci/comment_budget.py`、`cargo clippy --locked -p wing-gateway --all-targets -- -D warnings` | 均退出 0。Clippy 的清单诊断仍列出 `image`、`tracing-appender`、`walkdir`。Clippy |
| `uv sync --locked --offline --no-install-workspace` | 对 PY 和 R1 均退出 0。归档快照初次普通 `uv sync` 缺少 VCS 定版元数据。最终通过冻结脚本的 `PYTHONPATH` 加载各自源码，使用对应锁文件的第三方依赖。 |
| `unshare -Urnp --fork --mount-proc` 内启用 loopback 并执行 `verification/run-stock.sh <py\|r0\|r1> <临时结果目录>` | 三版各 30/30，含重启、HTTP 归档、静息、失败目标和 `wing.db` 为目录。PY · R0 · R1 |
| 同隔离方式执行 `verification/run-wire.sh <py\|r0\|r1> <controls\|payloads\|large_done\|fanout> <临时结果目录>` | 12/12 退出 0。R0 控制屏障 `64×100 + 8×503`，对照独立 POST 503。PY/R1 为 `72×100`、独立 POST 200、最终 73 条落库。2,097,655 字节及 190 层未知字段、第五个慢读列表、1,200,000 字节单行与 68,420,142 字节聚合列表已跨旧边界。614,420 字节源 Done 在 R0 为 `failed/0`，PY/R1 有目标 WS、历史及 `done/1`。第 34 个目标在 PY/R1 越过前 33 个挂起目标，三版最终都恰好 34 次记账。PY · R0 · R1 |
| 附加真网关对照 | 同源异目标、144 个目标和坏行使用临时内联 Probe。具体输入、观测信号、状态和日志见三个阻塞项。 |
| 复算冻结 `coverage-report.log` 中九个 Wake 生产文件 | 3704/4081 行，90.76%，3870/4574 区域，84.61%。这是原始报表复算，未重新插桩。原始报表（`D/wake/coverage-report.log`） |

本轮删除的显式 Wake 资源控制大多已经由冻结差分和对照试验复核。合并前仍需解决同源异目标回执屏障、列表行错误的 HTTP 映射和 C 队列导致的 Wake 漏投，并复验 B 的共享接纳边界。等待器 10 秒和组件五秒断言的验证风险见各条。大结果、图、账本的内存随实际数据增长。结束时产品审查树 `HEAD` 仍为 `c0ec0e879145fd52ac795b13a2a2294b81cd1747`，`git status --porcelain=v1 --untracked-files=all` 输出为空。
