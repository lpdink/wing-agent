> 来源 `T/C/history/handoff.md`，原件第 1–91 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# C history 交接

工作树 `〔本地路径〕`。基线 R0 `a97bd697550c1f79ef5fb9ee933c834252755772`，PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`。独立受审提交 `309ca2c3228ebd34c20f8c462f3bf2ff50ec7694`。最终 SHA 和实测结果见本报告末尾。逐机制证据在 `decisions.md`，审查及投递收据在 `review.md`、`review-receipt.json`、`review-info.json`、`review-wait-1.json`。

## 复验

在本工作树执行。`isolated.sh` 使用独占的 HOME/WING_HOME/TMPDIR/CARGO_HOME，通过 `unshare` 建 PID/network/mount/user namespace，启动私有 loopback，清除 WING 会话身份并移除有效 DAC 绕过能力，采用 `CARGO_BUILD_JOBS=2`、dev/test debug 0、关闭 incremental。网关夹具用临时文件和回环动态端口。单审编排在独立树使用原环境。

```text
T=T/C/history
"$T/isolated.sh" cargo build --locked --bin wing-gateway
"$T/isolated.sh" cargo test --locked -p wing-gateway -- --test-threads=4
"$T/isolated.sh" cargo test --locked -p wing-gateway session::owner:: -- --test-threads=4
"$T/isolated.sh" cargo fmt --check
"$T/isolated.sh" cargo clippy --locked -p wing-gateway --all-targets -- -D warnings
git diff --check a97bd697550c1f79ef5fb9ee933c834252755772..HEAD
python3 scripts/ci/comment_budget.py
```

- R0 首次 owner 测试 `r0-owner.log` 的权限夹具失败源于命名空间的 DAC 能力，后续隔离脚本去掉 `dac_override`、`dac_read_search`。首次 Cargo 使用了安装时自定义的共享构建缓存。之后以独占 CARGO_HOME 重新构建 R0 和 R1，兼容的外部依赖缓存先复制至本步骤目录，独占产物在 `cargo/targets`。
- 同输入 R0 复制由 `git archive` 从 R0 生成，仅用本步骤 `r0-src` 的测试代码加强断言。`r0-positive-build.log` 定位 libtest。执行 `isolated.sh <libtest> <过滤串> --nocapture`，过滤串与日志 `r0-cold_open_allows_a_fifth.log`、`r0-fork_allows_a_fifth.log`、`r0-ninth_aside_completes.log`、`r0-owner_lists_return_complete.log`、`r0-session_projection_preserves_escaped.log` 对应。前三项经真实 TCP HTTP 返回 503，后二项在 owner 层达旧阈值，均为预期负对照。另有 `r0-refresh-aggregate.log` 检查两个 50 MiB 刷新存活时的第三次预留。R1 真 WS 重放和实时大事件分片测试 `composed_session_long_json_events_preserve_live_order_and_other_sessions` 对照 `sync_session → session_init → context_stats`、大刷新及下一轮完成。
- `final-test.log` 是单包常规测试全量原始日志，`final-owner.log` 是最终 SHA 的 owner 单包定向回归（143/143）。`coverage-final/test.log` 是修订后的插桩测试。`r1-test-first-run.log`、`r1-test.log` 和 `coverage/test.log` 保存受审版及更早的失败，包含错用列表过滤夹具、缺少故障分类后续模型脚本以及 storage 超时。R0 storage 独立重放在 `r0-storage-move.log`。
- `fork_copies_a_large_physical_prefix_and_preserves_the_active_chain` 是真正的 **fallback**。`operations/tests.rs` 的 `Fixture::sessions()` 经 `sessions_with_store` 调 `owner::new`，`Core.native=None`，从真实 FileStore 拷贝约 72 MiB 的 9 行和活动行，逐行断言内容和重开。`native_fork_streams_long_physical_history` 是另一个真正的 staged 用例。

## 合流接线和边界

| 归属 | 文件和接口 | 可达证据 |
|---|---|---|
| B | `session/http/budget.rs` 删除仅有 owner 使用者的 `MAX_PROJECTION_SOURCE_BYTES`。同时由 B 核准 `MAX_SNAPSHOT_BYTES`、`MAX_HTTP_HISTORY_BYTES`、`MAX_WS_EVENT_BYTES`、`MAX_RESIDENT_EVENT_BYTES` 和 `check_replay_event` 扫描，更新 `session/http/routes.rs`、`session/http/wire.rs` 与 `platform/ws/wire.rs` 的编码和 writer 接线 | owner 合成 14 × 1 MiB NUL 的 GET/initial replay 完整，JSON 大于 64 MiB、源估算大于 160 MiB。独立 HTTP/WS 仍会在 B 的输出计量/逻辑事件上限层拒绝。保留 PY `frames.py` 8 MiB 软分片及 16 MiB 帧硬限和 `server.py` 每连接 128 MiB 已编码待发字节原语义。 |
| C entry | `session/owner/live.rs` `State::snapshot_overflow`、`snapshot_bytes`、`Publication::{measure,size}`、`Refresh`，`projection.rs` `Snapshot::capture_replay`，`stream.rs` `Hub`；`mod.rs` Core/每 SID 准入及 shutdown | 现有 State 的截断仍需明确报错，Entry 收口删除 `snapshot_overflow` 同步拆消费者条件。Live refresh 约 50 MiB 会被 `.snapshot_bytes(true)` 的 2×估算和 stream 单项 96 MiB 在物化前拒绝。新的 `rewind=current` 先在 State 锁内按顺序发三个延迟标记，直接对拥有筛选权的旧 Hub 入队。Stream lifecycle、绑定 activation、持久 UUID 去重不变。现有 `Core::stop_sessions().buffer_unordered(16)` 与 Core/Gate 入口槽位也由 entry 核准。 |
| C storage | `storage/session/fork.rs` `Store::begin_fork`、`storage/session.rs` `forks`、`storage/executor.rs` 请求/reader 等额，`storage/scan.rs` `MAX_LINE`，`storage/session/movement.rs` move receipt | 16 stage 和 storage executor 可独立失败。owner 33 MiB 合成行可完整规划，32 MiB FileStore 行限制先于 owner。首次 1 MiB 标题走归档时 storage 1 MiB move receipt 拒绝，现 72 × 256 KiB 同输入通过 owner 16 MiB 聚合并保持单 receipt 在旧界内。`resolve_and_history_open_are_stable_during_archive_moves` 基线对照见原日志。 |
| C agent | `agent/history.rs` 128 MiB/131,072 活跃历史、2,000,000 扫描索引行、256 MiB 活跃重放与 fallback，`agent/aside.rs` 64 工位和请求限制 | `rewind_at_real_agent_history_limit_does_not_write_or_break_cold_resume` 证明在下游独立门阻断时 owner 仍不提交。合流时由 agent 将只断言旧产品配额的测试同步转为正向，保留确认活跃链和冷恢复断言。本树 `native.rs` 改动仅删除 owner sparse refill 接线和不再有读取者的旧 revision 记账。 |
| D | Provider sender 及配置默认由 D 核对。本步骤经 `AgentFactory::aside` 走原调用接口 | owner 第九 Aside 在前八个仍挂起时 HTTP 完成，真实 Agent 和 provider 的独立限制无改动。 |

## 审查处置

- B1 保留真实 JSONL fsync `EIO` 注入，按 PY 明确回滚分支验证原 `asking` RID 错误收口及 `heavy` 自动进入新轮。检查 physical JSONL、每个 RID 的终帧、唯一接受、无不确定标记和冷重放。既有 `done` fsync/Wake 检查继续执行。
- B2 按单 SID 状态锁发布 `rewind=current` 三种延迟刷新，消除四次 revision 重验和剩余的只写 revision。`HistoryCut` 保存确认行和被拒根的版本，物化仍从捕获时的可见性读取。回归在四条 live delta 均到达之后再消费队列，检查三条刷新在前、cut 内容完整以及四条 delta 各自有序。
- B3 进入 B 合流交接。已移除本批唯一的源码使用者。常量声明属于 `session/http/budget.rs`，本独占树按用户文件边界仅登记单行删除。严格 Clippy 的跨域结果在末尾单独记账。
- S1 两份 50 MiB 帧保活使 R0 第三次 96 MiB 预留失败，同输入 R1 三份都完整。真订阅流用双订阅者与大事件分片回归补充交付、后续事件和断开。
- S2 增加 native staged 交错测试。在同 SID writer 锁期间等待 writer 的 fork 可取消。两个真实 reader 都捕获后才提交后一批，child 持久化严格为旧切点。真实 fsync 用例同时验证等待同 SID writer 的 fork 不会抢先发布。17 MiB draft、33 MiB 单条、拓扑字节、行数、媒体数与 fallback copy 逐项分开。
- S3 恢复 `uuid "…" not found` HTTP 400 详情并用真实 TCP 路由回归。
- S4 两个真实会话订阅共享延迟 refresh，各只看到一次确认事实及后继 delta。一个订阅者释放后另一端仍能完整物化后续刷新。只有 `sync_session` 和 `session_history_refreshed` 更新过滤水位。

## 交付证据

交付 `74564586d716e49aca8d6611b11260298dbf6608`。`b0c86c1212d391f742bad0ccdf90171caf6c3343` 闭合审查后的产品变更，最后一笔只增加 50,001 个 branch targets 的旧 16 MiB 阈值回归。工作树干净。有效证据使用这两个提交，初版日志留作原失败复现。

| 命令或样本 | 原始证据与结果 |
|---|---|
| `cargo build --locked --bin wing-gateway`、`cargo fmt --check`、`git diff --check R0..HEAD`、注释预算 | `final-build.log`、`final-fmt.log`、`final-diff.log`、`final-comments.log`。构建和格式通过，注释 0 违规。 |
| 锁定全包常规和入口进程测试 | `final-test.log` 中 945/947 库测试通过，首次全包失败为 `config::fleet::tests::reconciles_refreshes_rolls_back_and_cancels_each_host` 和 `tools::terminal::tests::runtime_scope_keeps_real_instance_lock_until_tools_settle`。`final-bin.log` 入口 4/4。上述两项在 R0 和 R1 分别独立定向均通过。原始证据另见 `r0-config-fleet.log`、`final-config-fleet.log`、`r0-terminal-scope.log`、`final-terminal-scope.log`。 |
| 覆盖率 | `coverage-final/test.log` 库 946/947，唯一失败 `storage::tests::resolve_and_history_open_are_stable_during_archive_moves` 超时，R0 独立同项 `r0-storage-move.log` 也超时。`coverage-final/bin.log` 入口 4/4。按生产 ELF 与 RLIB 空 profile LCOV 的源行并集作分母，实际 unit/bin profile 作分子，整包 **58,115/62,858，92.4544%**；`session/owner` **9,424/10,304，91.4596%**。该次插桩使用 `b0c86c12` 的生产代码，`74564586` 只加测试，另以同输入 R0/R1 定向确认。`coverage-final/result.json` 附逐文件映射。 |
| 严格 Clippy | `final-clippy.log` 退出 101，唯一错误 B 的 `session/http/budget.rs:11` 未使用声明。`final-clippy-owner.log` 仅将 `dead_code` 降为审计告警后退出 0，另显示原有的 clap 派生和 manifest 告警。严格门禁合流仍待 B 清理声明。 |
| 完整 owner 回归及独立真实故障 | `final-owner.log` 143/143，另有 `final-native_session_lifecycle_uses_storage.log`、`final-integrated_owner_uses_tracked_storage.log`、`final-refresh_keeps_streaming_delta.log`、`final-shared_refresh_deduplicates.log` 四个定向通过。 |
| 跨旧阈值新补测 | `r0-branches.log` 和 `final-branches.log` 用相同的 50,000 条 Unicode 内容，R0 触发 branch budget，R1 完整返回 50,001 个目标。`r0-refresh-aggregate.log` 第三帧被拒，`r0-rewind-four-revisions.log` 四次更新触发原 409。 |

覆盖复算命令在本树执行。`$unit`、`$bin_test` 取对应 instrumentation libtest 日志路径，`$production_rlib` 取 `coverage-final/build.log` 同次构建产生的 production RLIB，`target/debug/wing-gateway` 是本次 instrumentation ELF。

```text
llvm-profdata merge -sparse "$C"/*.profraw -o "$C/merged.profdata"
llvm-cov export --empty-profile --format=lcov target/debug/wing-gateway --object "$production_rlib" > "$C/production.lcov"
llvm-cov export --format=lcov --instr-profile "$C/merged.profdata" "$unit" --object "$bin_test" > "$C/collected.lcov"
python3 "$C/score.py" "$C/production.lcov" "$C/collected.lcov"
```

## 整组 S1 唯一返修

从干净 `74564586` fast-forward 至实际受审 `4d9534c2b315c00529343730eea2c127db4f4007`。交付 `866bd0a3269b8f93c5dd8f84ce02dd8cd648f38f`。本轮未再派发审查，未改 `live.rs` 或 `stream.rs`。

- **长链锁。** `history/topology.rs:176` 每次在索引锁内查定节点，只借用确认文档。State→索引的发布/切点顺序仍可原子捕获。状态发布不必等旧的整链遍历。物理行和拒绝版本不回退，追加或事后拒绝祖先时旧切面仍独立。`last_result` 的全索引恢复在 `Core::open` 的尚未登记 owner 上执行。遇到明确拒绝 tip 的修复路径 `latest_visible_tip` 仍在 State 内执行，属于可见 tip 的原子修复；本轮的门闩覆盖普通投影、切点、append 与 fork。
- **fork 可见性和发布。** 源 gate 和 writer 只用于捕获确认版本、元数据、同代的两个 reader 与 compaction guard。index pass 逐条按已捕获 ordinal、UUID、根版本取可见性。转换期间释放源 gate，重新进入发布时核对同一个 live owner、写闸/设置闸及 native 物理事实。native staging 拥有私有预约，最终重获锁按源 SID → child SID。已开始的 staged append 等真正结果后才能 discard。fallback 在复核源后才开始认领。真实 native 回归区分 17 MiB 旧切面 draft、同 SID 追加、取消和 release/resume 产生的新 owner。
- **执行归属。** `projection.rs:641` 的 OS 线程只在实际工作提交时尝试创建。没有工位表、固定位数或逻辑容量拒绝。读取线程可以合作停在下一条可取消 record，写入路径保留 ACK 和真实错误。`fork.rs:46,97,351` 的验证、message 转换、remap 和迭代计量在独立执行线程上，两个 pass 各用一线程。`Handle::block_on` 只由这些线程驱动异步存储。实际存储写、间隔 flush 和最终发布保持原接口/顺序。`Core::project` 及 append 准备也离开 Tokio 默认池。线程数按实际并发需求变化，实际 OS 线程创建失败仍返回错误。单条大对象的同步转换已开始时，合作取消在下一个检查点生效。
- **依赖接缝。** 默认 Tokio 1.54.1 仍有 512 blocking workers。`session/owner/stream.rs:87` 的复制及 `live.rs:1078` 的同步 EventSink `block_in_place`/join 由 entry 负责，在 B 合流轻量执行分流时需保留 FIFO 和关闭可见性。`agent/history.rs:129` 的 `compute` 和 D 内置工具仍依赖默认池，本轮的独立性证明限定在 owner 切点、append 准备和 fork。实际 Ask/feedback 另在旧遍历暂停期间验收。架构 S2 在 B 的 `session/http/replay.rs:7,57` 和 `routes.rs:226`，需用真实 65+ 工具结果的延迟发布复验配对和后继帧。B5 的三个 B 声明与 D `TokenCount::storage_bytes` 仍按文件归属处理。

### 复现与原始证据

在本树用原 `isolated.sh`，仅私有网络、PID、HOME、WING_HOME、TMPDIR、Cargo 缓存和合成数据。受审基线用 `git archive 4d9534c2` 写入本目录 `s1-baseline/`，只追加固定门闩和测试。测试手持小 runtime 的唯一默认阻塞 worker 使交错确定，生产默认值未修改。

```text
T=T/C/history
(cd "$T/s1-baseline" && "$T/isolated.sh" cargo test --offline --locked -j2 -p wing-gateway architecture_s1_reviewed -- --nocapture)
"$T/isolated.sh" cargo test --offline --locked -j2 -p wing-gateway session::owner:: -- --test-threads=4
"$T/isolated.sh" cargo test --offline --locked -j2 -p wing-gateway --bin wing-gateway -- --test-threads=2
"$T/isolated.sh" cargo build --offline --locked -j2 --bin wing-gateway
"$T/isolated.sh" cargo clippy --offline --locked -j2 -p wing-gateway --all-targets -- -D warnings
```

基线 `s1-baseline-even.log` 两项通过，分别证明实际默认池排队后仍持全链索引锁，以及两个物理读端固定后仍持整个源 SID gate。`s1-owner-initial.log` 保存首次全套结果，EIO 夹具提前设置覆盖了既有同进程故障靶标，调整执行位置后 `s1-owner.log` 和 `s1-owner-final.log` 各 155/155。交付提交的额外 Ask 和最终生产改动用 `s1-delivery-owner.log` 验证。真实测试分别为 `a_parked_history_walk_and_default_pool_leave_real_owner_io_available`、`native_session_lifecycle_uses_storage_presence_summary_and_fork_stage`、`integrated_owner_uses_tracked_storage_and_native_feedback`。构建、入口、静态检查原始日志为 `s1-delivery-{build,bin,clippy,fmt,comments,diff}.log`。

最终 SHA 的 owner **155/155**（56.60 秒）与网关入口 **4/4** 通过。`cargo build --offline --locked -j2 --bin wing-gateway`、`cargo fmt --all --check`、`git diff --check 4d9534c2..866bd0a3` 通过，注释预算 0 违规。严格 Clippy 退出 101，唯一四项诊断同审查 B5，分别为 B 的 `MAX_PROJECTION_SOURCE_BYTES`、`MAX_RESIDENT_EVENT_BYTES`、`event_resident_bytes` 和 D 的 `TokenCount::storage_bytes`。交付树干净，过程的隔离进程已收口。
