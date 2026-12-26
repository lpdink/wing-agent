> 来源 `T/D/round4/terminal/handoff.md`，原件第 1–19 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D terminal 第四轮交付

取 `feature/rp-D-terminal` 的 **`a56d0bc32f91ddc53583b9281fe806471e160ac6`**，直接父提交 `e259ae67816dbe5a2f39b8a61be2821a6af67bd5`。独立设施冻结于 `5ed80d347a25a8b38ae9c650faced1a6458c2f7d`。PY `3969411147d84ad89946a90a1cc1a3e16a94dc95`，R0 `a97bd697550c1f79ef5fb9ee933c834252755772`。沿原 〔执行身份〕 SID `〔会话标识〕` 交付。[逐项判据](decisions.md) · [命令与首错](ledger.md) · 证据复算（`logs/terminal-evidence.json`）

| 核验 | 入场版 | PY 与终版 |
|---|---|---|
| 目录、PTY 启动、WS 回放 | 默认池 512 holders 全在，额外见证仍排队。目录、启动与回放各已提交，物理入口 0/3 | 对应的 20 或 512 holders 全在，额外见证仍排队，三个物理入口和四个公开结果均出现，含真实 exec ENOENT 400 |
| 已有 PTY 的实际读写 | 同窗可 resize、写入和收到实际尺寸、字节，list 完整 | 同上。同 SID 重接精确回放、跨 SID 启动成功，final-output 后 exit 7，后置关停无 PID 残留 |
| explicit close 的 tools 进程 census | 真实 stranded PID 仍在，`live_members` 已提交且物理未进入 | PY `/bin/ps` 与回收先完成。终版 Rust 同入场等待，放开默认池后才完成并确实清理 |

改动限于终端目录探测、PTY 建立和回放拼接的执行位置与相应测试。每个按需原生作业由 tracker 持有到物理闭包结算。保持原槽位和创建、发布、回收顺序，master/child 注册在网关 reactor，走原 Linux supervisor 和退出清理。已开始的目录与回放在断连后仍受 drain 跟踪，取消的等待者可在实际启动前退出。已经创建但未发布的 PTY 仍交由 owner 清理。线程创建 OS 失败与 worker panic 走原公开故障路径，实际 exec 失败 400 继续保留。产品差异（`logs/product-stat.txt`） · 42 项终端测试（`logs/terminal-final.log`）

普通 locked build、终端 42 项、入口 4 项、doc、fmt、diff 检查与注释预算均过。普通全包库 1170 过、1 败、5 ignored，失败点为 C 的 steer 夹具拒收合法 Ping，未接观察线的入场归档同项复现。严格 Clippy 101，B `session/http/budget.rs` 既有 9 项库诊断、3 项库测试诊断。门禁退出（`logs/normal-exits.tsv`） · 全包（`logs/full.log`） · 入场同项（`logs/entry-steer.log`） · Clippy（`logs/clippy.log`）

全包生产映射覆盖 58,875/63,734 行（92.38%）。终端合并插桩单测和真网关为 1,778/1,934 行（91.93%）。插桩库同样 1170 过、1 败、5 ignored，失败仍为 steer 的 Ping，入口和原 Agent 五项通过。生产全包（`coverage/report.json`） · 终端覆盖（`coverage/terminal-report.json`） · 插桩退出（`coverage/test-exits.json`）

原盘与插桩真网关各通过 19 项。硬断言包括 8 PTY 槽位和 ENOENT、隔离 NSS 工位、完整停滞输入、同批 Pong/Close、真实连接断开、退出时已 staged 字节、EIO/EPERM、替换与回放。合流版在 5.5 秒实际背压后交付 7,340,032 字节回放、1012、EOF，进程退出 0。常规（`stock-regressions/original.log`） · 复核（`stock-regressions/review.log`） · NSS（`stock-home-fixture/home.log`） · 传输（`stock-transport/transport.log`） · 同批与 peer abort（`stock-group/group.log`） · 5.5 秒合流排空（`logs/stock-integrated-drain.log`） · 19 项逐一清单（`logs/live-scenarios.json`）

**待 tools 集成**。保留 `tools/process.rs::live_members` 的真实进程归属和系统调用结果。待该域消除有实证的默认池等待后，运行 `terminal-run.sh <新目录> candidate <组合观察版> census-fixed`，核对 close 已应答、stranded PID 已释放、逃离原会话的 PID 仍生存、额外默认池作业仍未进入。设施的 `census` 保留本次负对照，`census-fixed` 使用已对锁定 PY 验证的正向判据。整个 D 合流后由组合门禁接续全包与映射覆盖。本轮物理复测覆盖 Linux。PY census（`py-census/wire.jsonl`） · 入场 census（`entry-census/wire.jsonl`） · 终版 census（`candidate-census/wire.jsonl`） · 正向判据 PY（`py-census-positive/wire.jsonl`）
