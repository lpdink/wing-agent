> 来源 `S/S1/handoff12.md`，原件第 1–121 行。历史材料仅供参考。 · [总览](../../README.md) · [来源清单](../../SOURCES.md)

# S1 第十二批正式全门槛验收

**候选 `223f40ba440b1d3a0460d1835d4e0ac631717118` 未通过原生替换准入。** 两树正式 Make 均退出 2，独立准入退出 1。四个 Python 专属冲突仍计失败。另有两项新增非 Hook 失败，父 Wake 完成状态先于父历史可读，文件会话列表一次未在 7 秒内等到 `working`。共享 WS 下 Aside 也存在独立的应用层顺序风险。默认门禁、映射覆盖率、单包、原版客户端实链、回切、中文说明和 Rust 负载均通过。交付范围是验收证据和处置建议，仓库无新增差异，不能据此批准替换。

本批任务（`r12.md`） · 台账（`ledger.md`） · 原件与摘要总清单（`evidence12.sha256`） · 双树准入原件（`full12/sequences/formal-01/admission.json`） · 41 条失败首断言、分工、traceback（`full12/failures.tsv`） · 两项新增失败现场（`regress12/report.md`）

## 绑定与复现

| 项目 | 本批核验结果 |
|---|---|
| 产品 | 上述精确提交，tree `db4614bc7efce54c51feb13ae231c275cb939f08`。七个受验 worktree 末核均干净。S1 自身停留在 `4bc27122a21dbc4654784045f2c23a08d4f08994`，与候选的 `docs/rust-gateway.md` 无差异。 |
| 唯一实测 release | `〔本地路径〕`，SHA-256 `e9dd5d1fa3e3552a07cc1d71f01686599f043316a4419af19d37479dff15dfaf`。所有原生运行均绑定此文件。独立单包编译及 LLVM 插桩只供相应门禁。 |
| 绑定（`full12/batch-02/binding.json`） | SHA-256 `13ec7b96d36dca12a091a55f91bde18542d5b6998b5cdd87c5ffb41121e9ec89`。先核 `binding.ready`、Git、锁文件与 构建来源（`full12/batch-02/release.provenance.json`），再核实际 PID、`/proc` 镜像、监听和退出。 |
| 原版 BASE（`full12/contracts/base.json`） | `3969411147d84ad89946a90a1cc1a3e16a94dc95`。冻结 CLI SHA-256 `78fd6cc73cf3b7e736bf121e2bb47d97c6fd0c00f54a366aba97598f3ed76b6e`，SDK wheel 与安装字节见 来源（`chain12/runs/rust-strict-with-backup/runtime-origin.json`）。 |
| 仅 Hook 树（`full12/contracts/hook-accepted9.json`） | `345fd6f6485181a03d1d3b6dc5c3d57e18dd42ac`。两树均净。完整补丁（`full12/contracts/base-to-accepted9.patch`） SHA-256 `1e7626c1e3afaa0b6ed393b72bf4f78eeb6d5143a07827d76c41ab2ce89e5ce1`，与历史冻结件相同。17 个原场景文件、4 个注入夹具。原 Hook 审计（`probe/hook-audit.md`） |

首个 batch 拒绝（`full12/batch/release.failed`） 在 Cargo 启动前发生，旧缓存种子已不存在。成功批从原锁核验 539 个归档，补齐 2 个。使用已核实的 Arch Cargo 1.100.1，空 target 执行 `cargo build --locked --release --bin wing-gateway`，4 分 13 秒，退出 0。命令（`full12/batch-02/runs/release-01/cargo-command.txt`） · 绑定与双树复验（`full12/handoff.md`）。隔离 PID、挂载、网络、HOME、WING_HOME、会话根及合成 Provider，未替换编排网关。

## 原始双树判定

两树原值 `WING_GATEWAY_BIN=<上述绝对 ELF> make test-probe`，原 24 worker、loadfile、120 秒上限，按 BASE、Hook 顺序执行。各 1,067 个 nodeid 完全同序，无新增跳过、豁免或超时调整。采集退出 0，断言失败均在 call，原 proof 均为 1，清理均为 0。

| 原日志 | 过 | 败 | 原跳过 | Make / pytest | 真实候选监听 |
|---|---:|---:|---:|---:|---:|
| BASE（`full12/batch-02/runs/formal-01-base/probe.log`） | 1030 | 36 | 1 | 2 / 1 | 654 |
| Hook（`full12/batch-02/runs/formal-01-hook/probe.log`） | 1061 | 5 | 1 | 2 / 1 | 657 |

| 失败责任 | S0 | S1 | S2 | S3 | S4 | S5 | S6 | S7 | S8 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| BASE | 3 | 1 | 1 | 8 | 8 | 0 | 0 | 11 | 4 |
| Hook | 0 | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 4 |

全部逐节点（`full12/node-pairs.tsv`） · S0 至 S8 分表（`full12/by-owner/`） · 逐进程（`full12/gateway-attempts.tsv`） · 原始失败栈（`full12/tracebacks/`） · 与第十批逐条对照（`full12/diff-full10.tsv`）。合并分表与失败总表一致。41 次失败去重 36 项，共同 5、仅 BASE 31、仅 Hook 0。每树另有 5 次有归属的候选拒绝、9 次原 CLI、5 次固定 Python Fleet 监听。第十批 Hook 的 18 项原红（`full12/prior-full10-hook-18.tsv`） 已转绿 14 项，含两条 HTTP 优雅退出，残留 4 项硬冲突。BASE 转绿 13 项、新增 2 项。复跑从未回填正式结果。

**仅 BASE 的 31 项中，30 项首因可归用户 Hook。** 逐节点审计（`full12/base-only-hook-audit.tsv`） 列原回调、故障注入、保留的业务断言、对树结果、实际取证和归属。18 项混合场景 Hook 断言、4 项 Hook 故障注入、8 项混合 B3。工作区预览 `[True]` 已越过碰撞断言，首败移至创建提示缺 `Injected by create hook` 一行，其余 15 字段相同。B3 在冻结 Python 校准及 Hook Rust 上均 8/8，7 项可核原生线程认领、监听与 FIFO 等待，具名装配另验 setup 和同进程保存恢复。B3 对照（`full12/b3-results.tsv`） · 进程见证（`full12/b3-observations.json`） · 混合归属（`full12/failure-attribution.tsv`）。余下 1 项是列表超时。原生缺席旧用户 Hook 的四类行为另有 实测（`supplement12/runs/rust-hooks-current-02/hook-audit.json`）。

### 两项新增失败与处置顺序

1. **S8 主责，S3/S4 协同。** `scenarios/test_wake_ask.py::test_one_envelope_per_ask_even_when_resubscribed` 两树均在第 268 行期望一条完成信封，实读 `[]`。两次 Ask 和重复登记已过，`/api/wake/list` 报 `done, fire_count=3`。原定向 BASE 败 2/4、Hook 败 3/4，连同正式两例，7 份归档各有且仅有一条完成信封。原始见证（`full12/new-regression-witnesses-merged.json`）。另取 23 例，Rust BASE 败 5/5，Rust Hook 过 8/8，冻结 Python 两树过 10/10。相对 `done` 回执，五例先在 −7.071 至 −5.638 ms 收到 queued，+0.632 至 +0.759 ms 读父历史，+11.953 至 +13.549 ms 才写完成信封，+31.600 至 +33.415 ms 才收到 accepted。五份最终历史各一条。`services/wake/dispatch.rs:627` 依入队回执记数，`session/owner/mod.rs:1248` 唤醒后续消费者，父历史尚待提交。应处理完成状态与历史可读的先后，保留重订去重和错误处理。逐次时序（`regress12/wake-timeline.tsv`）
2. **S3 主责，未闭环。** `scenarios/test_session_list_watch.py::test_list_stream_observes_turns_and_store_changes[file]` 仅 BASE 在第二个 Ask 结算后等列表 `working` upsert 超时 7 秒。订阅 HTTP 200，聊天侧有 `ask-b` 结算和工具结果，正式失败缺列表专用 WS 原帧。原 traceback（`full12/tracebacks/base/0459.txt`）。两树定向各过 4/4。再取专用 WS 和聊天对照，Rust BASE 10/10、Hook 9/9，Python 两树各 3/3，含 12 个隔离实例并发。全见 `ask-b` 结算、generation 1 `working`、聊天正文依次到达。两树这两条测试文件逐字相同。保留未通过，需在失败现场联查 `session/owner/live.rs:1374` 与 `session/http/list.rs:311` 的通知、合批、投影、发布和客户端消费，现有材料无法确定遗漏环节。逐次时序（`regress12/list-timeline.tsv`）

新增首断言（`full12/new-failures.tsv`） · 48 例原件索引（`regress12/evidence-index.json`） · 定向复验（`regress12/handoff.md`）。首个 pilot 参数拒绝和旧清理逻辑误认抓包进程的退出 1 均留档，按 PID 链复算及后续直接验证无残留。

## 固定 Python 来源与独立原生判据

补证报告和复验命令（`supplement12/report.md`） · 逐项结果（`supplement12/node-results.tsv`） · 四项硬冲突（`full12/python-hard-conflicts.tsv`）。冻结 Python 原节点 11/11，指定 Rust 后 7/11。GC-B05、ARCH-B04 的四个硬冲突仍未过。

- **S8 日志 0/3。** `test_log_context.py` 的普通关联、压缩与释放、并发三项均在 `_log_helpers.py:36` 要求 `.py`。独立 `.rs` 实测 3/3，保留 INFO、相对位置、SID/RID、并发隔离、无 ANSI。
- **S1 coverage 0/1。** `test_env_coverage.py:142` 先要求 −9。真 Python 收 SIGUSR1 刷出 `server.py` 253 行后 −9，Rust 收信号为 −10，无 Python shard，禁采集组杀 −9。LLVM 单测覆盖率另计。
- **Fleet/gzip 原节点 3/3，仅证明固定 Python。** 另以同版 ELF 双端、真实 OpenSSH 验媒体、终端、HTTP、WS、关闭、退避、三种 gzip、慢读断连传播均通过。每主机 100 路满额后 503，刷新及另一主机可用，释放后再准入。原生证据（`supplement12/special-proof.json`）
- **四条关停 4/4。** 真实退出依次 −9、−15、−15、−9，HTTP admin、授权、WAL/SHM 和释放均核实。关停证明（`supplement12/stop-proof.json`）。Unix HTTP 优雅收尾后自发 SIGTERM 为 −15，外部 SIGTERM 走另一分支，Rust 正常退出 0。gate 首启、POC `new-01` 和旧 Hook 采集器原假设 HTTP 退出 0 的失败均保留，按本版源码另核实际终态与清理。原 Probe 未改。

## 默认门禁和单元测试覆盖率

门禁报告（`gate12/report.md`） · 复验（`gate12/replay.md`） · 默认检查（`gate12/logs/make-check-02.log`） · 默认测试（`gate12/logs/make-test-02.log`）。首轮缺 `num-bigint 0.4.8` 与 `num-integer 0.1.47`，sync 1、check 2、默认测试前置采样 1，未进入 Make 测试。包构建、测试与 Clippy 各 101，覆盖采集未启动。私有缓存按原锁补齐后原命令复跑。

- `make check`、`make test` 均 0。Hooks 49 过，Core/SDK 5919 过、5 跳过，Rust workspace 5337 过、6 ignored。默认 Probe 1066 过、1 既有跳过，采到 664 条来自当前源码 `libs/core` 的 Python 进程，无网关覆盖变量。
- 锁定 bin build、`cargo test --locked -p wing-gateway`、fmt、全目标 Clippy 拒绝 warning 均 0。网关普通和插桩两轮各 lib 932、bin 4 全过。唯一 release 的启动、监听、health、关停及清理通过。启动记录（`gate12/coverage/runs/gate12-boot-02/startup.json`）
- **r4 生产映射 58,187/62,951，92.4322%，达到 90%。** `cargo llvm-cov` 只合并 lib/bin 单测 harness 及同一 harness 子进程，核对进程与 profile。生产 bin 和 256 个 rlib 对象中 240 个带覆盖段的对象以空 profile 导出。映射漏行 4,764 全留分母。199 个生产文件、76 个测试专属文件审计，三处 cfg(test) 字段六行沿用 gate9 规则并重核区间。`main.rs` 53/54，漏 66 行，入口 6–8 行 3/3。两个判分均退出 0。另有 4089 条无映射 Rust 行，含 252 条失活平台行，若全计入为 58,187/67,040 即 86.7945%。8 份 SQL 迁移 150 行另列。

| 归属 | 命中/映射 | 未命中 | 无映射 Rust |
|---|---:|---:|---:|
| S0 | 4791/5245 | 454 | 548 |
| S1 | 0/0 | 0 | 0 |
| S2 | 6986/7669 | 683 | 494 |
| S3 | 11579/12622 | 1043 | 635 |
| S4 | 5954/6514 | 560 | 465 |
| S5 | 3891/4117 | 226 | 315 |
| S6 | 7164/7621 | 457 | 625 |
| S7 | 6496/6956 | 460 | 373 |
| S8 | 11326/12207 | 881 | 634 |

逐文件分母、漏行与无映射（`gate12/coverage-files.md`） · r4 原始计量（`gate12/coverage/runs/gate12-r4-02/result.json`） · 源码核对（`gate12/coverage/runs/gate12-r4-02/source-audit.json`） · 生产对象（`gate12/coverage/runs/gate12-capture-02/archive-members.json`）

## 原版客户端、恢复和故障切回

实链报告与复验（`chain12/report.md`） · 实测汇总（`chain12/observations.json`） · 中文说明演练（`poc12/report.md`） · 逐命令回执（`poc12/steps.tsv`）。47 次实链监听中 25 次为原生，已全部回收。原版客户端新链 49 步通过。POC 中 `-H 〔IP 地址〕 -p 49845` 覆盖 YAML 的 `〔IP 地址〕:〔端口〕`，配置端口未监听。无参数重启后冻结 `wing status` 找到配置端点，设置响应的路径、摘要和 Provider 对应。无效启动参数被拒绝。

- **同盘往返通过。** Python 写 SID `〔会话标识〕` 后停写，原 `wing` 经 `WING_GATEWAY_CMD` 启动 Rust，流式、订阅、真实 Write、SDK ToolHost 回包、重启换 PID 和恢复续聊通过。Python 登记的 Wake 仅投递一次，回切后仍为 `fire_count=1`。历史前缀 3480 → 9029 → 11334 字节。第二写者退出 75，确认双锁先释放后接管。实链原件（`chain12/runs/rust-strict-with-backup/proof.jsonl`）
- **启动失败回退通过。** 实占端口令候选 bind 得 `EADDRINUSE`，进程退出 1，历史摘要不变，Provider 请求数 1 → 1 → 2。释放占用者、冷备、离线检查成功后 Python 才续聊。正常及失败链首轮三次交接和补完整冷备复跑三次均核实。检查独占真实 `WING_HOME/core` 及会话根，无监听，退出 0 且两根回执一致才交接。退出后锁已释放，仍需排除并写、自动重启和换根。回退原件（`chain12/runs/rust-rollback-with-backup/proof.jsonl`）
- **GC-B04 与中文 POC 通过。** 已有 SID 70 步、全新 SID 62 步，覆盖 Python 回切、再开 Rust、末次复检和完整备份恢复。真实追加三条有效行后、未决证明尚在时 SIGKILL，离线检查退出 1，Python 未启动。Rust 自身恢复后重检 0，另一副本从完整冷备换入再检。参数错误 2、锁冲突 75，来源不明、使用 Rust 后重走首次 Python、错根和换 ROOT 四种绕行均拒绝。未手改历史或证明。首个新 SID 试验的旧退出假设保留。故障复算（`poc12/audit-final.jsonl`）

## wire11 联读与 Aside 风险

- **GC-S03 定向通过。** 两轮实盘 `done` 同步 EIO 后，该 RID 磁盘仅有已提交的成功 `turn_result`，没有 `done`。双 WS 都收到无 UUID 的错误结果、500 错误和 `done`。冻结 `wing wait` 活跃、空闲、冷开均退出 1，故障轮未触发父 Wake。健康后继退出 0，父 Wake 仅一次。故障截面（`chain12/runs/rust-fault/fault-cut.history.jsonl`）
- **GC-S04 定向通过。** 并行 Bash 首条成功及真实退出 7 两种分支均验。迟加入只余运行中的 `call-second`，Rust `elapsed_ms` 两例均 1→312，复跑 7→333，120 秒预算不变。取消后的重订为空闲、无计时残留，新 RID 恢复和 wait 均成功。
- **GC-N01 已联读，RID 差异保留。** 冻结 Python 真序列化 47 帧、info、status 与 fixture 一致。运行中两项工具内层 `uuid=null`，快照顶层省略，已完成结果有 `duration_ms`，取消合成结果省略。空闲不带 `uncommitted`。Rust 初始化三帧共用 RID，`interrupted` 沿用工作轮 RID，BASE 分配新 RID。已测恢复与等待通过，其他消费者影响未证。原首消息双协议在 BASE Rust 均缺 `create-thinking` Hook 文件，Hook 树两端均过，保留原红。原生 JUnit（`chain12/runs/rust-original/original/junit.xml`） · Hook 对照（`chain12/runs/rust-hook-first/hook-first/junit.xml`）
- **Aside 普通通过，共享 WS 顺序未过。** 正式两树各两项通过，另做普通定向 28/28。独立矩阵普通 20/20、四条独立 WS 20/20、四 SID 共用一条 WS 0/20。共享模式 HTTP 全成功，20 个同 SID/RID 终帧最终到达，但落后原客户端取样 25.406–74.870 ms，去掉应用探针仍失败 4/4。共享工具场景在该断言中止，后续 tools-only 未执行。矩阵与 BASE 全量重叠，仅证明顺序风险。应用层报告与复验（`aside12/report.md`）
- **TCP 取证通过。** 快慢 socket 最后写出分别早于 HTTP 20.753 和 8.361 ms。持续停读约 2026 ms 返回 504，其他会话及后继正常。取消、重订、同名换代的旧 503 和新 200 均见证。socket 写出无法保证应用已处理，S0/S3/S4 仍需对照客户端契约处置。实测时序（`aside12/verified-tcp-timing.json`）

## 长历史与慢盘对照

负载报告（`load12/report.md`） · 机器（`load12/machine.txt`） · 排程（`load12/series.tsv`） · 全部端点分位和错误（`load12/controls.tsv`） · 业务汇总（`load12/summary.json`） · 复验（`load12/replay.md`）。2026-12-25 00:43:19–00:47:29 +08:00，其他六支均已静息，新增回归续验尚未启动。Ryzen 7 9800X3D、8 核 16 线程、93 GiB、NVMe/Btrfs，轮前 1 分钟负载 0.07–2.09。独立数据副本，先 Rust 后 Python，第二次反向，八轮串行。每轮 4 源各 96 轮、每轮 4096 字节填充，独立控制 SID。重启恢复后分冷、热两阶段，8 个真实 Write 和两批各 6 个 Wake 均唯一交付。每轮 405 次业务收口。每端 16 次恢复，Rust 15.314–21.404 ms，Python 21.846–28.614 ms，未清宿主页缓存。

每 25 ms 采样，每端点至多一个在途，控制限时 2 秒，业务限时 20 秒。慢档仅对本轮 `history.jsonl` 同步加 60 ms。实际调用均为 fsync，每轮 Rust 96 次，Python 136 次。慢档控制请求与实际加时、负载同时交叠 Rust 124+134 次，Python 18+16 次。下表为各轮请求数和成功响应最近秩 p50/p95/p99/最大值，单位 ms。完整精度、空载及冷恢复分列于端点表。

| 引擎 / 档 / 轮 | 冷健康 | 冷无关会话状态 | 热健康 | 热无关会话状态 |
|---|---:|---:|---:|---:|
| Rust 正常 1 | 26 · 1.01/1.49/3.48/3.48 | 26 · 1.09/1.53/3.38/3.38 | 26 · 0.98/1.51/3.53/3.53 | 26 · 1.07/1.41/3.44/3.44 |
| Rust 慢 1 | 45 · 1.18/1.52/3.42/3.42 | 45 · 1.13/1.56/3.32/3.32 | 46 · 1.32/1.69/3.75/3.75 | 46 · 1.26/1.60/3.66/3.66 |
| Python 正常 1 | 6 · 76.94/191.57/191.57/191.57 | 6 · 76.10/191.76/191.76/191.76 | 5 · 59.42/188.02/188.02/188.02 | 5 · 58.95/187.93/187.93/187.93 |
| Python 慢 1 | 7 含 1 超时 · 382.23/1189.95/1189.95/1189.95 | 7 含 1 超时 · 184.66/1190.35/1190.35/1190.35 | 5 · 721.48/1817.19/1817.19/1817.19 | 5 · 721.19/1816.87/1816.87/1816.87 |
| Python 正常 2 | 5 · 91.98/179.78/179.78/179.78 | 5 · 92.16/180.20/180.20/180.20 | 5 · 59.56/187.49/187.49/187.49 | 5 · 59.24/187.47/187.47/187.47 |
| Python 慢 2 | 5 · 721.40/1813.71/1813.71/1813.71 | 5 · 721.07/1813.63/1813.63/1813.63 | 5 · 721.56/1813.59/1813.59/1813.59 | 5 · 721.25/1812.90/1812.90/1812.90 |
| Rust 正常 2 | 28 · 1.00/1.51/3.44/3.44 | 28 · 1.06/1.61/3.35/3.35 | 26 · 1.06/2.05/3.60/3.60 | 26 · 1.09/2.01/3.53/3.53 |
| Rust 慢 2 | 46 · 1.05/1.68/3.42/3.42 | 46 · 1.12/1.55/3.33/3.33 | 45 · 0.99/1.57/3.49/3.49 | 45 · 1.07/1.45/3.40/3.40 |

**Rust 四轮通过。** 664 个控制请求零错误、零超时，负载期 576 个最大 3.754 ms。Python 174 个控制请求中 86 个在负载期，慢档首轮冷状态与健康分别在 2001.403 和 2002.295 ms 超时，均无响应，原入口退出 1（`load12/run-load-python-slow-01/stderr.log`）。两请求各交叠主线程 30 次加时约 1782 ms。当轮开始前 I/O PSI avg10 为 20.00，第二轮同设置通过。两端每档仅两轮，Python 每格 5–7 个样本，分位常与最大值重合。同步次数、线程与抽样密度不同，结果限于本机该场景，不能外推部署延迟或物理盘故障表现。

## 交付核对与后续

沿用原 〔执行身份〕 单审、组审闭环（`group/closure.md`） 与 全局审处置（`global-closure.md`），本轮零新审、零仓库修改、无 push 或 PR。七个原直接会话已全部静息。八份清单逐项复核共 65,813 条，按各自目录执行 `sha256sum --strict -c`。总清单在 S1 目录核验，列出原件清单、报告、派发、绑定、唯一 ELF 和本交接。持续追加的账本独立保存。

| 材料 | 条目 | 材料 | 条目 |
|---|---:|---|---:|
| 双树（`full12/evidence.sha256`） | 50072 | 默认与覆盖率（`gate12/evidence.sha256`） | 417 |
| 客户端与联读（`chain12/evidence.sha256`） | 1205 | 中文 POC（`poc12/evidence.sha256`） | 1073 |
| 固定来源（`supplement12/delivery.sha256`） | 1782 | Aside（`aside12/delivery.sha256`） | 6550 |
| 独立负载（`load12/evidence.sha256`） | 599 | 新增回归（`regress12/evidence.sha256`） | 4115 |

下一步先处理 Wake 回执可见性，复取文件列表失败现场，并处理共享 WS 应用层顺序。四个 Python 专属断言继续按原门槛留红，独立原生补证不抵扣。后续产品变动须重新绑定最终提交和干净 release，复跑正式双树及相关实链，不能沿用本批结果签发新候选。
