> 来源 `T/A/formal/accept/handoff.md`，原件第 1–41 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# A3 正式验收交接

**R1 正式准入失败。** 候选 `5695c0fa38f0b96e74ddc9826c23ef4f5614b12a`，tree `e6e4be4b27c30a24dd5c622443bae3754d4ee199`。两套原 Probe 与指定 R0 首轮计数一致，保留四条共有 Python 专属失败。默认 `make test` 失败于 Python Probe 与 Rust 测试组。生产单测映射覆盖率为 **92.0341%**，插桩 lib 单测退出 101，覆盖率门禁整体失败。

| 门禁 | 原始结果 | 原件 |
|---|---|---|
| 干净 release | `cargo build --locked --release --bin wing-gateway` 退出 0，4m09s。SHA-256 `9bd66b8446e705fdd0918a5c360142fa4929106af37385aad4d2da87c0a00cce`，Build ID `bcd4241db6b91ded62cc5693e63c6eccbd701ec5` | 源码（`evidence/r1-formal-release/source.before`） · 命令日志（`evidence/r1-formal-release/build.log`） · ELF 摘要（`evidence/r1-formal-release/elf.sha256`） |
| `make check` | 退出 0。Python 及 Rust 检查均通过 | 日志（`evidence/r1-formal-default/check.log`） |
| `make test` | 退出 2。Python 单测组退出 0，Core/SDK 5919 过、5 跳过。默认 Python Probe 1065/1/1，子 Make 2。Rust 池报 5630 过、1 败、11 ignored，子 Make 2 | 总日志（`evidence/r1-formal-default/test.log`） · 默认审计（`evidence/default-reconciled.json`） |
| 普通 gateway 独立门禁 | 锁定 debug 构建、包测试、fmt、包 clippy 均退出 0。普通 lib 1222 过、5 ignored，bin 4 过 | 包测试（`evidence/r1-formal-default/package.log`） · Clippy（`evidence/r1-formal-default/clippy.log`） |
| 冻结 PY 原版 | 1032 过、34 败、1 跳过，pytest 1、Make 2、外层 2 | 日志（`evidence/r1-formal-base/probe.log`） · JUnit（`evidence/r1-formal-base/junit.xml`） |
| 冻结仅 Hook | 1062 过、4 败、1 跳过，pytest 1、Make 2、外层 2 | 日志（`evidence/r1-formal-hook/probe.log`） · JUnit（`evidence/r1-formal-hook/junit.xml`） |
| 生产 LLVM | 原 capture 0，评分 1。修证复算为 61,719/67,061，覆盖数值达标，lib 101、bin 0，严格评分 1 | 采集凭据（`evidence/r1-formal-coverage/capture.json`） · 首评分（`evidence/r1-formal-coverage/score.log`） · 复算（`evidence/coverage-reconciled-02/result.json`） |
| 五项 `#[ignore]` | 普通未插桩 harness 逐项 `--ignored --exact`，各跑 1、5/5 通过，未进入上述 profile | 完整名单（`evidence/ignored-r1-01/ignored.list`） · 运行目录（`evidence/ignored-r1-01/`） |

## 双树和启动判据

两侧各 24 个 worker、1067 个同序 nodeid、`loadfile`、120 秒。单一 release ELF 绝对路径及摘要前后一致。原版与 Hook 各 **654、657 次**候选监听，两侧各有同一数据根锁拒绝 1 次、邻居端口拒绝 4 次。绑定按 case、worker、父 TID、子 PID、端口、socket inode、映像路径和退出核实。每侧的固定 Python Fleet 各 5 次监听、显式替身各 6 次、本树 CLI 各 9 次和 `ps` 辅助进程各 2 次单列。默认 Python 657 次监听，另有 1 次已经退出且由原 Probe 换端口恢复的启动，原迹未捕获其直接退出原因。两个源码树与全部运行树始末干净。默认 Python 与 Rust 两种依据分别见 原批审计（`evidence/r1-formal-audit/summary.json`）、双树进程复算（`evidence/pair-reconciled.json`）、默认复算（`evidence/default-reconciled.json`）。

第一份冻结审计误把原 Bash 人工 stale `WING_SESSION_ID` 当成编排污染、把原终端 `/bin/ps -p` 当成启动、把 readiness 的四次刻意同端口拒绝列成漏证。读代码与实际 syscall 后，仅旁路重算上述分类，未重跑任何全量或更改正式设施脚本。仍保留第一份审计和原退出。唯一原跳过是大小写敏感文件系统上的 `test_file_claim_alias_adopts_the_existing_memory_session`。 逐节点矩阵（`evidence/failure-dossiers/matrix.tsv`）

30 个原版独有失效均为既有 Hook 依赖。逐项比对原版首断言、固定 Hook diff、两侧三个阶段和保留的业务要求。因果难点用同 ELF 和冻结 Hook 树定向 12/12。7 个准备闸在候选实际线程上观测到 ready 字节中的候选 PID、release `r` 和 ack `released`。配置装配故障实际走 setup 并在同一进程恢复，故障注入见 unlink、同步、回截命中标记和两侧原始业务断言。原版失败成绩保留。 30 项处置（`evidence/hook-disposition-final.tsv`） · 定向日志（`evidence/r1-formal-hook-focus-01/probe.log`） · PID/TID 与 FIFO（`evidence/hook-tid-proof.json`）

四条共有冲突仍原样失败。三个 `test_log_context.py` 节点要求 Provider 或 session manager 的 `.py` 源位置，失败均在 `_log_helpers.py:36`。`test_env_coverage.py:142` 要求 Python 刷盘后 −9，本轮两套原件均观察候选 SIGUSR1 后 −10，保持非 Hook 失败。 日志一（`evidence/failure-dossiers/0121/`） · 日志二（`evidence/failure-dossiers/0122/`） · 日志三（`evidence/failure-dossiers/0123/`） · 覆盖冲突（`evidence/failure-dossiers/0711/`）

## 默认门禁失败定位

- Python `test_restart_compensates_once_and_realigns_recurring` 第 125 行要求首次读 `fire_count=0`。既有周期创建于 `08:16:42.985`，标称 5 秒到期 `08:16:47.985`。重启进程 `08:16:45.509` 发起，日志记录单次补偿，随后周期普通投递 `last_fire_at=08:16:48.033`，首次读取在其后。该阶段真实监听来自本树 Python；证据支持就绪采样错过原排期窗口，未观察到回补周期任务。没有重跑该门禁。 Python 原始时间线（`evidence/default-wake-readout/`）
- Rust `compact_node_and_json_aux_can_independently_exceed_old_byte_limits` 在默认带追踪测试池和独立插桩 lib 各失败一次。`agent/compact/tests.rs:95–97` 的 10 秒 `aux_written.notified()` 返回 `Elapsed(())`，普通单包同名测试通过。待查 `prepare_window` 后大候选的编码、持久写完成或通知所处时序。当前原件未定位其中哪个环节导致超时，也未证实在普通运行中必现。 Rust 原栈（`evidence/default-rust-readout/`） · 插桩原栈（`evidence/r1-formal-coverage/unit-lib/stdout.log`）

## LLVM 与补证范围

原评分器未识别当前 Rust AST 的 `raw.`、Linux `not(windows)`、`thread_local!` 和新出现的测试专属跨行或同一行参数。保留旧评分失败，使用同一批原始 profile、两个 harness、生产 ELF 与 rlib 离线复算。22/27 份 lib/bin profile 源于各自测试映像，正常生产归零合并包括 236 个带覆盖段 rlib 成员。223 个生产源文件、89 个仅测试文件；9 个文件共 32 行跨区域排除逐行见源码、`cfg(test)` 与真实零计数区间，且无生产区域段在排除行起始。实际分母为 67,061；漏 5,342；`main.rs` 55/57，入口 9–11 各命中一次，第 67、74 行零命中。未映射 Rust 4,338 行含 253 个失活配置行。全加入分母后 86.4424%，另列 8 个 SQL 文件共 150 行。原 90% 使用映射分母，插桩 lib 非零继续拒绝。 生产区间证明（`evidence/coverage-overlap-proof/`） · 最终评分（`evidence/coverage-reconciled-02/`） · 原审计回执（`evidence/r1-formal-audit/summary.json`）

固定 Python 的三条 Fleet/gzip 原案例均通过，继续按 Python 证据记。R1 原生对照使用同一个 ELF 的 hub 和 remote，经真实 loopback OpenSSH 核实原始 gzip 三形态、鉴权与拒绝、Range、两向应用 WS 与真实 Provider 会话、媒体、PTY 文本与 Close 1000，以及 remote 断开后 502、Fleet 设置关闭。退避独立样本沿原四秒窗，三个离线别名合计 21 次，断言通过。原 Python 注入的 `/probe/*` 任意方法、重定向/流式注入、任意 WS echo/close 与 Python 设施耦合，这几条仍只由固定 Python 案例证明。原生首轮保留 `〔本地路径〕` 授权路径所有权误判的两条红和退避原绿。移入隔离登录 home 后两例业务绿，但跟踪工具超时。补充使用原 HTTP 优雅停机，第三次两例业务及外层退出均 0。三次用途和结论分列。 首轮（`evidence/native-r1-01/`） · 取证超时（`evidence/native-r1-02.tool-exit`） · 最终原生对照（`evidence/native-r1-03/`）

## 原样重跑

- 正式实际入口见 批次 manifest（`evidence/r1-formal.json`）、串行脚本（`series.sh`）、分段命令和退出（`evidence/series.log`）。冻结设施原 SHA `50957cfbd63221d231405265a7dff9d0649961ce`，本轮副本 `0d7514ad6bd3fbf7f2aba5b35dfb6ab345646e15` 的变更仅绑定指定正式工作树路径。新复验需用 `WING_WORKTREE_ROOT=〔本地路径〕` 调仓库 helper 建新独占检出，先固定各角色 SHA，再用新批次和同目录布局的副本绑定。不得覆盖此批原件。
- 正式串行是 release→default→base→hook→coverage→audit。随后 `supplement/run-series` 运行原生、五项 ignore 与仅 Hook 定向；环境修证的 exact argv 在 `native-r1-03/invocation`。所有测试隔离 loopback 网络、PID、IPC、HOME/WING_HOME/sessions/编排身份，Cargo jobs 2。初始与结束状态见 宿主与工作树（`evidence/host-after-and-trees.log`）、各阶段 `isolation.txt`。
- 离线复算可用 `supplement/probe-audit-formal.py pair &lt;base-dir&gt; <hook-dir>`、`default <default-dir>`，以及 `supplement/coverage-replay/score.py <coverage-dir> <new-output-dir>`。覆盖复算消费本批 `coverage-overlap-proof`，用 `prove-overlap.py` 可从同一套对象重新导出。实跑脚本、源码范围差异及取证修复已经单独提交。 [台账](ledger.md) · [决策表](decisions.md) · 证据摘要（`evidence.sha256`）
