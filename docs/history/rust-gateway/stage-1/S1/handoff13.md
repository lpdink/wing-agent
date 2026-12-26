> 来源 `S/S1/handoff13.md`，原件第 1–149 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# S1 第十三轮正式验收交接

**`a97bd697550c1f79ef5fb9ee933c834252755772` 的原生替换准入仍未通过。** 全量无新增失败。第十二轮的 Ask Wake、文件列表两项原红已在两树转绿，四 SID 共享 WS 的 Aside 也从 0/20 转为 20/20。两树共同剩余的三项 Python 日志位置与一项 Python coverage 断言均计失败。仅 BASE 的 30 项逐项核实为用户 Hook 依赖。独立原生实证通过，保留原始准入退出 1。

| 判据 | 本轮结论 |
|---|---|
| 发布身份、配置、发现、原客户端、关停和重启 | 首次干净锁定 release 成功。实测同一 ELF，配置发现和 CLI/SDK 新链 49 步通过。 |
| 默认检查、测试、单包和覆盖率 | 默认检查与测试退出 0，默认 Probe 运行 Python。网关普通与插桩各 942+4 全过。r4 生产映射 58,563/63,360，92.4290%，普通与严格判分均通过。 |
| 原版与仅 Hook 两套 `make test-probe` | 均退出 2。BASE 1032 过、34 败、1 原跳过，Hook 1062 过、4 败、1 原跳过。详见 独立准入（`full13/sequences/formal-01/admission.json`）。 |
| GC-S03、GC-S04、GC-N01、压缩、Dream、列表和 Wake | 指定回归均通过。独立 RID 已从双 WS 与物理历史核实。压缩两项 BASE 用户 Hook 触发失败仍在原表。 |
| 共享 WS | 冻结 Python 和 Rust 各 64/64。观察到共享请求额外等待，Pong 不能保证应用层已消费。 |
| GC-B04、双向磁盘、故障与中文文档 | 三次冷备交接、真实端口失败回退通过。已有与新建 SID 分别首跑通过 70、62 步。 |
| 独立慢盘对照 | Rust 四轮 660 次控制请求无错误。Python 首轮慢盘两次超时，原入口退出 1，第二轮同参数通过。业务收口两端均完整。 |

本轮任务（`r13.md`） · 沿用门槛（`r12.md`） · 台账（`ledger.md`） · 总校验清单（`evidence13.sha256`） · 全量原始失败与责任组（`full13/failures.tsv`） · 逐节点变化（`full13/diff-full12.tsv`）

## 受验原件与身份

- 产品 tree `be090d2329dfab936d3b19c7649f138e25ad86f7`。七棵独占产品树逐一复核同 SHA 且干净。S1 自身保持 `4bc27122a21dbc4654784045f2c23a08d4f08994`，与候选的中文文档无差异。
- 唯一原生实测 ELF（`full13/batch/runs/release-01/target/release/wing-gateway`） 位于 `〔本地路径〕`。SHA-256 `ce296a3c169c807df4494841cb16961f5b460d94f371d55561880b4b0ae64df9`，Build ID `0e1022d661ccbfc651304879ae5134a1cd8a066e`。 绑定（`full13/batch/binding.json`） SHA-256 `caa644b1795da5ac0083d28f3e1d802424fba04cd67e0c959f8fa79317ce2f9c`，已与 `binding.ready` 和磁盘实物复核。
- 2026-12-25 02:18:42–02:23:51 +08:00，私有 Arch Cargo 1.100.1，三份原锁核实 539 份缓存归档，空 target 执行 `cargo build --locked --release --bin wing-gateway`，实编译 5 分 06 秒、退出 0。开发构建、插桩对象仅用于各自门禁。命令（`full13/batch/runs/release-01/cargo-command.txt`） · 日志（`full13/batch/runs/release-01/build.log`） · 发布来源（`full13/batch/release.provenance.json`） · 复验方法（`full13/handoff.md`）
- 原版 `3969411147d84ad89946a90a1cc1a3e16a94dc95`，仅 Hook `345fd6f6485181a03d1d3b6dc5c3d57e18dd42ac`。两树干净，`git diff --full-index` 与 冻结差异（`full13/contracts/base-to-accepted9.patch`） SHA-256 均为 `1e7626c1e3afaa0b6ed393b72bf4f78eeb6d5143a07827d76c41ab2ce89e5ce1`。17 个原场景和 4 个注入夹具，沿用 原 Hook 判据（`probe/hook-audit.md`）。冻结 BASE CLI 摘要 `78fd6cc73cf3b7e736bf121e2bb47d97c6fd0c00f54a366aba97598f3ed76b6e`，SDK wheel `bb3119288131571b06e96bb5747a515972c127ec4481a192b86e64cdd2053c9e`。客户端及实际安装字节（`chain13/runs/rust-strict-with-backup/runtime-origin.json`）
- 本批独立材料、隔离 HOME、WING_HOME、会话、网络、PID、挂载和回环 Provider。测试副本清除编排身份。实启样本 PID 〔本地编号〕，`-H 〔IP 地址〕 -p 34503`，监听 inode 〔本地编号〕，health 与 HTTP shutdown 均 200，退出 −15 并回收。health 内 `commit=null`，身份依据构建、进程镜像和监听证据。实启（`gate13/coverage/runs/gate13-boot-01/startup.json`）

## 原始双树、用户 Hook 和四个硬冲突

按上述绝对路径设置 `WING_GATEWAY_BIN`，两树分别原样执行 `make test-probe`。原 24 worker、loadfile、120 秒上限、1067 个同序 nodeid 和既有跳过全部保留。BASE 02:23:51–02:27:50，随后 Hook 至 02:30:47。采集退出 0。每树 Make、pytest、原 proof、清理依次 2、1、1、0。实际候选监听 654 和 657，每树另有 9 次原 CLI、5 次预期候选启动拒绝、5 次固定 Python Fleet 监听。 BASE 原日志（`full13/batch/runs/formal-01-base/probe.log`） · Hook 原日志（`full13/batch/runs/formal-01-hook/probe.log`） · 进程归属（`full13/gateway-attempts.tsv`） · 逐节点（`full13/node-pairs.tsv`） · 逐组失败（`full13/by-owner/`） · 原栈（`full13/tracebacks/`）

| 原失败责任 | S0 | S1 | S2 | S3 | S4 | S5 | S6 | S7 | S8 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| BASE | 3 | 1 | 1 | 7 | 8 | 0 | 0 | 11 | 3 |
| Hook | 0 | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 3 |

38 条 call 失败去重 34 条，4 条共同，30 条仅 BASE，0 条仅 Hook。逐组表合并与总表一致，各首断言均与第十二批相同。两树同时通过 1032 项，同时跳过 1 项 `test_file_claim_alias_adopts_the_existing_memory_session`。归档五项、两条普通 Aside、优雅关停和 Bash 迟加入维持通过。

**30 条仅 BASE 失败全部按原节点重现相同首断言，对树定向 30/30。** 18 条混合场景中的 Hook 断言、4 条 Hook 故障注入、8 条混合 B3。工作区预览 `[True]` 仅创建提示少用户 Hook 注入一行，仍执行预览和碰撞判据。B3 冻结 Python 校准与 Hook Rust 各 8/8，其中 7 项有原生线程、进程映射和 FIFO 等待证据，具名装配实际进入 setup 并同进程恢复。每项用户回调、注入方式、保留业务、复跑与责任见 逐项审计（`full13/base-only-hook-audit.tsv`）、首失败归因（`full13/failure-attribution.tsv`）、B3 原件（`full13/b3-observations.json`）。定向 82 条中 52 过、30 败，不改正式计数。

**GC-B05、ARCH-B04 仍未过。** 固定来源专项冻结 Python 11/11，指定 Rust 后 7/11。原四冲突（`full13/python-hard-conflicts.tsv`） · 逐节点来源（`supplement13/node-results.tsv`） · 独立补证（`supplement13/report.md`） · 复验（`supplement13/replay.md`）

| 范围 | 本轮原判据和另行实测 |
|---|---|
| S8 日志 0/3 | `test_log_context.py` 的 `test_turn_logs_carry_correlation_and_relative_path`、`test_compact_and_release_logs_carry_session`、`test_parallel_turns_keep_their_own_log_context` 均在 `_log_helpers.py:36` 要求 `.py` 路径。独立 `.rs` 验 INFO、原文、相对位置、SID/RID、并发隔离和无 ANSI 通过。 |
| S1 Python coverage 0/1 | `test_env_coverage.py::test_stop_flushes_coverage_before_killing` 第 142 行期望 −9。Python 实收 SIGUSR1，`server.py` 刷出 253 行后 −9。Rust 收信号为 −10，无 Python shard，关闭采集时 −9。保留原失败。 |
| Fleet/gzip 原 3/3 | 原三项实为 固定 Python（`full13/fixed-python-origins.tsv`），独立同 ELF 双端经生产 OpenSSH 验 HTTP、Range、媒体、终端、双向 WS、关闭、退避和三种 gzip 均过。慢读断连传播，单主机 100 路满额后 503，刷新和另一远端继续可用，释放后恢复。原生实证（`supplement13/special-proof.json`） |
| 关停 4/4 | 原退出依次 −9、−15、−15、−9。admin 鉴权、主库回写、WAL/SHM 删除、自发 SIGTERM 和无强制后备均有 内核证据（`supplement13/stop-proof.json`）。HTTP 优雅关闭为 −15，负载入口外部 SIGTERM 下 Rust 为 0。 |
| 用户 Hook 缺席 | 真 Python 四类阳性。旧 Rust 装置 `lifecycle.py:243` 假定 HTTP 退出 0，首轮退出 1。分四类保留同一断言与实际 −15，另核脚本访问、NSS、执行标记、schema 占位、回执和告警均为零。原失败（`supplement13/runs/rust-hooks-01/run.log`） · 缺席证据（`supplement13/runs/rust-hooks-current-02/hook-audit.json`） |

## 默认门禁和生产覆盖率

门禁报告（`gate13/report.md`） · 复验（`gate13/replay.md`） · 检查日志（`gate13/logs/make-check-01.log`） · 测试日志（`gate13/logs/make-test-01.log`） · 单包日志（`gate13/logs/gateway-test-01.log`）。默认检查、默认测试、网关锁定 bin build、单包测试、fmt 和全目标 Clippy 拒绝 warning 均首跑退出 0。

- `make check` 81 秒。`make test` 412 秒，Hooks 49 过，Core/SDK 5919 过、5 跳过，FastAPI 重复 Operation ID 告警 1 条。Rust workspace 67 套件，含子 harness 的汇总 5347 过、6 ignored。默认 Probe 1066 过、1 跳过，666 个 PID 实采为本树 `libs/core` 所装的 CPython 3.12.13 `wing-gateway`，无网关覆盖变量。
- 普通与插桩各 lib 942、bin 4 全过。r4 只计后端 lib/bin 单测，按 PID 和签名收 18+27 份 profile。另以空 profile 导出生产 bin 和 rlib 256 个对象中 239 个带覆盖段成员，按源行并集计入零命中。201 个生产 Rust 文件，76 个测试专属文件。三个 `cfg(test)` 字段共六行按本版区间复核排除。10,869 条生产 LLVM 函数记录中，9,428 条同名单测记录零计数，12 条无同名记录，函数同名诊断不代替源行计量。
- **映射 58,563/63,360，92.4290%，漏 4,797。** `main.rs` 53/54，漏第 66 行，入口第 6–8 行各命中一次。未映射 Rust 4,107 行含失活平台分支 252 行。若全加入分母为 58,563/67,467，即 86.8024%。8 份 SQL 迁移另计 150 行。原 90% 映射判分和再要求单测成功的严格判分各退出 0。

| 归属 | 命中/分母 | 覆盖率 | 映射漏行 | 无映射 Rust |
|---|---:|---:|---:|---:|
| S0 | 4868/5321 | 91.4866% | 453 | 551 |
| S1 | 0/0 | — | 0 | 0 |
| S2 | 6988/7669 | 91.1201% | 681 | 494 |
| S3 | 11747/12813 | 91.6803% | 1066 | 646 |
| S4 | 5954/6514 | 91.4031% | 560 | 465 |
| S5 | 3891/4118 | 94.4876% | 227 | 316 |
| S6 | 7164/7621 | 94.0034% | 457 | 625 |
| S7 | 6496/6956 | 93.3870% | 460 | 373 |
| S8 | 11455/12348 | 92.7681% | 893 | 637 |
| 全包 | 58563/63360 | 92.4290% | 4797 | 4107 |

评分原件（`gate13/coverage/runs/gate13-r4-01/result.json`） · 逐文件分子分母、漏行及未映射（`gate13/coverage-files.md`） · 生产对象（`gate13/coverage/runs/gate13-capture-01/archive-members.json`） · 采集凭据（`gate13/coverage/runs/gate13-capture-01/capture.json`） · 49 项单测双日志（`gate13/regression-results-01-01.tsv`）。本表来自本轮独立插桩，不沿用其他组或历史采集值。

## 第十二轮回归与联读

### 列表、Wake、压缩、Dream 与 Provider

第十二轮原 48 例全重跑（`full13/regress13/report.md`） · S3 五项选择（`full13/s3-original-selection.tsv`） · 压缩、Dream 与 Provider 逐节点（`full13/compression-dream-provider.tsv`）

- **Ask Wake 23/23。** Rust BASE 5/5、Hook 8/8，冻结 Python 两树各 5/5。全部观测到父完成信封先写入，再得到 `done, fire_count=3`，随后首次读取可见，最终各一条。Rust BASE 写入早于回执 20.687–21.952 ms，Hook 早 11.240–18.619 ms，相关 fsync 成功。原两树全量也通过。逐次时序（`full13/regress13/wake-timeline.tsv`）
- **文件列表 25/25。** Rust 两树 10/10 与 9/9，冻结 Python 两树各 3/3，含 12 个隔离实例并发。专用 WS 均按 `ask-b` 结算、`working` upsert、聊天续流的顺序到达，原 7 秒时限未改。另验 file/memory 第二 Ask 及三项 Wake 选择两树各 5/5。一次并发取证的旧 pcap 解码按端口合并了两条 TCP 连接，原解码及汇总退出 1。原包零丢包，按两次真实握手分流复算，原 pytest 全部为 0。列表时序（`full13/regress13/list-timeline.tsv`） · 两次握手（`full13/regress13/port-reuse-witness/handshakes.json`） · 复算索引（`full13/regress13/evidence-index-reconciled.json`）
- **压缩 BASE 53/55、Hook 55/55，Dream 双树各 7/7，Provider 各 53/53。** 18 组、每树 115 个原节点定向与正式逐项一致。两条 BASE 首败为 `before_user_message` 文件闸和 Python Hook 的 `Path.unlink` 故障注入。Hook 树保留真实准备闸、废弃标记、重启历史及后继判据。原 outliers、压缩 409/500、Dream 延迟丢弃、双协议 SSE/HTTP 报错通过。上游曾失败的 `real_config_provider_compaction_loopback` 和 `real_sse_retry_keeps_tool_attempt_even_when_final_answer_is_plain_text` 在网关普通与插桩实测均为 `ok`。回归断言范围（`gate13/regression-source.md`）

### 真实协议、终态与 RID

联读报告（`chain13/report.md`） · 命令（`chain13/replay.md`） · 终态复算（`chain13/observations.json`） · RID 样本（`chain13/rid-observations.json`） · 逐次运行（`chain13/run-register.tsv`）。冻结 BASE 真序列化 47 帧、info、status 与提交 fixture 逐字一致。原首消息双协议在 Python 全过，Rust BASE 两项均在 `test_first_message_flow.py:88` 缺 `create-thinking` 用户 Hook 文件。冻结 Hook 树两端均过，首快照、thinking、重放和恢复判据保留。原生原失败 JUnit（`chain13/runs/rust-original/original/junit.xml`）

- **GC-N01 通过。** 冻结 Python、Rust 各跑 BASE 和 Hook，四组标准 RID 和四组迟退入口均退出 0。每组 6 次订阅、16 个初始化帧。replay 开启时 `sync_session → session_init → context_stats`，关闭时仅后两帧。64 帧逐帧独立分配 32 位十六进制 UUID v4，覆盖闲态、工作态、同连接重订、复连和重启。每组活跃、立即再打断和两条并发空闲打断产生四条独立事实，通知 RID 与工作轮、HTTP、取消队列、初始化 RID 分开，双 WS 与物理历史一致。首条保留取消队列 RID，正常与冷开后继 `turn_result/done` 保持工作 RID。`wing wait --json` 不含 RID，关联按原 WS 和磁盘核实。四组入口（`chain13/rid-matrix.tsv`）
- **迟退窗口通过。** Rust 两树真实 `turn_result` 写闸下并发两次打断，两 WS 各收到一次同 RID 无 UUID 通知，磁盘当时无该中断。放闸后仅一条同 RID 有 UUID 的持久化通知，重订可见，工作和后继终态分别关联。Python 两树原 FIFO Hook 闸下通知与当时物理历史一致。两端的暂停阶段不同。
- **GC-S03 通过。** 两轮真实 `history.jsonl` 的 `done` 同步注入 EIO，磁盘该 RID 仅有带 UUID 的成功 `turn_result`。两 WS 同收无 UUID 的错误结果、500、`done`。活跃、空闲、冷开冻结 `wing wait` 均退出 1，故障轮父 Wake 为 0，健康后继退出 0 且仅该轮触发一次父 Wake。
- **GC-S04 通过。** 并行 Bash 首条成功及真实退出 7 后只余第二个运行项，预算 120 秒，原生 `elapsed_ms` 为 2→316 和 2→314，成功复跑 1→312。取消后重订空闲且计时清空。已完成工具保留 `duration_ms`，取消合成结果省略，健康续聊有新 RID，双订阅和 CLI 收口一致。
- **保留观察工具失败。** 旧整批审计固定读 `rust-strict`，本轮直接执行完整冷备入口 `rust-strict-with-backup`，旧审计退出 1。完整链另从本轮原件复算。RID 初次离线统计误含后继轮的 `context_stats`，按每次真实订阅边界复核。原始 RID 各入口均通过。旧审计 stderr（`chain13/logs/chain12-audit.stderr`）

### Aside 应用层与传输层

三模式及复验（`aside13/report.md`） · 逐轮矩阵（`aside13/matrix.tsv`） · 实际 HTTP/WS 配对（`aside13/verified.json`） · TCP（`aside13/tcp.json`）。正式全量原两项双树 4/4，普通定向 28/28。独立矩阵每模式每树五轮、每轮两个原节点。四路背景各 524,800 字节，均在起测时活跃并核对最终文本。冻结 Python 和 Rust 各 64/64，原应用断言即时取样未变。

| 模式 | Python 两树 | Rust 两树 | Rust 成功 HTTP p50/p95/p99/最大，ms |
|---|---:|---:|---:|
| 普通 | 20/20 | 20/20 | 2.737 / 2.959 / 3.498 / 3.498 |
| 四独立 WS | 20/20 | 20/20 | 2.606 / 3.036 / 3.440 / 3.440 |
| 四 SID 共用 WS | 20/20 | 20/20 | 30.774 / 34.035 / 35.953 / 35.953 |
| 共享且无应用探针 | 4/4 | 4/4 | 单独对照 |

Rust 共享 20 条同 SID/RID 终帧进入应用早于取样 0.540–1.385 ms。无应用探针四条收帧早于 HTTP 0.584–0.753 ms。两端共 192 条 HTTP 与终态对账，含 64 条预期 tools-only 500。Python Hook 共享一帧超出 512 帧原始环窗口，由同 RID Timeline、正文和应用记录交叉核对。矩阵与正式全量部分交叠，数字只描述现场顺序和等待成本。

协议栈补样 4/4，冻结 TUI 在真实 PTY 输入 `/btw`，呈现完整终帧并正常退出。同连接 Pong（`aside13/tui-pong.jsonl`）。双树 TCP 放读、停读、取消和同名换代 8/8。持续停读约 2.027–2.028 秒得到 504，其他会话与同 SID 后继通过，换代旧 503、新 200。

**边界仍在。** 冻结库因果对照（`aside13/runs/frozen-pong-control/probe.log`） 记录匹配 Pong 已回传、应用闸未开放时 Timeline 仍为空。可选进展观察等待上限为 160 ms 与原截止中较早者。本轮 release 未独立触发满足门槛却无 Pong 的降级。普通和插桩单测的 `a_fenced_burst_uses_optional_same_socket_progress` 覆盖确认、静默和断连分支。原绑定等待超时、旧附加审计把 Ping 当数据导致退出 1、首次 TCP 审计模块路径缺失均留档，后续核定相同绑定，重定位原工具并独立复算。

## 配置、原版客户端、回切与中文说明

原版实链（`chain13/runs/rust-strict-with-backup/proof.jsonl`） · 启动失败回退（`chain13/runs/rust-rollback-with-backup/proof.jsonl`） · 中文 POC 报告（`poc13/report.md`） · 逐步骤和回执（`poc13/steps.tsv`） · 故障复算（`poc13/audit-final.jsonl`）

- 真实链核实 55 次监听，其中原生 31 次，全部回收。新链 49 步全过。`-H 〔IP 地址〕 -p 36627` 覆盖 YAML 的 `〔IP 地址〕:〔端口〕`，无参数重启后 `wing status` 正确发现配置端点，设置路径、指纹、Provider 一致，无效启动指令被拒绝。
- Python 写入后停机，原 `wing` 经 `WING_GATEWAY_CMD` 启同版 Rust，SDK、流式、订阅、真实 Write、ToolHost 和换 PID 重启后续聊通过。回到 Python 后，SID `〔会话标识〕` 历史逐字节保留前缀 3480 → 9029 → 11334。持久 Wake 跨重启与回切仍 `fire_count=1`。第二写者退出 75。真实占用 36591 使候选 bind 返回 `EADDRINUSE`，退出 1，历史不变，Provider 请求 1 → 1 → 2。
- 三次 Rust 使用后的 Python 交接均停写，归档并校验实际 `WING_HOME/core` 和会话根，含双锁，运行同一 ELF `--check-cutback`。核实两把排他锁、无监听、退出 0、回执双根与目标一致，再交 Python。检查退出会释放锁，仍需排除并写、自动重启和外部换根。
- 中文说明已有 SID 70 步、新建 SID 62 步首跑通过，覆盖再次启动 Rust。三条有效 JSON 已追加、未决证明尚在时 SIGKILL，门禁退出 1，Python 未启。由 Rust 自身恢复确认前缀后重检 0，另一副本从已验完整备份换入。参数错误 2、锁冲突 75，换新 ROOT 四类绕行均拒绝。锁权限变化或检查中断时旧摘要拒绝直接重试，保全后重新换入和复检通过。

## 独立长历史与慢盘对照

负载报告（`load13/report.md`） · 机器（`load13/machine.txt`） · 串行排程（`load13/series.tsv`） · 端点分位与失败率（`load13/controls.tsv`） · 业务与交叠（`load13/summary.json`） · 复验（`load13/replay.md`）

2026-12-25 02:49:06–02:53:15 +08:00，全组其他工位已于 02:47:50 前后收齐。Linux 7.3.6-arch1-2，Ryzen 7 9800X3D，8 核 16 线程，93 GiB，NVMe/Btrfs。轮前 1 分钟负载 0.09–2.57。八轮串行，各端独立副本，首次 Rust→Python，第二次反向，每端先正常再慢盘。仅对专用 `history.jsonl` 实际同步附加 0 或 60 ms。每轮 4 源各 96 轮，每轮填充 4096 字节，重启恢复后冷、热两阶段，合计 405 次成功 WS 收口、413 次合成 Provider 流式请求、8 个真实 Write，集中两批各 6 个 Wake 均唯一投递。16 次 Rust 冷恢复 14.663–21.434 ms，Python 16 次 21.938–28.918 ms，未清宿主页缓存。

每端点最多一个在途请求，采样间隔 25 ms，控制时限 2 s，业务各 20 s。实际均为 fsync，Rust 每轮 96 次分布于 8–11 个 TID，Python 每轮 136 次都在主 TID。两轮与负载及实际加时同时交叠的控制请求为 Rust 137+123、Python 18+16。下表为请求数和成功响应最近秩 p50/p95/p99/最大，单位 ms。空载、恢复、错误及完整精度另见端点表。

| 运行 | 冷健康 | 冷无关会话 | 热健康 | 热无关会话 |
|---|---:|---:|---:|---:|
| `load-rust-normal-01` | 27 · 1.10/1.67/3.58/3.58 | 27 · 1.13/1.54/3.49/3.49 | 26 · 1.00/1.59/3.54/3.54 | 26 · 1.08/1.57/3.46/3.46 |
| `load-rust-slow-01` | 45 · 1.08/1.52/3.53/3.53 | 45 · 1.11/1.51/3.44/3.44 | 44 · 1.11/1.60/3.62/3.62 | 44 · 1.14/1.52/3.54/3.54 |
| `load-python-normal-01` | 7 · 51.67/189.97/189.97/189.97 | 6 · 76.47/190.05/190.05/190.05 | 5 · 58.53/188.88/188.88/188.88 | 5 · 58.43/188.71/188.71/188.71 |
| `load-python-slow-01` | 7（超时 1） · 386.12/1191.03/1191.03/1191.03 | 7（超时 1） · 385.82/1191.04/1191.04/1191.04 | 5 · 720.98/1817.73/1817.73/1817.73 | 5 · 720.67/1817.22/1817.22/1817.22 |
| `load-python-normal-02` | 6 · 76.57/193.49/193.49/193.49 | 6 · 76.62/193.17/193.17/193.17 | 5 · 57.22/188.02/188.02/188.02 | 5 · 56.92/187.92/187.92/187.92 |
| `load-python-slow-02` | 5 · 720.62/1812.80/1812.80/1812.80 | 5 · 720.40/1812.70/1812.70/1812.70 | 5 · 721.10/1812.82/1812.82/1812.82 | 5 · 720.80/1812.14/1812.14/1812.14 |
| `load-rust-normal-02` | 27 · 0.99/1.52/3.48/3.48 | 27 · 1.07/1.39/3.39/3.39 | 26 · 1.09/1.91/3.40/3.40 | 26 · 1.08/1.62/3.35/3.35 |
| `load-rust-slow-02` | 47 · 1.06/1.73/4.69/4.69 | 47 · 1.12/1.76/4.59/4.59 | 44 · 1.02/1.58/3.66/3.66 | 44 · 1.08/1.47/3.58/3.58 |

**Rust 四轮通过，660 次控制零错误、零超时。** 负载期 572 次最大 4.689 ms，空载 80 次最大 2.076 ms，冷恢复期 8 次最大 3.485 ms。Python 177 次控制中 89 次在负载期。首轮慢盘冷健康与无关会话状态分别在 2000.674 和 2000.532 ms 超时，无响应，分别交叠主线程 30 次加时约 1781 ms 和 1780 ms。原请求（`load13/runs/load-python-slow-01/controls.jsonl`） · 原入口退出 1（`load13/run-load-python-slow-01/stderr.log`）。第二轮同参数 42 个控制请求全部成功。两次轮前 I/O PSI some avg10 为 23.89 和 23.07，不能据此单独归因。两端实际同步次数、线程和采样密度不同，每档两轮，Python 每格 5–7 个请求。结论仅适用本机该历史同步加时，不能据此承诺部署延迟或物理盘故障表现。

## 清单、审查与处置

本轮只交付外部证据。七个原直接 〔执行身份〕 均已长等、收到默认完成通知并核实静息。沿用既有单审、组审（`group/closure.md`） 和 全局审处置（`global-closure.md`），无新增审查、产品或套件修改、脚本行为变更、合并、推送或 PR。历史批次仅供核对判据和差异。各组运行绝对命令在对应报告或其复验链接。七份清单共 76,928 条逐项通过。总清单在 S1 目录执行 `sha256sum --strict -c evidence13.sha256`，各子清单在各自目录复核。可追加台账独立保留。

| 材料 | 条目 | 材料 | 条目 |
|---|---:|---|---:|
| 双树及 48 例（`full13/evidence.sha256`） | 61362 | 默认与覆盖率（`gate13/evidence.sha256`） | 338 |
| 实链与协议（`chain13/evidence.sha256`） | 2057 | 中文 POC（`poc13/evidence.sha256`） | 1045 |
| 固定来源（`supplement13/delivery.sha256`） | 1795 | Aside（`aside13/delivery.sha256`） | 9733 |
| 独立负载（`load13/evidence.sha256`） | 598 | 台账（`ledger.md`） | 另存 |

后续决策须保留四条 Python 专属原红与固定 Python 来源。按现行非 Hook 全过门槛不能批准原生替换。协议进展、主机负载样本及未映射源行的证据范围如上。若变更候选，需重新构建绑定并复验，当前结论仅适用于本 SHA 和本轮实物。
