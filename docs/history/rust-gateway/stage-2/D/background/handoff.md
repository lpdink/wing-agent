> 来源 `T/D/background/handoff.md`，原件第 1–41 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D/background 交付与接线

本域产品写区 `crates/wing-gateway/src/services/` 除 `wake/`。命令和记录都在同目录材料中。行为裁决见 `decisions.md`。以下边界需专职 〔执行身份〕 在真实合并树核对。

- 在 C 存储侧，`storage::database::worker` 在 R0 对 main、usage read、memory 三 lane 使用 64 项 `try_send`，还对 Main 排队实行 1 秒上限。`Memory::execute` 与 `trace::Store` 都接 `Storage.memory_db`，因此移除本域 32 项 gate 之后，旧 C 上限仍能让其返回 503。Python writer 单线程一次一事务，队列无界；Memory 查阅及游标读取各自 WAL `mode=ro` 快照。因此建议以存储归属提供独立 read 路径，保持 schema 初始化栅栏、单写 WAL、同一 bundle DB 路径、读事务中列/FTS/可见性一致、取消和 drain/reopen。复验至少包含 Memory 慢 writer 与并行独立读，>64 个前置 DB 待处理请求，后续健康请求进入业务并算清落盘。
- 在 C/B Audit 接线中，R0 `platform/gateway.rs` 以 `storage.db` 和 `storage.usage_reads` 构建 Ops。为保持 Python `AuditWriter` 专有连接和 SQLite 真实 busy 语义，actor 的 4096 FIFO 与提交回执应继续只有一个写者，同时给同一 canonical `wing.db` 提供独立 audit writer 连接。`Ops::matches_dependencies` 目前等同校验 main writer 指针，`verify_usage_reads` 校验同一 WAL 路径及只读连接，接线时保持这个身份验证的效果。审计事务恢复可验证不确定提交及 rollback，由 C + 专职 〔执行身份〕 在真合并对齐连接归属后复核 `WRITE_SLICE` 和写 deadline，不能在存在共享 main writer 时简单用 5 秒阻塞整个 lane。Audit 4096 满行为、落盘失败可见和 flush 5 秒须照 PY。
- 在 C 的 Trace 历史路径上，`HistorySource::sessions/open_reader/read` 走 `storage/scan.rs` `Jobs`。R0 `storage/executor.rs` 的运行 8、后台 2、准入 64、reader 64、历史聚合字节 semaphore 并非 Trace 自己按格式 4 个 reader 或真实单行 32MiB。检查 C 合并后读取逐步推进、已确认前缀及取消后同一未取回批约束。Trace 现在用最多四个 128KiB 的读取调用获得合计 512KiB、至多 32 行，以适配 R0 `scan::STEP`。维护、归档、spill 和 terminal 的边界操作同样由 C 或 D-terminal 控制。
- 在 B 日志路径上，`platform/logging.rs` 的文件队列 1024、stderr 32、每输出 64KiB truncation 属 B。Python `common/logger.py` 单一 4096 条记录 FIFO 同时发给两个 sink，给 WARNING 预留 64，队列回落半载时汇报丢失，close 排空，按日 append 且留 7 天。D 移除了日志上下文 ID 的 256 字符截断与长指标标签截断，真输出是否完整仍需 B 去掉 64KiB 行截断后打穿两个 sink。
- 在 D-provider 路径上，`provider/ledger.rs::Ledger::work_slot`、内部行/元数据限制和写者锁属于 provider。Dream 已去掉自己的 8 份观测上限，维护跟踪和同会话数据一致需依赖 ledger。观察整合后第九个缓存观测能到真实库，早先取消事务结算仍有跟踪。
- 在 B 运维 HTTP 上，Memory 子路由禁用了 Axum extractor 隐式 2MiB 上限。B 合并后复跑 `gateway_http.py` 确认公共网关层未施加总请求配额或把大合法空白 JSON 拒绝。`/api/usage` 对宽日期窗口整体编码，符合 Python，实际内存随完整 JSON 变化。Rust 已有 SQL 查询五秒业务 deadline 按 mission 保留，Python 同路只显式限制诊断 SQLite 等锁 250ms 和审计 flush 五秒，见决策 8。

产品提交 `939e8fd2906a3470d2fbff49ed9baa58bf08fa8e`。验证设施独立 Git 提交 `c82e978ba3a796a04766737b79acdfc1d0e1111f`，复跑命令在 `verification/README.md`。R0 原服务套件 182 个通过，R1 `cargo test --locked -p wing-gateway services:: -- --test-threads 8` 185 个通过，R0 跨旧阈值补充负对照 4 个按预期失败，见 `r0-replay-test.log`。`r{0,1}-http.log`、`r{0,1}-setup-http.log`、`r{0,1}-ws.log` 中保留负载、响应、结算和重启结果。格式、注释和 git diff 检查已通过。

独立审查补充跨区验收。`storage/database/worker.rs` 的 1 秒队龄拒绝同时覆盖 Main 与 UsageReads。应在真实 Usage owner 中卡住运行中的查询，分别跨 1 秒/64 个队列项，确认后续没有在进入 SQL 前被拒绝并验证同一连接重用。R0 Audit 的回执核实与 Usage 共用一条读 lane。应在 Usage 停住后丢失已提交 Audit 的回执，验证专用或独立回执读可推进。另将首个审计批次的真实数据库执行挡满五秒，再通过可确认 rollback 使其拆行，验证后续健康事实仍能提交。Python 对诊断语句和 Audit 专用连接分别使用真实 SQLite 锁等待，审计 flush 五秒只属于读栅栏。接入专用连接时要去掉共享主队列/整批 deadline 产生的非 SQLite 失败，同时保留已接受事实的回执正确性和真实 BUSY。

## 审查处置

审查 SID `〔会话标识〕`，核验提交 `939e8fd2906a3470d2fbff49ed9baa58bf08fa8e`，详见 `review.md`。

- **B 目录首条普通记录**。目录通过现有 `SessionStore::open_log` 与 `HistoryLog::records` 找首个合法 dict。生产从已确认枚举中核对 live 句柄和 generation，免改 B/C API。`catalog_uses_ordinary_history_beyond_trace_limits_and_at_unterminated_eof` 直接核对真实数据库创建时刻，跨 32769 空行、32 MiB 合法历史行与无换行尾行。
- **B 目录整轮事务**。在数据库事务外取证并按 ID 去重，整轮一次提交。真实后置 SQLite trigger 拒绝第 129 条，账本保持 0 增量，公开 Usage 所用的按 origin 聚合不改变，撤销触发器后 129 条完整提交并更新归属。
- **B Trace 段失败**。先确认 pending prefix，然后按段提交行和 FTS，最后才推进批游标。后段真实 SQLite 失败保留已确认健康段和 pending prefix，重启只补后段且保留原 ID。丢确认时读取准确的预期行/游标恢复，关闭等待已接受的工作并显式返回无法结算的失败。
- **S Trace 预算**。连续目录扫描可前进，有尚未结算 visit 的相邻 tick 共享原轮次内容额度。生产 reader 屏障验证 512 KiB/32 行、4 个 gzip reader 阻塞第五个而 plain 前进，以及相邻 tick 250KiB 级来源的总保存字节。仅保留 Python 原有内容预算和格式工位。
- **S 查询中途断开**。真 TCP 进入实际 usage SQLite reader 的 `audit_user_message` 查询时截住 SQL，关闭客户端后观察 token 及 SQL 结果均取消，释放后另一条请求经过同一原有生产读连接，Usage totals 完整。
- **S Dream 第 257 个**。首个 provider transport 实际挂住，队列通知证明第 257 个已排到全局 slot 边。认证前没有第二个 provider 执行，确认首个 transport 已退出后，最后一个调用实际保存可查询笔记。第九次 cache ledger 真实 verdict 和落盘原回归继续通过。
- **S 跨区两项**。在上文补上 UsageReads 的 1 秒年龄拒绝、Audit witness 同只读 lane、整批 5 秒与真实 SQLite BUSY 的最小复现，以及合并后的走查。C/B 独占连接和平台代码接线由专职 〔执行身份〕 实施。
- **N 覆盖率**。设施修为按产品文件精确汇总服务覆盖，保留全库独立报告。隔离 runner 移除 DAC override/read search 以复验 C 域的真实文件权限断言。

返修提交 `98293b22e7a424ec1fb3b305b4bc5e896d21d02a`，冻结验证设施 `2c800455ffd4e2103efc61082daf8cc541c19f5f`。目录后台入口的参数改为普通 `SessionStore`，调用点均在本域；B 的 `CatalogSource` 绑定契约保持现有形状。Gateway 公共端点和磁盘 schema 无新增字段或迁移。额外 manifest 警告仍由跨域归属核对，`tokio-stream` 仍被 B/C 单测引用。

最终 SHA 的 `return-tests.log` 记录 191 个服务测试通过，含真 TCP 查询取消、真实 SQLite 段失败与整轮目录回滚、真实 gzip 上限、跨 tick 内容额度、合格的第 257 个 Dream 候选。最终真实网络证据在 `return-background-http.log`、`return-http.log`、`return-setup-http.log`、`return-r{0,1}-ws.log`。R0 对比负用例 `r0-background-http.log` 观测目录永久回退为 `('meta', '2026-02-01T01:00:00')`。公共返修 HTTP 用例观测首段落盘后的后段失败，关机实查只剩健康段和待核前缀，拔掉故障后重启只补一段。

最终验收全部完成。`return-build.log`、`return-clippy.log`、`return-fmt.log`、`return-comment-budget.log`、`return-diff-check.log` 均通过，Clippy 仍报告 Cargo 的四条未使用依赖警告。`final-coverage-test.log` 951 个库测试全部通过，含此前 C 权限断言。`final-coverage-services.log` 的本域行为文件 27 个，行 8024/8597（93.33%），区域 8664/9624（90.02%）。`final-coverage-gateway.log` 工程库口径行覆盖 92.15%，区域覆盖 88.02%。最终验证库 `2c800455ffd4e2103efc61082daf8cc541c19f5f`。临时运行环境已退出，产品和验证库均干净。

## 组级双审后的 D/background 返修

审查起点 `b601787adb3258bf5029fb66f7e43a089d69e12d`，本域终点 `0dbfe2295a4d7a148b490cfcd3907addd0afbc69`。正 B9、S4 和架 B6 的本域处置、实证及合并时需改的每个参数/调用见 `group-fixes.md`。Audit 按现有 DB owner 真实 SQLite 事务执行，已移除人工整批写期限和共享切片；保留 5 秒读端 flush、未知提交的见证、FIFO、原事务及关停。两轮实际饱和/半载恢复分别报告 2/3 条掉量。

当前独立 D 继承的旧 C Main 可在 SQL 前以队龄使写失败。C `32d2b78d` 删除该拒绝并已提供 `Storage.memory_reads`，34 路独立快照用例已重跑；本提交不接缺字段的旧 Storage。专用 Audit writer/witness 仍需 C/B 实合，保持同一 canonical WAL、真实锁等待和同一生命周期。实合后应同时复用真实 Main 卡住、Usage 的读者卡住、已提交回执丢失和 Memory writer 持锁的屏障，避免重复拒绝或错误归类。无新 reviewer。

组级验收在返修终点通过标准构建、Clippy、fmt、diff、注释检查、56 Ops 和 4 二进制测试，以及四套隔离 HTTP/WS。插桩本域 93.39% 行、90.07% 区域。全库 985 过、3 败，三项均在已审基线复现，见 `group-full-tests.log` 与 `group-reviewed-gates.log`。`group-stock-boundaries.log` 的两个真 DB 探针分别证明旧共享 Main 的队龄拒绝，以及 Usage 读 lane 卡住见证时可出现公开 503、放行后恢复一次且无重放。C 专用 Memory 快照在 `group-c-read.log` 通过。最终处置与接线清单见 `group-fixes.md`。
