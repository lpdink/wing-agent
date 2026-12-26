> 来源 `T/D/round4/verify/handoff.md`，原件第 1–16 行。历史材料仅供参考。 · [总览](../../../../README.md) · [来源清单](../../../../SOURCES.md)

# D 第四轮组合终验

取 `6f875fcca82e8ffcd9a40414f57c65e8dd67dc35`。入场 `e259ae67816dbe5a2f39b8a61be2821a6af67bd5`。原 SID `〔会话标识〕`，独立设施 `35aec7afd9db08023f7bedd1723a3353e3522ae9`。五套 C 原规模矩阵及重点实网回归通过。全包、严格 Clippy 与插桩测试仍有门禁失败。 [分层四端对照](decisions.md) · [台账](ledger.md) · 复现命令（`verification/ROUND4.md`）

## 组合结果

- 真实 512 个不同默认阻塞 worker 被占住，额外闭包仍排队时，Read 物理打开、工具结果、第二次真实模型请求及 `done` 按序出现。混合矩阵两 SID `done`、上传及文件端口、输入 ACK、interrupt、取消落盘与无迟写均核准。原 4 个 Read 和 40 个 workspace 物理工位及取消按原作用域成立。Glob 真实 rg 正常退出，后排序仍等共享池。暂存 EOF 前两 FD 各 2 MiB，断连的一条无落盘，另一条实际全文一致，ENOTDIR 返回 503。标准 ELF 的原 C 64 Todo 结果、顺序、32/32 奇数位转换、71 条物理链和两个 Provider 调用一致。 闸前复算（`logs/timeline-readout.json`） · 工具链原件（`evidence/toolflow/wire.jsonl`） · 成员（`evidence/members/wire.jsonl`） · 暂存（`evidence/staging/wire.jsonl`） · Todo（`logs/todo-audit.log`）
- Memory 读写、Usage 查询、Metrics 与实际 Audit 回合均在闸内完成。物理闸把 Usage SQL、后续编码、Metrics 采集和 Memory COMMIT 分开核准。真实 EAGAIN、取消与关停后的持久/无迟写有证据。账本带 usage 的真实调用已经出网并有正文，直到开闸才完成记账，报告读回 91 token；截断重试及其他终态先完成。数字地址闸内完成，`localhost` 仍受 Tokio 默认解析前置；锁定 PY 的同输入能先到 libc 和上游。 服务阶段（`evidence/stages/wire.jsonl`） · 实际账本（`evidence/provider/wire.jsonl`） · DNS 与真实失败（`logs/dns-lifetime.log`） · 候选 localhost（`evidence/dns-localhost/wire.jsonl`）
- Terminal 的 `census-fixed` 在闸内实际执行扫描并回收 stranded PID，公开 close 已应答，逃离原会话的 PID 保持生存。Wake 的 Done 和 timer 两目标在默认池放闸前都抵达真实 Provider，各有成功终态，登记与 SQLite `done/1` 对账。COMMIT、DNS 和 Wake 的真实关停及进程回收均有独立记录。 Terminal（`evidence/terminal/wire.jsonl`） · Wake（`evidence/wake-held/wire.jsonl`） · 真实关停（`evidence/dns-shutdown/wire.jsonl`）
- 未观察 ELF 通过 Memory 锁内 66/66 GET、40 个 origin SID 各一次写确认、重启 106 行，以及 Audit 4096 条 FIFO 落盘和一个既有拒绝。Wake 144/144、73 个集中源与 73 个重复源、73 个控制登记、冷读同目标顺序均通过。9,437,212 字节和 23 字节 Wake 大小目标各一次，重启仍为 `done/1`。Provider 默认实持 2000，2001 排队且异池先完成；null 100、显式 1/23 与超宽 2001/2002、排队取消和活动断连也通过。 Memory（`logs/background-wal.log`） · Audit（`logs/audit-pressure.log`） · 144（`logs/wake-strict_fanout.log`） · 73（`logs/wake-concentrated73.log`） · 大 Wake（`evidence/a-original/large-wake/result.json`） · Provider（`logs/stock-provider.log`）

## 差异与门禁

- 相同饱和判据下，列表、上传最终文件提交、Memory 读和健康 Usage 查询可在组合版先完成，锁定 PY 的这些阶段等待默认执行器。归根组合与 C 端口共同核对成员及物理生命周期。Glob 后排序、缓存报表和带 usage 账本仍有可实证的共享等待。`localhost` 归 Provider 连接器与运行时 resolver 接口，原 Xhttp 拨号、取消与 5 秒时钟得到复验。 [对照表](decisions.md) · 合流 DNS 原件（`evidence/dns-localhost/wire.jsonl`）
- 标准构建、fmt、diff、注释和自检通过。相关 **485/485**、入口 **4/4**。全包首轮 **1172 过、1 败、5 ignored**。C 的 `integrated_steer_uses_durable_receipts_past_recent_window` 仍因其测试 WS 读者拒收真实 Ping 失败。严格 Clippy 101，B `session/http/budget.rs` 九项库诊断及其中三项库测试诊断。D 生产行覆盖 **92.69%（29,836/32,190）**，按既有 config、provider、services、tools 映射。插桩首轮 **1170 过、2 败、5 ignored**，另行执行的原断连设置测试通过；除 steer 外，增加 B 首次回放的真实订阅 HTTP 超时。保留全部非零结果。 全包（`logs/standard/tests.log`） · Clippy（`logs/standard/clippy.log`） · 生产覆盖（`logs/d-production/summary.log`） · 插桩首轮（`logs/d-production/tests.log`）
- 冷顺位首个 launcher 未设置原外部闸库，尚未启动网关即报 `WAKE_GATE_LIBRARY` 缺失。随后在独立结果目录接线原 interposer，实际冷读闸、独立目标先完成和同目标原序均核准。终端观察 marker 贴合现有原生 census 闭包，Gate、判据及业务产物均保持。 冷顺位首件（`logs/wake-cold_order.log`） · 实际闸（`logs/wake-cold-order-physical.log`） · 观察增量（`logs/observed-overlay.diff`）
