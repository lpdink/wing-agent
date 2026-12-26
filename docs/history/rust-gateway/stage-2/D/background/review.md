> 来源 `T/D/background/review.md`，原件第 1–50 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# D/background 独立正确性审查

- 产品范围 `a97bd697550c1f79ef5fb9ee933c834252755772..939e8fd2906a3470d2fbff49ed9baa58bf08fa8e`，审查树 HEAD 与终点一致。范围为 Services 根及 `services/` 除 `wake/`。以下 Rust 路径以 `crates/wing-gateway/src/` 为根，Python 路径以 `libs/core/wing/` 为根。
- Python 唯一基线 `3969411147d84ad89946a90a1cc1a3e16a94dc95`。独立验证库 `c82e978ba3a796a04766737b79acdfc1d0e1111f`，冻结库工作树干净。

## 阻塞

### [B] 目录回填仍受 Trace 私有行上限和尾行规则约束

`services/ops/catalog.rs:397–425,462–480` 使用 `HistorySource::open_reader`，由 `storage/scan.rs:517–591,763–769` 提供增量 Trace reader。它经 `scan.rs:212–235` 强制 32 MiB 单行，且 live 文件的无换行末条只标记 `partial`。Python 目录使用 `metrics/catalog.py:194–235` 的 `_log_start`，走 `store/file.py:125–151,315–334` 的普通记录迭代。该路径接受末尾无换行的合法 dict，也允许大于 32 MiB 的行。Python 在 `store/history.py:185–228` 对 Trace reader 另行规定了尾行规则和 32 MiB 上限。

最小复现是在无创建元数据和时间前缀的 live SID 中写入唯一一行 `{"ts":"2026-01-02T03:04:05"}`，去掉末尾换行，并设 `last_interaction` 为另一天。也可给同一个合法 dict 加超过 32 MiB 的前导空格再加换行。两种输入在本轮用 Git 基线的 `_log_start`、`_iter_records`、`_iter_prefix` 经内存文件分别实测，均选日志的日期。Rust 前者到 EOF 无记录，后者报 `HistoryTooLarge`，`candidate` 随后选 `meta`，或在无互动时间时缺行；写入的 `meta` 会被 `ON CONFLICT DO NOTHING` 和已存在目录检查长期保留。现有 `catalog_timestamp_follows_more_than_256_pages_of_empty_history_lines` 用了有换行的短记录，只证实已删除总页数上限。D 侧目录应沿普通历史迭代查找首个 dict，复验目录实际落盘的 `created_source` 和时刻。C 接缝可核 `boundary/storage.rs:70,141` 与 `storage/scan.rs:250–323` 已有普通记录流的线长、尾行、真实错误及确认边界。置信度高。

### [B] Trace 把同一保存步中已能成功的证据绑到后续真实失败

`services/memory/trace/worker.rs:397–469` 准备至多 32 段，再由 `trace/store.rs:54–75,154–204,272–286` 在一笔 SQLite 事务里插入所有段、FTS 和游标。若后面的段失败，前面的健康段连同 pending prefix 全部回滚。Python `memory/trace.py:402–459` 先确认 pending prefix，再按段调用 `MemoryService.index_trace`，每次调用通过 `memory/sqlite.py:571–590,598–629,877–899` 各自提交。Python 先成功的段保持可读，失败后重启由 pending prefix 校验并以同坐标去重。Rust R0 存在同类差异，R1 移除每 visit 的 64 KiB 后会将更多健康段绑进同一次失败。

复现可用同一 live SID 的两个短 user 记录，在 `memory_documents` 上加 `BEFORE INSERT` 触发器，只对第二条的 `message_uuid` 执行 `RAISE(ABORT, 'forced')`。等待一次完整 Trace 步后检查首条可检索结果和 `trace_cursors.pending_offset`，关机重启后再次检查，再删除触发器检查补齐且首条 ID 不变。独立内存 SQLite 实测了对应事务边界，逐段提交保留 1 条证据和 pending prefix，合并提交保留 0 条证据和 0 pending。现有真实 BUSY、丢回执、部分提交后关闭和重启测试覆盖结算的其他分支。`accepted_partial_batches_drain_and_remain_idempotent_after_restart` 通过预算跨步形成部分提交，未覆盖同一步中第一条健康、第二条失败。修复需保持同源 fence、每段 FTS 原子性、已接纳写确认及重启去重。置信度高。

### [B] 目录回填分页也成了提交边界，返回失败时可能已改变用量归属

`services/ops/catalog.rs:208–289,311–364` 每个 `ready_chunks(128)` 独立提交。Python `metrics/catalog.py:100–136,151–168` 在读完本轮候选后一次提交，整批 SQLite 写失败本轮就没有目录增量。Rust 的唯一键保证重复插入幂等，仍会让 Usage 在回填中途读取到部分归属，或在后页失败后持续读取部分归属。`decisions.md` 第 15 项已记载该差异，未给出保留部分提交的 Python 依据。

复现可提供 129 个有确认元数据的候选，第一批 128 个顺利插入，用触发器拒绝候选 129 的 INSERT。检查回填返回后目录计数与 `group_by=origin` 对前一批有审计活动的子会话的归属。本轮内存 SQLite 对同一个触发器分别执行 Python 整批事务与 Rust 两页事务，结果为 0 行与 128 行。分页扫描和工作线程隔离可以保留，写入可见性应覆盖一轮回填的事务语义。置信度高。

## 建议与边界缺口

- **[S] 补全 C 的排队、Usage 与 Audit 接缝。** `storage/database/worker.rs:64–90,314–337` 对 `Kind::UsageReads` 同样应用 64 项 `try_send` 和 1 秒队龄拒绝，现有交接只把 1 秒写给 Main。屏障住一个 Usage owner 上执行中的查询，先等另一条入队超过 1 秒再放行，可让后者在执行 SQL 前直接失败；前置排满 64 时可得到另一条直接拒绝。Python `gateway/routes/usage.py:65–75` 用工作线程，`runtime.py:535–550` 只等请求自己的 Audit 前缀，`metrics/store.py:405–426` 和 `db/database.py` 的连接锁与 250 ms SQLite 诊断等锁均无这两种准入拒绝。`services/ops/mod.rs:59–69` 还让 Audit 的丢回执 witness 与 Usage 报告共用读 lane；卡住读 lane 再丢一笔已提交 Audit 的回执，可延迟其结算和后续队列。独立 Audit 写连接及可用的回执核实、Memory/Trace 独立 WAL 读、同库身份和关闭顺序都要在 C/B 合并处一起实测。置信度高。
- **[S] Audit 的整批 5 秒期限须在专用连接接线时退掉资源等待语义。** `services/ops/audit.rs:554–619,630–647,765–773` 把同一 deadline 用于主队列、整批写和所有拆分单条。让一批的第一条 SQLite 语句停满该期限再触发可确认回滚，后续健康事实会在 SQL 开始前被 deadline 拒绝，即使 SQLite 无任何争锁。Python `audit/writer.py:32–49,122–138` 在真实批次回滚后逐条处理，并使用专用连接，每次 SQLite 锁等待和 `flush` 的 5 秒分别生效。交接已提到 `WRITE_SLICE` 和 write deadline，复验应包括这个回滚后健康行的结果、CPU/排队时间和真实 SQLite BUSY 的差别。`ops/routes.rs:188–200` 的 5 秒 SQL 查询 deadline 另按 mission 的既有业务超时条目保留，Python 对应路径没有总 SQL 截止。置信度高。
- **[S] Trace 的 512 KiB / 32 行、每格式 4 和 256 KiB 应各有生产屏障断言。** `trace/worker.rs:245–252,564–578` 在读取前拿格式位，按四次 128 KiB 请求合计字节并递减剩余行数。`trace/store.rs:25–39,291–324` 按 `content.len()` 原子扣减 UTF-8 字节，本轮用基线的 `HistoryReader` 和 `_SaveBudget` 在内存实测了 512 KiB、32 行、256 KiB 以及大 workspace 与预算无关。Rust 现有格式测试直接占用 4 个 gzip permit，只断言两条未写出，尚未观察四个真实 gzip reader 正在读时第五个没有首次 `read`、plain 可继续、释放一个后正好有一条可进。`trace/mod.rs:284–308,610–612,714–716` 会在前一轮 visit 挂起时分发新一轮，两轮的 visit 持有各自预算。可把两个约 250 KB 的内容批分别卡在相邻轮次的读取里，在后一轮同时释放，核对是否为两笔各自允许的额度，以及活跃来源的进度顺序。Python `memory/trace.py:171–174,209–237,425–439` 前轮未结算时跳过 tick，先访问 active 并轮换已经消耗预算的 active；R1 仍需验证在保持独立 I/O 进度时，该交错怎样维持预算及公平。现有 `State::step` 回归会排空该轮，无法触及这条生产时序。C 改历史读接口后复验同一组输入。置信度中高。
- **[S] 把查询中途取消与读 lane 恢复放在同一条生产用例。** `services/ops/tests.rs:1534–1575` 用真实路由过旧的 4 额度，第五个 Future 到 Audit 前缀栅栏，前四个随即丢弃。`tests.rs:1823–1859` 止于测试数据库调用屏障；`:1941–1964` 在同一 SQLite 连接验证了 progress handler 的 deadline 中断和清除。`verification/gateway_http.py:205–233` 则在已收到响应头后断开，覆盖发送阶段。结合 `services/ops/routes.rs:175–205`、`ops/usage.rs:418–448` 和 C owner，可在实际 `/api/usage` 聚合 SQL 的已进入屏障处断开连接，观察在途中断、随后请求正确读到全部 Audit 数据和同一 lane 正常重用。Memory 也可用 `memory/sql.rs:609–623` 的在途 SQL 触发，验证下一次读取无陈旧 handler。Python `metrics/store.py:405–426` 在工作线程执行同步读，`memory/sqlite.py:694–715` shield 已派发任务，两者都要求连接仍可用和已接受的写继续结算。置信度高。
- **[S] Dream 跨旧门槛的证据强度。** `services/dream/tests.rs:1481–1516` 在 worker 启动前登记 256 个候选和第 257 个，再取消前 256 个；最后一个在真实 Dream 任务的 snapshot 失败后发可见 notice，证实准入。`:2153–2259` 按到达信号卡住 8 个已经 detach 的 cache 调用，屏障在 ledger 装饰器入口，释放后第九条走真 ledger，断言 verdict、expected=18 和实际 2 行。这个证据定位 Dream 自己的 8，provider 的额度和真正独立未结算交易仍等 D-provider 的接缝实测。建议用第 257 个有效 snapshot 得到实际空结果或持久化 note，并在全局 Dream slot 的首个生成被屏障时检查没有第二个 provider 启动。Python `agent/dream.py:59–109,234–278` 的不变量是每 agent 的候选已登记、全局执行及取消 transport 退出前仍只有一位。置信度高。
- **[N] 覆盖率文件应按实际取样路径标注。** `verification/coverage.sh:21–33` 生成的 `coverage-services.log` 与 `coverage-gateway.log` 当前逐字相同，两个 `TOTAL` 都是整个日志口径。按两份原始数据的路径重算，D/background 27 个有可执行区域的业务文件，行覆盖 7968/8526（93.46%），区域覆盖 8598/9532（90.20%）。清单第 28 个文件 `memory/schema_sql.rs` 是 SQL 常量。全库记录行覆盖 92.17%、区域 88.04%，全库测试有 1 个 C owner 权限断言失败。可复现统计见下文。置信度高。

## 通过的检查

- Dream 256 个候选和 8 个 cache observation 的准入删除无原有正确性依赖。`dream/schedule.rs:152–185,197–227,380–443,457–477,526–565` 保留同会话 Ticket、按 ID 清理、release/rewind fence 和写结算。取消旧 Ticket 后，旧 Job 的 Drop 不会清掉新 Ticket。`dream/mod.rs:168–205` 在关机先收任务，再 close/wait cache tracker。PY `agent/dream.py:59–109,168–211,234–278,356–408` 支持全局单执行位与会话失效检查。现有 `release_reservation_and_rewind_settle_against_dream_admission`、取消后 transport 真退出和慢写结算用例均通过。真 WS 两版均核六轮主调用、接受事件先于本轮完成、Dream started/done/notice 顺序、重启保有同 ID 的 Dream 记录，以及 Usage 中各六条用户/LLM 计数。
- Memory 去掉 Body 8 / 2 MiB 及业务入口 32。`memory/mod.rs:304–315,390–418,516–525` 的初始化、准入与关机同步各保护 schema 单次准备、登记与 close 的原子边界、Trace 的关闭结算，依据是 PY `memory/sqlite.py:704–737,777–785` 的同步进件登记和 pending drain。正向接口测试以 33 个请求前置未释放时走到 DB port 打穿业务 gate。HTTP 脚本按 TCP 对端端口确认 8 路请求正在读体，再打穿额度，并用真 SQLite 触发器和重启数据校验确认失败及持久化。真实写 BUSY、丢确认和查询取消的现有单测分开验证。
- Audit 4096 包含在途、128 批和 50 ms、Usage flush 5 秒均有 `audit/writer.py:15–18,66–120` 执行依据。移除 16 KiB fact 容量与指标 256 字节标签限制无事务依赖，`ops/tests.rs:472–508` 经真实 Audit 写和 SQLite 回读逐字核对 18 KB 文本，同时验证指标输出。`telemetry/registry.py:153–171,198–218` 支持 512 series 和原始合法 UTF-8 值。Usage 长响应的完整聚合及编码、取消读体、Metrics 运行/Setup 第三个请求进入 collector 和 EIO 均有生产网关证据。
- Trace 已移除 128 waiting 高水位、12 visit 和单独的关闭工位，以及估算绑定和工具元数据额度。等待每轮 64、发现页 16、按格式 reader 4 和真实 4096 工具结果行/32 Mi 字符有 `memory/trace.py:31–36,209–237,288–350` 及 `memory/trace_projection.py:149–178` 依据。13 路用例穿过生产调度/visit 到 HistorySource 装饰器，释放再走真实存储，另以实际查询得到 13 条；该对照证明 D 侧 visit 门槛，无法单凭屏障证明 C 的物理打开并发。现有 prefix 替换、损坏归档、真实锁、失败结算及重启去重用例通过。日志的 B 队列与行截断已有交接，需按 `common/logger.py` 的 4096 记录 FIFO、64 条严重级预留和真实 sink 错误复验。

## 结论与验证

**需返修。** 阻塞为目录仍借用 Trace 私有限制及尾行规则，Trace 真实失败时丢掉本应保留的健康证据，以及目录回填失败时暴露部分提交。C/B/D-provider 接缝和在途取消、同轮 Trace 预算的确定性记录仍待收口。

- 独立执行 `git rev-parse HEAD`、`git diff --check a97bd697550c1f79ef5fb9ee933c834252755772..939e8fd2906a3470d2fbff49ed9baa58bf08fa8e`、改动 Rust 文件的 `rustfmt --check --edition 2024 --config skip_children=true`、`python3 -B scripts/ci/comment_budget.py`，全部通过。冻结库以 `git -C verification log -1`、`git -C verification diff --exit-code HEAD` 和 `git --no-optional-locks status --porcelain` 验证，逐个脚本 `bash -n` 及 Python `ast.parse` 通过。
- 独立执行 `python3 -B` 以 `git show <PY>:libs/core/wing/<path>` 读取并执行真实 `store/history.py`、`store/file.py` 的 `_iter_records` / `_iter_prefix`、`metrics/catalog.py` 的 `_log_start`、`memory/trace.py` 的 `_SaveBudget`。使用 `io.BytesIO` 分别验证目录两个输入、Trace 的 512 KiB/32 行及 256 KiB 内容额度。另用 `sqlite3.connect(':memory:')` 与指定拒绝触发器对照逐段/批量及整轮/分页事务，得到上述持久结果。对 Rust 的相关结果为代码路径推导和 SQLite 对照。
- 核读执行者原始 `r0-replay-test.log`、`r1-test.log` 和两版 `*-http.log`、`*-setup-http.log`、`*-ws.log` 及对应网关日志。冻结 `r0-replay.sh` 的四个负对照均在预期阶段失败，R0 原服务套件 182 通过，R1 `cargo test --locked -p wing-gateway services:: -- --test-threads 8` 185 通过。运行和 Setup Metrics 屏障、真实失败、Memory 17 个 durable note、长 Usage R0 503→R1 200、WS 顺序和冷启动读回均有对应断言。首次 R0 setup 获取数据锁失败记录另存，成功证据对应 `r0-setup-gateway-ok.log`。
- 核读 `cargo build --locked --bin wing-gateway`、`cargo clippy --locked -p wing-gateway --all-targets -- -D warnings` 记录，退出码均为 0，Clippy 输出 4 项 Cargo 未用依赖警告。`coverage-test.log` 为 944 通过、1 失败，失败项 `session::owner::tests::real::native_metadata_permission_fault_allows_reclaim`。用 `cmp -s coverage-services.log coverage-gateway.log` 确认报告相同，再用 `awk` 按 `crates/wing-gateway/src/services/` 路径排除 `wake/`、测试和 `unicode15.rs` 后汇总第 2/3、8/9 列，得到本域上述覆盖率。网关运行和 Cargo 重放会写入临时运行数据或证据，本轮按只读约束核验原始记录。
- **整体置信度高。** 目录与事务复现有实际 Python 或 SQLite 对照。跨域运行结果和 Trace 并发预算时序仍依赖后续生产屏障验证。
